//! Unified SSE transform state machine: passthrough & translate modes
//! (reference: `open-sse/utils/stream.js`).

use crate::formats::Format;
use crate::registry;
use crate::stream::sse::{
    build_stream_error_bytes, fix_invalid_id, format_incomplete_responses_failure, format_sse,
    get_responses_event_name, has_valuable_content, is_responses_terminal_event, parse_sse_line,
    ParsedLine, SSE_DONE,
};
use crate::translator::concerns::reasoning::lift_reasoning_aliases;
use crate::translator::concerns::tool_call::ensure_stream_tool_call_ids;
use crate::translator::{self, StreamState};
use crate::usage::{
    add_buffer_to_usage, estimate_usage, extract_usage, filter_usage_for_format, has_valid_usage,
    merge_usage,
};
use bytes::Bytes;
use indexmap::{IndexMap, IndexSet};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Stream transform mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamMode {
    Translate,
    Passthrough,
}

const MAX_STAGE_LOG_BYTES: usize = 1024 * 1024;

/// Configuration for creating an [`SseTransformer`].
pub struct StreamTransformConfig {
    pub mode: StreamMode,
    pub target_format: Format,
    pub source_format: Format,
    pub provider: String,
    pub model: String,
    pub body: Value,
    pub tool_name_map: Option<IndexMap<String, String>>,
    pub custom_tool_names: IndexSet<String>,
    pub session_id: Option<String>,
    pub connection_id: Option<String>,
    pub prefeed_bytes: Vec<u8>,
    pub capture_stage_logs: bool,
}

/// Summary captured when a stream completes.
#[derive(Debug, Clone, Default)]
pub struct StreamSummary {
    pub usage: Option<Map<String, Value>>,
    pub content: String,
    pub thinking: String,
    pub ttft_ms: Option<i64>,
    pub provider_raw_log: String,
    pub openai_log: String,
    pub client_log: String,
}

/// Incremental UTF-8/SSE line splitter + translator.
pub struct SseTransformer {
    mode: StreamMode,
    target_format: Format,
    source_format: Format,
    provider: String,
    connection_id: Option<String>,
    body: Value,
    lift_aliases: bool,
    passthrough_tool_name_map: Option<IndexMap<String, String>>,
    prefeed_bytes: Vec<u8>,
    capture_stage_logs: bool,
    provider_raw_log: String,
    openai_log: String,
    client_log: String,

    raw_bytes_buf: Vec<u8>,
    line_buf: String,
    usage: Option<Map<String, Value>>,
    seen_tool_call_ids: HashMap<String, String>,
    state: Option<StreamState>,

    total_content_chars: usize,
    accumulated_content: String,
    accumulated_thinking: String,
    ttft_ms: Option<i64>,

    // Streaming Claude thinking-signature accumulator (reference: `claude.js` SSE tee)
    model_name: String,
    active_thinking_index: Option<i64>,
    active_thinking_text: String,
    active_thinking_sig: String,
    captured_thinking_blocks: Vec<Value>,

    current_responses_event: Option<String>,
    responses_terminal_seen: bool,
    responses_done_sent: bool,
    stream_done_sent: bool,
    finalized: bool,
}

impl SseTransformer {
    pub fn new(cfg: StreamTransformConfig) -> Self {
        let lift_aliases = cfg.mode == StreamMode::Passthrough
            && registry::transport(&cfg.provider).is_some_and(|t| t.quirk("reasoningAliasFields"));
        let model_name = cfg.model.clone();
        let (passthrough_tool_name_map, state) = if cfg.mode == StreamMode::Translate {
            let mut s = StreamState::new(cfg.source_format);
            s.provider = Some(cfg.provider.clone());
            s.tool_name_map = cfg.tool_name_map;
            s.custom_tool_names = cfg.custom_tool_names;
            s.model = Some(cfg.model);
            s.session_id = cfg.session_id;
            s.target_format = Some(cfg.target_format);
            (None, Some(s))
        } else {
            (cfg.tool_name_map, None)
        };
        Self {
            mode: cfg.mode,
            target_format: cfg.target_format,
            source_format: cfg.source_format,
            provider: cfg.provider,
            connection_id: cfg.connection_id,
            body: cfg.body,
            lift_aliases,
            passthrough_tool_name_map,
            prefeed_bytes: cfg.prefeed_bytes,
            capture_stage_logs: cfg.capture_stage_logs,
            provider_raw_log: String::new(),
            openai_log: String::new(),
            client_log: String::new(),
            raw_bytes_buf: Vec::new(),
            line_buf: String::new(),
            usage: None,
            seen_tool_call_ids: HashMap::new(),
            state,
            total_content_chars: 0,
            accumulated_content: String::new(),
            accumulated_thinking: String::new(),
            ttft_ms: None,
            model_name,
            active_thinking_index: None,
            active_thinking_text: String::new(),
            active_thinking_sig: String::new(),
            captured_thinking_blocks: Vec::new(),
            current_responses_event: None,
            responses_terminal_seen: false,
            responses_done_sent: false,
            stream_done_sent: false,
            finalized: false,
        }
    }

    fn append_stage_log(buf: &mut String, text: &str) {
        if buf.len() >= MAX_STAGE_LOG_BYTES || text.is_empty() {
            return;
        }
        let remaining = MAX_STAGE_LOG_BYTES.saturating_sub(buf.len());
        if text.len() <= remaining {
            buf.push_str(text);
        } else {
            let mut end = remaining;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            if let Some(slice) = text.get(..end) {
                buf.push_str(slice);
            }
        }
    }

    fn record_client_frames(&mut self, frames: &[Bytes]) {
        if !self.capture_stage_logs {
            return;
        }
        for f in frames {
            if let Ok(s) = std::str::from_utf8(f) {
                Self::append_stage_log(&mut self.client_log, s);
            }
        }
    }

    fn push_bytes_inner(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        if self.ttft_ms.is_none() {
            self.ttft_ms = Some(chrono::Utc::now().timestamp_millis());
        }
        let decoded = self.decode_utf8_incremental(chunk);
        if self.capture_stage_logs {
            Self::append_stage_log(&mut self.provider_raw_log, &decoded);
        }
        self.line_buf.push_str(&decoded);

        let mut out = Vec::new();
        while let Some(nl) = self.line_buf.find('\n') {
            let line = self.line_buf[..nl].to_string();
            self.line_buf.drain(..=nl);
            self.process_line(&line, &mut out);
        }
        self.record_client_frames(&out);
        out
    }

    /// Feed raw upstream bytes; returns zero or more encoded SSE frames to forward immediately.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        if !self.prefeed_bytes.is_empty() {
            let prefeed = std::mem::take(&mut self.prefeed_bytes);
            out.extend(self.push_bytes_inner(&prefeed));
        }
        out.extend(self.push_bytes_inner(chunk));
        out
    }

    /// Flush remaining buffered text and emit end-of-stream frames (`flush()`).
    pub fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if !self.prefeed_bytes.is_empty() {
            let prefeed = std::mem::take(&mut self.prefeed_bytes);
            out.extend(self.push_bytes_inner(&prefeed));
        }
        let pre_flush_len = out.len();
        if !self.raw_bytes_buf.is_empty() {
            let tail = String::from_utf8_lossy(&self.raw_bytes_buf).into_owned();
            self.raw_bytes_buf.clear();
            if self.capture_stage_logs {
                Self::append_stage_log(&mut self.provider_raw_log, &tail);
            }
            self.line_buf.push_str(&tail);
        }

        if self.mode == StreamMode::Passthrough {
            let buf = std::mem::take(&mut self.line_buf);
            let trimmed = buf.trim();
            let tail_is_done = trimmed
                .strip_prefix("data:")
                .is_some_and(|rest| rest.trim() == "[DONE]");
            if !tail_is_done && !buf.is_empty() {
                let output = if let Some(rest) = buf.strip_prefix("data:") {
                    if rest.starts_with(' ') {
                        buf
                    } else {
                        format!("data: {rest}")
                    }
                } else {
                    buf
                };
                out.push(Bytes::from(output));
            }
            let is_gemini = matches!(
                self.provider.as_str(),
                "antigravity" | "gemini" | "vertex" | "google-ai-plan"
            );
            if !self.stream_done_sent && !is_gemini {
                out.push(Bytes::from_static(SSE_DONE.as_bytes()));
            }
            self.record_client_frames(&out[pre_flush_len..]);
            self.flush_captured_claude_thinking();
            self.finalize_usage();
            return out;
        }

        // Translate mode flush
        let remaining = std::mem::take(&mut self.line_buf);
        let trimmed = remaining.trim();
        if !trimmed.is_empty() {
            if let Some(ParsedLine::Json(parsed)) =
                parse_sse_line(trimmed, Some(self.target_format))
            {
                let is_done = parsed.get("done") == Some(&Value::Bool(true))
                    && self.target_format != Format::Ollama;
                if !is_done {
                    if let Some(extracted) = extract_usage(&parsed) {
                        if let Some(st) = self.state.as_mut() {
                            let prev = st.usage.as_ref().and_then(Value::as_object).cloned();
                            st.usage = Some(Value::Object(merge_usage(prev, extracted)));
                        }
                    }
                    if let Some(st) = self.state.as_mut() {
                        for item in translator::translate_response(
                            self.target_format,
                            self.source_format,
                            Some(parsed),
                            st,
                        ) {
                            if !item.is_null() {
                                if self.capture_stage_logs && self.source_format == Format::OpenAi {
                                    Self::append_stage_log(
                                        &mut self.openai_log,
                                        &format!("data: {item}\n\n"),
                                    );
                                }
                                out.push(Bytes::from(format_sse(item, self.source_format)));
                            }
                        }
                    }
                }
            }
        }

        if let Some(st) = self.state.as_mut() {
            for item in
                translator::translate_response(self.target_format, self.source_format, None, st)
            {
                if !item.is_null() {
                    if self.capture_stage_logs && self.source_format == Format::OpenAi {
                        Self::append_stage_log(&mut self.openai_log, &format!("data: {item}\n\n"));
                    }
                    out.push(Bytes::from(format_sse(item, self.source_format)));
                }
            }
        }

        let keeps_responses = self.target_format == Format::OpenAiResponses
            && self.source_format == Format::OpenAiResponses;
        if keeps_responses && !self.responses_terminal_seen {
            out.push(Bytes::from(format_incomplete_responses_failure()));
            self.responses_terminal_seen = true;
        }
        if keeps_responses && !self.responses_done_sent && !self.stream_done_sent {
            out.push(Bytes::from_static(SSE_DONE.as_bytes()));
            self.responses_done_sent = true;
            self.stream_done_sent = true;
        }

        self.record_client_frames(&out[pre_flush_len..]);
        self.finalize_usage();
        out
    }

    /// True when a direct Chat→Responses translation is deferring `response.completed`
    /// waiting for a usage trailer (`state.completionPending && !state.completedSent`).
    pub fn has_pending_completion(&self) -> bool {
        self.mode == StreamMode::Translate
            && self.target_format == Format::OpenAi
            && self.source_format == Format::OpenAiResponses
            && self
                .state
                .as_ref()
                .is_some_and(|s| s.responses.completion_pending && !s.responses.completed_sent)
    }

    /// Emit deferred `response.completed` on `[DONE]` or when `PENDING_COMPLETION_FLUSH_MS` expires
    /// (`flushPendingCompletion` in `open-sse/utils/stream.js:142-152`).
    pub fn flush_pending_completion(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if !self.has_pending_completion() {
            return out;
        }
        if let Some(st) = self.state.as_mut() {
            for item in
                translator::translate_response(self.target_format, self.source_format, None, st)
            {
                if !item.is_null() {
                    out.push(Bytes::from(format_sse(item, self.source_format)));
                }
            }
        }
        self.finalize_usage();
        out
    }

    /// Ensure usage estimation & Claude thinking-signature persistence ran before taking [`summary`].
    pub fn ensure_finalized(&mut self) {
        self.finalize_usage();
    }

    /// Snapshot of accumulated usage & content for persistence.
    pub fn summary(&self) -> StreamSummary {
        let usage = match self.mode {
            StreamMode::Passthrough => self.usage.clone(),
            StreamMode::Translate => self
                .state
                .as_ref()
                .and_then(|s| s.usage.as_ref())
                .and_then(Value::as_object)
                .cloned(),
        };
        StreamSummary {
            usage,
            content: self.accumulated_content.clone(),
            thinking: self.accumulated_thinking.clone(),
            ttft_ms: self.ttft_ms,
            provider_raw_log: self.provider_raw_log.clone(),
            openai_log: self.openai_log.clone(),
            client_log: self.client_log.clone(),
        }
    }

    /// Decode a chunk of bytes keeping incomplete trailing UTF-8 sequences for the next chunk.
    fn decode_utf8_incremental(&mut self, chunk: &[u8]) -> String {
        self.raw_bytes_buf.extend_from_slice(chunk);
        match std::str::from_utf8(&self.raw_bytes_buf) {
            Ok(s) => {
                let out = s.to_string();
                self.raw_bytes_buf.clear();
                out
            }
            Err(e) => {
                let valid_len = e.valid_up_to();
                let mut out =
                    String::from_utf8_lossy(&self.raw_bytes_buf[..valid_len]).into_owned();
                if let Some(err_len) = e.error_len() {
                    out.push('\u{FFFD}');
                    self.raw_bytes_buf.drain(..valid_len + err_len);
                    let rest = std::mem::take(&mut self.raw_bytes_buf);
                    if !rest.is_empty() {
                        out.push_str(&self.decode_utf8_incremental(&rest));
                    }
                } else {
                    self.raw_bytes_buf.drain(..valid_len);
                }
                out
            }
        }
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<Bytes>) {
        let trimmed = line.trim();

        if self.mode == StreamMode::Translate && self.target_format == Format::OpenAiResponses {
            if let Some(evt) = trimmed.strip_prefix("event:") {
                self.current_responses_event = Some(evt.trim().to_string());
            }
        }

        if self.mode == StreamMode::Passthrough {
            self.process_passthrough_line(line, trimmed, out);
            return;
        }

        if trimmed.is_empty() {
            return;
        }
        let Some(parsed_line) = parse_sse_line(trimmed, Some(self.target_format)) else {
            return;
        };

        let is_responses_stream = self.target_format == Format::OpenAiResponses;
        let keeps_responses = is_responses_stream && self.source_format == Format::OpenAiResponses;

        if parsed_line == ParsedLine::Done && self.target_format != Format::Ollama {
            // Flush deferred Responses completion on [DONE] (`stream.js:353-356`).
            if self.has_pending_completion() {
                out.extend(self.flush_pending_completion());
            }
            if keeps_responses && !self.responses_terminal_seen {
                out.push(Bytes::from(format_incomplete_responses_failure()));
                self.responses_terminal_seen = true;
            }
            if keeps_responses && !self.stream_done_sent {
                out.push(Bytes::from_static(SSE_DONE.as_bytes()));
            }
            self.stream_done_sent = true;
            if keeps_responses {
                self.responses_done_sent = true;
            }
            return;
        }

        let ParsedLine::Json(parsed) = parsed_line else {
            return;
        };

        // Mid-stream CommandCode error frame (`{"type":"error", ...}`): surface as SSE error instead of swallowing.
        if self.target_format == Format::CommandCode
            && parsed.get("type").and_then(Value::as_str) == Some("error")
        {
            let (status, msg) = extract_commandcode_stream_error(&parsed);
            out.push(build_stream_error_bytes(
                status,
                &format!("[CommandCode error: {msg}]"),
                self.source_format,
            ));
            return;
        }

        if self.capture_stage_logs && self.target_format == Format::OpenAi {
            Self::append_stage_log(&mut self.openai_log, &format!("data: {parsed}\n\n"));
        }

        let responses_event = if is_responses_stream {
            get_responses_event_name(self.current_responses_event.as_deref(), &parsed)
        } else {
            None
        };
        if is_responses_stream && is_responses_terminal_event(responses_event.as_deref(), &parsed) {
            self.responses_terminal_seen = true;
        }

        self.accumulate_text(&parsed);
        self.tee_claude_thinking_event(&parsed);

        if let Some(extracted) = extract_usage(&parsed) {
            if let Some(st) = self.state.as_mut() {
                let prev = st.usage.as_ref().and_then(Value::as_object).cloned();
                st.usage = Some(Value::Object(merge_usage(prev, extracted)));
            }
        }

        if keeps_responses {
            if let Some(evt_name) = responses_event {
                let output = format_sse(
                    json!({ "event": evt_name, "data": parsed }),
                    self.source_format,
                );
                out.push(Bytes::from(output));
                self.current_responses_event = None;
                if self.responses_terminal_seen {
                    self.finalize_usage();
                }
                return;
            }
        }
        self.current_responses_event = None;

        let translated = match self.state.as_mut() {
            Some(st) => translator::translate_response(
                self.target_format,
                self.source_format,
                Some(parsed),
                st,
            ),
            None => Vec::new(),
        };
        for mut item in translated {
            if item.is_null() || !has_valuable_content(&item, self.source_format) {
                continue;
            }
            let is_finish = item.get("type").and_then(Value::as_str) == Some("message_delta")
                || item
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("finish_reason"))
                    .is_some_and(|v| crate::translator::concerns::truthy(Some(v)));
            let finish_seen = self
                .state
                .as_ref()
                .is_some_and(|s| s.finish_reason.is_some());
            if finish_seen && is_finish {
                if !has_valid_usage(item.get("usage")) && self.total_content_chars > 0 {
                    let est =
                        estimate_usage(&self.body, self.total_content_chars, self.source_format);
                    let filtered = filter_usage_for_format(&est, self.source_format);
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("usage".into(), filtered);
                    }
                    if let Some(st) = self.state.as_mut() {
                        st.usage = Some(est);
                    }
                } else if let Some(u) = self.state.as_ref().and_then(|s| s.usage.as_ref()) {
                    let buffered = add_buffer_to_usage(u);
                    let filtered = filter_usage_for_format(&buffered, self.source_format);
                    if let Some(obj) = item.as_object_mut() {
                        obj.insert("usage".into(), filtered);
                    }
                }
            }
            if self.capture_stage_logs && self.target_format != Format::OpenAi {
                Self::append_stage_log(&mut self.openai_log, &format!("data: {item}\n\n"));
            }
            out.push(Bytes::from(format_sse(item, self.source_format)));
        }
    }

    fn process_passthrough_line(&mut self, line: &str, trimmed: &str, out: &mut Vec<Bytes>) {
        let mut custom_output: Option<String> = None;
        let mut responses_terminal = false;

        if let Some(rest) = trimmed.strip_prefix("data:") {
            let payload = rest.trim();
            if payload == "[DONE]" {
                self.stream_done_sent = true;
            } else {
                let Ok(mut parsed) = serde_json::from_str::<Value>(payload) else {
                    // Drop non-JSON data lines so upstream garbage never breaks clients.
                    return;
                };

                let id_fixed = fix_invalid_id(&mut parsed);
                self.tee_claude_thinking_event(&parsed);
                let tc_id_fixed =
                    ensure_stream_tool_call_ids(&mut parsed, &mut self.seen_tool_call_ids);
                let tool_name_restored = self
                    .passthrough_tool_name_map
                    .as_ref()
                    .is_some_and(|map| restore_tool_names(&mut parsed, map));
                let mut fields_modified = false;

                if let Some(obj) = parsed.as_object_mut() {
                    if obj.contains_key("choices") {
                        if !crate::translator::concerns::truthy(obj.get("object")) {
                            obj.insert("object".into(), json!("chat.completion.chunk"));
                            fields_modified = true;
                        }
                        if !crate::translator::concerns::truthy(obj.get("created")) {
                            obj.insert("created".into(), json!(chrono::Utc::now().timestamp()));
                            fields_modified = true;
                        }
                    }
                    if obj.remove("prompt_filter_results").is_some() {
                        fields_modified = true;
                    }
                    if let Some(Value::Array(choices)) = obj.get_mut("choices") {
                        for c in choices.iter_mut() {
                            let Some(co) = c.as_object_mut() else {
                                continue;
                            };
                            if co.remove("content_filter_results").is_some() {
                                fields_modified = true;
                            }
                            if self.lift_aliases {
                                if let Some(d) = co.get("delta") {
                                    if let Some(lifted) = lift_reasoning_aliases(d) {
                                        co.insert("delta".into(), lifted);
                                        fields_modified = true;
                                    }
                                }
                            }
                            if let Some(delta_obj) =
                                co.get_mut("delta").and_then(Value::as_object_mut)
                            {
                                if delta_obj
                                    .get("tool_calls")
                                    .and_then(Value::as_array)
                                    .is_some_and(Vec::is_empty)
                                {
                                    delta_obj.remove("tool_calls");
                                    fields_modified = true;
                                }
                            }
                        }
                    }
                }

                if !has_valuable_content(&parsed, Format::OpenAi) {
                    return;
                }
                if self.capture_stage_logs {
                    Self::append_stage_log(&mut self.openai_log, &format!("data: {parsed}\n\n"));
                }

                if let Some(delta) = parsed
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("delta"))
                {
                    if let Some(s) = delta.get("content").and_then(Value::as_str) {
                        self.total_content_chars += s.chars().count();
                        self.accumulated_content.push_str(s);
                    }
                    if let Some(s) = delta.get("reasoning_content").and_then(Value::as_str) {
                        self.total_content_chars += s.chars().count();
                        self.accumulated_thinking.push_str(s);
                    }
                }

                if let Some(extracted) = extract_usage(&parsed) {
                    self.usage = Some(merge_usage(self.usage.take(), extracted));
                }

                responses_terminal =
                    is_responses_terminal_event(self.current_responses_event.as_deref(), &parsed);

                let is_finish = parsed
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("finish_reason"))
                    .is_some_and(|v| crate::translator::concerns::truthy(Some(v)));
                if is_finish && !has_valid_usage(parsed.get("usage")) {
                    let est = estimate_usage(&self.body, self.total_content_chars, Format::OpenAi);
                    let filtered = filter_usage_for_format(&est, Format::OpenAi);
                    if let Some(obj) = parsed.as_object_mut() {
                        obj.insert("usage".into(), filtered);
                    }
                    self.usage = est.as_object().cloned();
                    custom_output = Some(format!("data: {parsed}\n"));
                } else if is_finish && self.usage.is_some() {
                    if let Some(u) = self.usage.as_ref() {
                        let buffered = add_buffer_to_usage(&Value::Object(u.clone()));
                        let filtered = filter_usage_for_format(&buffered, Format::OpenAi);
                        if let Some(obj) = parsed.as_object_mut() {
                            obj.insert("usage".into(), filtered);
                        }
                        custom_output = Some(format!("data: {parsed}\n"));
                    }
                } else if id_fixed || fields_modified || tc_id_fixed || tool_name_restored {
                    custom_output = Some(format!("data: {parsed}\n"));
                }
            }
        }

        let output = custom_output.unwrap_or_else(|| {
            if let Some(rest) = line.strip_prefix("data:") {
                if rest.starts_with(' ') {
                    format!("{line}\n")
                } else {
                    format!("data: {rest}\n")
                }
            } else {
                format!("{line}\n")
            }
        });
        out.push(Bytes::from(output));
        if responses_terminal {
            self.finalize_usage();
        }
    }

    fn accumulate_text(&mut self, parsed: &Value) {
        if let Some(s) = parsed
            .get("delta")
            .and_then(|d| d.get("text"))
            .and_then(Value::as_str)
        {
            self.total_content_chars += s.chars().count();
            self.accumulated_content.push_str(s);
        }
        if let Some(s) = parsed
            .get("delta")
            .and_then(|d| d.get("thinking"))
            .and_then(Value::as_str)
        {
            self.total_content_chars += s.chars().count();
            self.accumulated_thinking.push_str(s);
        }
        if let Some(delta) = parsed
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
        {
            if let Some(s) = delta.get("content").and_then(Value::as_str) {
                self.total_content_chars += s.chars().count();
                self.accumulated_content.push_str(s);
            }
            if let Some(s) = delta.get("reasoning_content").and_then(Value::as_str) {
                self.total_content_chars += s.chars().count();
                self.accumulated_thinking.push_str(s);
            }
        }
        if let Some(Value::Array(parts)) = parsed
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
        {
            for p in parts {
                if let Some(s) = p.get("text").and_then(Value::as_str) {
                    self.total_content_chars += s.chars().count();
                    if p.get("thought") == Some(&Value::Bool(true)) {
                        self.accumulated_thinking.push_str(s);
                    } else {
                        self.accumulated_content.push_str(s);
                    }
                }
            }
        }
    }

    fn tee_claude_thinking_event(&mut self, parsed: &Value) {
        if self.provider != "claude" && self.target_format != Format::Claude {
            return;
        }
        let ev_type = parsed.get("type").and_then(Value::as_str).unwrap_or("");
        match ev_type {
            "content_block_start" => {
                let block_type = parsed
                    .get("content_block")
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str);
                if block_type == Some("thinking") {
                    self.active_thinking_index = parsed.get("index").and_then(Value::as_i64);
                    self.active_thinking_text.clear();
                    self.active_thinking_sig.clear();
                }
            }
            "content_block_delta" => {
                let idx = parsed.get("index").and_then(Value::as_i64);
                if self.active_thinking_index.is_some() && idx == self.active_thinking_index {
                    if let Some(delta) = parsed.get("delta") {
                        if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                            self.active_thinking_text.push_str(t);
                        }
                        if let Some(s) = delta.get("signature").and_then(Value::as_str) {
                            self.active_thinking_sig.push_str(s);
                        }
                    }
                }
            }
            "content_block_stop" => {
                let idx = parsed.get("index").and_then(Value::as_i64);
                if self.active_thinking_index.is_some() && idx == self.active_thinking_index {
                    if !self.active_thinking_sig.is_empty() {
                        self.captured_thinking_blocks.push(json!({
                            "type": "thinking",
                            "thinking": self.active_thinking_text,
                            "signature": self.active_thinking_sig,
                        }));
                    }
                    self.active_thinking_index = None;
                    self.active_thinking_text.clear();
                    self.active_thinking_sig.clear();
                }
            }
            "message_stop" => {
                self.flush_captured_claude_thinking();
            }
            _ => {}
        }
    }

    fn flush_captured_claude_thinking(&mut self) {
        if !self.active_thinking_sig.is_empty() {
            self.captured_thinking_blocks.push(json!({
                "type": "thinking",
                "thinking": std::mem::take(&mut self.active_thinking_text),
                "signature": std::mem::take(&mut self.active_thinking_sig),
            }));
            self.active_thinking_index = None;
        }
        if self.captured_thinking_blocks.is_empty() {
            return;
        }
        let blocks = std::mem::take(&mut self.captured_thinking_blocks);
        crate::translator::formats::claude::remember_claude_signatures(
            &blocks,
            Some(&self.provider),
            Some(&self.model_name),
        );
        crate::translator::formats::claude::store_claude_thinking(
            &blocks,
            Some(&self.provider),
            Some(&self.model_name),
            self.connection_id.as_deref(),
        );
    }

    fn finalize_usage(&mut self) {
        self.flush_captured_claude_thinking();
        if self.finalized {
            return;
        }
        self.finalized = true;
        let current = match self.mode {
            StreamMode::Passthrough => self.usage.as_ref().map(|m| Value::Object(m.clone())),
            StreamMode::Translate => self.state.as_ref().and_then(|s| s.usage.clone()),
        };
        if !has_valid_usage(current.as_ref()) && self.total_content_chars > 0 {
            let fmt = if self.mode == StreamMode::Passthrough {
                Format::OpenAi
            } else {
                self.source_format
            };
            let est = estimate_usage(&self.body, self.total_content_chars, fmt);
            if self.mode == StreamMode::Passthrough {
                self.usage = est.as_object().cloned();
            } else if let Some(st) = self.state.as_mut() {
                st.usage = Some(est);
            }
        }
    }
}

/// Restore caller tool spellings in supported response/event shapes
/// (`restoreToolNames` in `open-sse/utils/opencodeFingerprint.js:447-511`).
fn restore_tool_names(payload: &mut Value, map: &IndexMap<String, String>) -> bool {
    if map.is_empty() {
        return false;
    }
    let Some(obj) = payload.as_object_mut() else {
        return false;
    };
    let mut changed = false;

    // Claude streaming content_block_start event.
    if obj.get("type").and_then(Value::as_str) == Some("content_block_start") {
        if let Some(block) = obj.get_mut("content_block").and_then(Value::as_object_mut) {
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                if let Some(orig) = block
                    .get("name")
                    .and_then(Value::as_str)
                    .and_then(|n| map.get(n))
                    .cloned()
                {
                    block.insert("name".into(), Value::String(orig));
                    changed = true;
                }
            }
        }
    }

    // Claude non-streaming message body.
    if let Some(Value::Array(blocks)) = obj.get_mut("content") {
        for b in blocks.iter_mut() {
            if let Some(bo) = b.as_object_mut() {
                if bo.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let Some(orig) = bo
                        .get("name")
                        .and_then(Value::as_str)
                        .and_then(|n| map.get(n))
                        .cloned()
                    {
                        bo.insert("name".into(), Value::String(orig));
                        changed = true;
                    }
                }
            }
        }
    }

    // OpenAI Chat Completions, both streaming delta and JSON message shapes.
    if let Some(Value::Array(choices)) = obj.get_mut("choices") {
        for choice in choices.iter_mut() {
            let Some(co) = choice.as_object_mut() else {
                continue;
            };
            for holder in ["delta", "message"] {
                if let Some(calls) = co
                    .get_mut(holder)
                    .and_then(Value::as_object_mut)
                    .and_then(|h| h.get_mut("tool_calls"))
                    .and_then(Value::as_array_mut)
                {
                    for call in calls.iter_mut() {
                        if let Some(func) = call.get_mut("function").and_then(Value::as_object_mut)
                        {
                            if let Some(orig) = func
                                .get("name")
                                .and_then(Value::as_str)
                                .and_then(|n| map.get(n))
                                .cloned()
                            {
                                func.insert("name".into(), Value::String(orig));
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
    }

    // OpenAI Responses final JSON body.
    if let Some(Value::Array(output)) = obj.get_mut("output") {
        for item in output.iter_mut() {
            if let Some(io) = item.as_object_mut() {
                if io.get("type").and_then(Value::as_str) == Some("function_call") {
                    if let Some(orig) = io
                        .get("name")
                        .and_then(Value::as_str)
                        .and_then(|n| map.get(n))
                        .cloned()
                    {
                        io.insert("name".into(), Value::String(orig));
                        changed = true;
                    }
                }
            }
        }
    }

    // OpenAI Responses SSE events (response.output_item.added/done).
    if let Some(item) = obj.get_mut("item").and_then(Value::as_object_mut) {
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            if let Some(orig) = item
                .get("name")
                .and_then(Value::as_str)
                .and_then(|n| map.get(n))
                .cloned()
            {
                item.insert("name".into(), Value::String(orig));
                changed = true;
            }
        }
    }

    changed
}

fn extract_commandcode_stream_error(event: &Value) -> (u16, String) {
    let err_val = event
        .get("error")
        .or_else(|| event.get("message"))
        .unwrap_or(&Value::Null);
    let mut status_code: Option<u16> = None;
    let message = if let Some(obj) = err_val.as_object() {
        status_code = obj
            .get("statusCode")
            .or_else(|| obj.get("status"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .and_then(|n| u16::try_from(n).ok());
        obj.get("message")
            .or_else(|| obj.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err_val.to_string())
    } else if let Some(s) = err_val.as_str() {
        s.to_string()
    } else if !err_val.is_null() {
        err_val.to_string()
    } else {
        "unknown".to_string()
    };
    if let Some(top) = event
        .get("statusCode")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|n| u16::try_from(n).ok())
    {
        status_code = Some(top);
    }
    let code = match status_code {
        Some(s) if (400..=599).contains(&s) => s,
        _ => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("rate limit") || lower.contains("too many requests") {
                429
            } else if lower.contains("unauthorized")
                || lower.contains("invalid api key")
                || lower.contains("authentication")
            {
                401
            } else if lower.contains("payment required") || lower.contains("billing") {
                402
            } else if lower.contains("quota")
                || lower.contains("forbidden")
                || lower.contains("permission")
            {
                403
            } else if lower.contains("not found") {
                404
            } else {
                503
            }
        }
    };
    (code, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_normalizes_and_terminates() {
        let mut t = SseTransformer::new(StreamTransformConfig {
            mode: StreamMode::Passthrough,
            target_format: Format::OpenAi,
            source_format: Format::OpenAi,
            provider: "openai".into(),
            model: "gpt-4o".into(),
            body: json!({"messages":[{"role":"user","content":"hi"}]}),
            tool_name_map: None,
            custom_tool_names: IndexSet::new(),
            session_id: None,
            connection_id: None,
            prefeed_bytes: Vec::new(),
            capture_stage_logs: false,
        });
        let chunk = concat!(
            "data: {\"id\":\"chat\",\"prompt_filter_results\":[],\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\",\"tool_calls\":[]}}]}\n\n",
            "data: not-json-garbage\n\n",
            "data: {\"id\":\"chat\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n"
        );
        let mut out = String::new();
        for b in t.push_bytes(chunk.as_bytes()) {
            out.push_str(std::str::from_utf8(&b).unwrap());
        }
        for b in t.finish() {
            out.push_str(std::str::from_utf8(&b).unwrap());
        }
        assert!(out.contains("chatcmpl-"), "{out}");
        assert!(!out.contains("prompt_filter_results"), "{out}");
        assert!(!out.contains("not-json-garbage"), "{out}");
        assert!(!out.contains("\"tool_calls\":[]"), "{out}");
        assert!(out.ends_with(SSE_DONE), "{out}");
        assert_eq!(t.summary().content, "Hello");
    }

    #[test]
    fn passthrough_restores_renamed_tool_names() {
        let mut map = IndexMap::new();
        map.insert("oc_read_file".to_string(), "ReadFile".to_string());
        let mut t = SseTransformer::new(StreamTransformConfig {
            mode: StreamMode::Passthrough,
            target_format: Format::OpenAi,
            source_format: Format::OpenAi,
            provider: "openai".into(),
            model: "gpt-4o".into(),
            body: json!({"messages":[{"role":"user","content":"hi"}]}),
            tool_name_map: Some(map),
            custom_tool_names: IndexSet::new(),
            session_id: None,
            connection_id: None,
            prefeed_bytes: Vec::new(),
            capture_stage_logs: false,
        });
        let chunk = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"oc_read_file\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut out = String::new();
        for b in t.push_bytes(chunk.as_bytes()) {
            out.push_str(std::str::from_utf8(&b).unwrap());
        }
        assert!(out.contains("\"name\":\"ReadFile\""), "{out}");
        assert!(!out.contains("oc_read_file"), "{out}");
    }

    #[test]
    fn prefeed_replays_commandcode_ndjson_and_captures_stage_logs() {
        let prefeed = b"{\"type\":\"text-delta\",\"text\":\"Hi\"}\n".to_vec();
        let mut t = SseTransformer::new(StreamTransformConfig {
            mode: StreamMode::Translate,
            target_format: Format::CommandCode,
            source_format: Format::OpenAi,
            provider: "commandcode".into(),
            model: "deepseek/deepseek-v4-pro".into(),
            body: json!({"messages":[{"role":"user","content":"hi"}]}),
            tool_name_map: None,
            custom_tool_names: IndexSet::new(),
            session_id: None,
            connection_id: Some("conn-cc-1".into()),
            prefeed_bytes: prefeed,
            capture_stage_logs: true,
        });
        let rest = b"{\"type\":\"finish\",\"finishReason\":\"stop\"}\n";
        let mut out = String::new();
        for b in t.push_bytes(rest) {
            out.push_str(std::str::from_utf8(&b).unwrap());
        }
        for b in t.finish() {
            out.push_str(std::str::from_utf8(&b).unwrap());
        }
        assert!(out.contains("\"content\":\"Hi\""), "{out}");
        let summary = t.summary();
        assert!(summary.provider_raw_log.contains("text-delta"));
        assert!(summary.openai_log.contains("\"content\":\"Hi\""));
        assert!(summary.client_log.contains("\"content\":\"Hi\""));
    }
}

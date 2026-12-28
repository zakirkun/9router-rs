//! Structured `tracing` initialization, live request/activity event bus,
//! translator console log buffer, and 7-stage file debug logger
//! (reference: `open-sse/utils/requestLogger.js`, `src/lib/db/repos/usageRepo.js`,
//! `src/lib/consoleLogBuffer.js`).

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing_subscriber::{
    fmt, layer::Context, layer::SubscriberExt, registry::LookupSpan, util::SubscriberInitExt,
    EnvFilter, Layer,
};

const MAX_LIVE_REQUEST_LOGS: usize = 200;
const MAX_CONSOLE_LOGS: usize = 500;
const ERROR_HIGHLIGHT_DURATION: Duration = Duration::from_secs(10);

struct ConsoleLogBuffer {
    logs: Mutex<VecDeque<String>>,
    tx: broadcast::Sender<ConsoleLogEvent>,
}

impl ConsoleLogBuffer {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            logs: Mutex::new(VecDeque::with_capacity(MAX_CONSOLE_LOGS)),
            tx,
        }
    }

    fn push_line(&self, line: impl Into<String>) {
        let cleaned = strip_ansi(&line.into());
        if cleaned.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.logs.lock() {
            if guard.len() >= MAX_CONSOLE_LOGS {
                guard.pop_front();
            }
            guard.push_back(cleaned.clone());
        }
        let _ = self.tx.send(ConsoleLogEvent::Line(cleaned));
    }

    fn logs(&self) -> Vec<String> {
        self.logs
            .lock()
            .ok()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn clear(&self) {
        if let Ok(mut guard) = self.logs.lock() {
            guard.clear();
        }
        let _ = self.tx.send(ConsoleLogEvent::Clear);
    }

    fn subscribe(&self) -> broadcast::Receiver<ConsoleLogEvent> {
        self.tx.subscribe()
    }
}

static GLOBAL_CONSOLE_BUFFER: LazyLock<Arc<ConsoleLogBuffer>> =
    LazyLock::new(|| Arc::new(ConsoleLogBuffer::new()));

/// Append a plain line directly to the global live console log buffer.
pub fn push_global_console_line(line: impl Into<String>) {
    GLOBAL_CONSOLE_BUFFER.push_line(line);
}

#[derive(Default)]
struct ConsoleFieldVisitor {
    message: Option<String>,
    fields: Vec<(String, String)>,
}

impl Visit for ConsoleFieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.fields
            .push((field.name().to_string(), value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(rendered);
        } else {
            self.fields.push((field.name().to_string(), rendered));
        }
    }
}

/// `tracing_subscriber::Layer` forwarding every emitted tracing event into the shared
/// live console log ring buffer & SSE broadcaster (`consoleLogBuffer.js`).
#[derive(Debug, Clone, Default)]
pub struct ConsoleCaptureLayer;

/// Construct a [`ConsoleCaptureLayer`] feeding the shared live console log buffer.
pub fn console_capture_layer() -> ConsoleCaptureLayer {
    ConsoleCaptureLayer
}

impl<S> Layer<S> for ConsoleCaptureLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = ConsoleFieldVisitor::default();
        event.record(&mut visitor);

        let meta = event.metadata();
        let ts = chrono::Utc::now().format("%H:%M:%S%.3f");
        let level = meta.level();
        let target = meta.target();

        let mut line = String::with_capacity(128);
        let _ = write!(&mut line, "{ts} [{level}] {target}");
        if let Some(msg) = visitor.message.as_deref().filter(|s| !s.is_empty()) {
            let _ = write!(&mut line, ": {msg}");
        }
        for (k, v) in visitor.fields {
            let _ = write!(&mut line, " {k}={v}");
        }
        GLOBAL_CONSOLE_BUFFER.push_line(line);
    }
}

/// `tracing_subscriber::Layer` mirroring every emitted tracing event to a log file
/// (used when `-l`/`--log` is passed to mirror logs into `<data_dir>/server.log`).
pub struct FileLogLayer {
    file: Mutex<std::fs::File>,
    json_fmt: bool,
}

impl FileLogLayer {
    /// Open (or create/append) a log file for mirroring tracing events.
    pub fn open(path: &Path, json_fmt: bool) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            file: Mutex::new(file),
            json_fmt,
        })
    }
}

impl<S> Layer<S> for FileLogLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        use std::io::Write as _;

        let mut visitor = ConsoleFieldVisitor::default();
        event.record(&mut visitor);

        let meta = event.metadata();
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let level = meta.level().as_str();
        let target = meta.target();

        let line = if self.json_fmt {
            let mut fields = Map::new();
            if let Some(msg) = visitor.message {
                fields.insert("message".into(), json!(strip_ansi(&msg)));
            }
            for (k, v) in visitor.fields {
                fields.insert(k, json!(strip_ansi(&v)));
            }
            json!({
                "timestamp": ts,
                "level": level,
                "target": target,
                "fields": fields,
            })
            .to_string()
        } else {
            let mut buf = String::with_capacity(128);
            let _ = write!(&mut buf, "{ts} [{level}] {target}");
            if let Some(msg) = visitor.message.as_deref().filter(|s| !s.is_empty()) {
                let _ = write!(&mut buf, ": {}", strip_ansi(msg));
            }
            for (k, v) in visitor.fields {
                let _ = write!(&mut buf, " {k}={}", strip_ansi(&v));
            }
            buf
        };

        if let Ok(mut guard) = self.file.lock() {
            let _ = writeln!(guard, "{line}");
            let _ = guard.flush();
        }
    }
}

/// Initialize tracing with human-readable or JSON output AND live console log capture.
/// Safe to call multiple times (ignores subsequent calls).
pub fn init_tracing(level: &str, json_fmt: bool) {
    init_tracing_with_log_file(level, json_fmt, None);
}

/// Initialize tracing with optional file mirroring (`-l`/`--log` -> `<data_dir>/server.log`).
/// Safe to call multiple times (ignores subsequent calls).
pub fn init_tracing_with_log_file(level: &str, json_fmt: bool, log_file: Option<&Path>) {
    let filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    let file_layer = log_file.and_then(|p| match FileLogLayer::open(p, json_fmt) {
        Ok(layer) => Some(layer),
        Err(err) => {
            eprintln!(
                "Warning: failed to open server log file {}: {err}",
                p.display()
            );
            None
        }
    });
    if json_fmt {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(ConsoleCaptureLayer)
            .with(file_layer)
            .with(fmt::layer().json().with_target(true))
            .try_init();
    } else {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(ConsoleCaptureLayer)
            .with(file_layer)
            .with(fmt::layer().with_target(true))
            .try_init();
    }
}

/// One live recent request summary.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRequestLog {
    pub id: String,
    pub timestamp: String,
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    pub endpoint: String,
    pub status: u16,
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One active in-flight request (`trackPendingRequest`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveRequestInfo {
    pub id: String,
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    pub endpoint: String,
    pub started_at: String,
}

/// Real-time event broadcast to `/api/usage/stream`.
#[derive(Debug, Clone)]
pub enum LiveUsageEvent {
    Activity { active_providers: Vec<String> },
    Pending,
    RequestCompleted { log: Box<LiveRequestLog> },
}

/// Real-time event broadcast to `/api/translator/console-logs/stream`.
#[derive(Debug, Clone)]
pub enum ConsoleLogEvent {
    Line(String),
    Clear,
}

/// Strip ANSI escape codes (`/\x1b\[[0-9;]*m/g`).
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            while let Some(&next) = chars.peek() {
                chars.next();
                if next == 'm' {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Shared live telemetry & event bus on [`crate::state::AppState`].
pub struct LiveEventHub {
    active: Mutex<HashMap<String, ActiveRequestInfo>>,
    recent_logs: Mutex<VecDeque<LiveRequestLog>>,
    console: Arc<ConsoleLogBuffer>,
    last_error_provider: Mutex<Option<(String, Instant)>>,
    usage_tx: broadcast::Sender<LiveUsageEvent>,
}

impl Default for LiveEventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveEventHub {
    pub fn new() -> Self {
        let (usage_tx, _) = broadcast::channel(256);
        Self {
            active: Mutex::new(HashMap::new()),
            recent_logs: Mutex::new(VecDeque::with_capacity(MAX_LIVE_REQUEST_LOGS)),
            console: Arc::clone(&GLOBAL_CONSOLE_BUFFER),
            last_error_provider: Mutex::new(None),
            usage_tx,
        }
    }

    pub fn subscribe_usage(&self) -> broadcast::Receiver<LiveUsageEvent> {
        self.usage_tx.subscribe()
    }

    pub fn subscribe_console(&self) -> broadcast::Receiver<ConsoleLogEvent> {
        self.console.subscribe()
    }

    /// Register a newly started request and return a RAII guard that auto-removes it on drop.
    pub fn track_pending(
        self: &Arc<Self>,
        provider: &str,
        model: &str,
        connection_id: Option<&str>,
        endpoint: &str,
    ) -> PendingRequestGuard {
        let id = uuid::Uuid::new_v4().to_string();
        let info = ActiveRequestInfo {
            id: id.clone(),
            provider: provider.to_string(),
            model: model.to_string(),
            connection_id: connection_id.map(str::to_string),
            endpoint: endpoint.to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
        };
        if let Ok(mut guard) = self.active.lock() {
            guard.insert(id.clone(), info);
        }
        self.broadcast_activity();
        let _ = self.usage_tx.send(LiveUsageEvent::Pending);
        PendingRequestGuard {
            hub: Arc::clone(self),
            id,
        }
    }

    pub fn finish_pending(&self, id: &str) {
        let removed = self
            .active
            .lock()
            .ok()
            .and_then(|mut g| g.remove(id))
            .is_some();
        if removed {
            self.broadcast_activity();
            let _ = self.usage_tx.send(LiveUsageEvent::Pending);
        }
    }

    /// Record a recent provider error highlight (`lastErrorProvider` in `usageRepo.js`).
    pub fn mark_error_provider(&self, provider: &str) {
        if provider.is_empty() {
            return;
        }
        if let Ok(mut g) = self.last_error_provider.lock() {
            *g = Some((provider.to_ascii_lowercase(), Instant::now()));
        }
        let _ = self.usage_tx.send(LiveUsageEvent::Pending);
    }

    /// Current highlighted error provider (empty if none or expired after 10s).
    pub fn error_provider(&self) -> String {
        self.last_error_provider
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref().and_then(|(prov, at)| {
                    (at.elapsed() < ERROR_HIGHLIGHT_DURATION).then(|| prov.clone())
                })
            })
            .unwrap_or_default()
    }

    pub fn active_requests(&self) -> Vec<ActiveRequestInfo> {
        self.active
            .lock()
            .ok()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn active_providers(&self) -> Vec<String> {
        let mut set: Vec<String> = self
            .active_requests()
            .into_iter()
            .filter(|r| !r.provider.is_empty())
            .map(|r| r.provider)
            .collect();
        set.sort();
        set.dedup();
        set
    }

    /// Snapshot matching `global._pendingRequests = { byModel, byAccount }` in `usageRepo.js`.
    pub fn pending_snapshot(&self) -> Value {
        let mut by_model: HashMap<String, i64> = HashMap::new();
        let mut by_account: HashMap<String, HashMap<String, i64>> = HashMap::new();
        for req in self.active_requests() {
            let model_key = if req.provider.is_empty() {
                req.model.clone()
            } else {
                format!("{} ({})", req.model, req.provider)
            };
            *by_model.entry(model_key.clone()).or_insert(0) += 1;
            if let Some(cid) = req.connection_id.filter(|s| !s.is_empty()) {
                *by_account
                    .entry(cid)
                    .or_default()
                    .entry(model_key)
                    .or_insert(0) += 1;
            }
        }
        let bm: Map<String, Value> = by_model.into_iter().map(|(k, v)| (k, json!(v))).collect();
        let ba: Map<String, Value> = by_account
            .into_iter()
            .map(|(cid, counts)| {
                let inner: Map<String, Value> =
                    counts.into_iter().map(|(k, v)| (k, json!(v))).collect();
                (cid, Value::Object(inner))
            })
            .collect();
        json!({ "byModel": bm, "byAccount": ba })
    }

    /// Reference `activeRequests` array: `[{ model, provider, account, count }]`.
    pub fn active_requests_summary(&self, conn_map: &HashMap<String, String>) -> Vec<Value> {
        let mut grouped: HashMap<(String, String, String), i64> = HashMap::new();
        for req in self.active_requests() {
            if let Some(cid) = req.connection_id.filter(|s| !s.is_empty()) {
                let prov = if req.provider.is_empty() {
                    "unknown".to_string()
                } else {
                    req.provider
                };
                *grouped.entry((cid, req.model, prov)).or_insert(0) += 1;
            }
        }
        grouped
            .into_iter()
            .map(|((cid, model, provider), count)| {
                let prefix: String = cid.chars().take(8).collect();
                let account = conn_map
                    .get(&cid)
                    .cloned()
                    .unwrap_or_else(|| format!("Account {prefix}..."));
                json!({
                    "model": model,
                    "provider": provider,
                    "account": account,
                    "count": count,
                })
            })
            .collect()
    }

    fn broadcast_activity(&self) {
        let _ = self.usage_tx.send(LiveUsageEvent::Activity {
            active_providers: self.active_providers(),
        });
    }

    /// Record a completed request in the 200-entry ring buffer and broadcast to SSE listeners.
    pub fn push_request_log(&self, log: LiveRequestLog) {
        if log.status >= 400 && !log.provider.is_empty() {
            if let Ok(mut g) = self.last_error_provider.lock() {
                *g = Some((log.provider.to_ascii_lowercase(), Instant::now()));
            }
        }
        if let Ok(mut guard) = self.recent_logs.lock() {
            if guard.len() >= MAX_LIVE_REQUEST_LOGS {
                guard.pop_front();
            }
            guard.push_back(log.clone());
        }
        let _ = self
            .usage_tx
            .send(LiveUsageEvent::RequestCompleted { log: Box::new(log) });
    }

    /// Return up to `limit` most recent live request logs (newest first).
    pub fn recent_request_logs(&self, limit: usize) -> Vec<LiveRequestLog> {
        self.recent_logs
            .lock()
            .ok()
            .map(|g| g.iter().rev().take(limit).cloned().collect())
            .unwrap_or_default()
    }

    /// Append a plain console log line (matching `consoleLogBuffer.js`).
    pub fn push_console_line(&self, line: impl Into<String>) {
        self.console.push_line(line);
    }

    /// Append a formatted translator / debug console log line and stream to subscribers.
    pub fn push_console_log(
        &self,
        _level: &str,
        category: &str,
        message: impl Into<String>,
        data: Option<Value>,
    ) {
        let msg = message.into();
        let formatted = match data {
            Some(d) => format!("[{category}] {msg} {d}"),
            None => format!("[{category}] {msg}"),
        };
        self.push_console_line(formatted);
    }

    pub fn console_logs(&self) -> Vec<String> {
        self.console.logs()
    }

    pub fn clear_console_logs(&self) {
        self.console.clear();
    }
}

/// RAII guard automatically removing an active request from [`LiveEventHub`] when dropped.
pub struct PendingRequestGuard {
    hub: Arc<LiveEventHub>,
    id: String,
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        self.hub.finish_pending(&self.id);
    }
}

/// Allowlisted translator debug stage filenames (`src/app/api/translator/{load,save}/route.js`).
pub const TRANSLATOR_LOG_FILES: &[&str] = &[
    "1_req_client.json",
    "2_req_source.json",
    "3_req_openai.json",
    "4_req_target.json",
    "5_res_provider.txt",
    "6_res_openai.txt",
    "7_res_client.txt",
    "7_res_client.json",
];

/// `THINKING_LIMITS.frameChars` (`REPLAY_FRAME_CHARS`) — longest SSE line worth logging.
const REASONING_LOG_FRAME_CHARS: usize = 2 * 1024 * 1024;
/// `CHAT_SIGNATURE.idDelimiter`: signed ids are never logged.
const CHAT_SIGNATURE_ID_DELIMITER: &str = "__thought__";
/// `PRIVATE_REASONING_FIELDS`.
const PRIVATE_REASONING_FIELDS: &[&str] = &[
    "reasoning_signature",
    "reasoning_opaque",
    "encrypted_content",
    "thoughtSignature",
    "thought_signature",
    "signature",
    "reasoning_encrypted_content",
    "redactedContent",
    "reasoningOpaque",
    "reasoningEncryptedContent",
    "redactedData",
];
const REDACTED: &str = "[redacted]";

/// `redactReasoning(key, value)` for one member of `parent` (`this?.type` is the parent's type).
fn redact_reasoning_member(parent_type: Option<&str>, key: &str, value: &Value) -> Value {
    if PRIVATE_REASONING_FIELDS.contains(&key) {
        return Value::String(REDACTED.into());
    }
    let typed_signature = matches!(
        (parent_type, key),
        (Some("thinking" | "reasoning.text"), "signature")
            | (Some("redacted_thinking" | "reasoning.encrypted"), "data")
    );
    if typed_signature {
        return Value::String(REDACTED.into());
    }
    if matches!(key, "id" | "tool_call_id" | "call_id")
        && value
            .as_str()
            .is_some_and(|s| s.contains(CHAT_SIGNATURE_ID_DELIMITER))
    {
        return Value::String(REDACTED.into());
    }
    value.clone()
}

/// `JSON.stringify(data, redactReasoning)` — recursion order is irrelevant to the result.
pub fn redact_reasoning(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let parent_type = map.get("type").and_then(Value::as_str);
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(
                    k.clone(),
                    redact_reasoning_member(parent_type, k, &redact_reasoning(v)),
                );
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_reasoning).collect()),
        other => other.clone(),
    }
}

/// `createReasoningLogFilter()` applied to a whole buffered body: complete lines only, oversized
/// frames dropped, `data:` payloads parsed and redacted, unparseable data omitted.
pub fn filter_reasoning_stream(body: &str) -> String {
    static EVENT_LINE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^event: *[\w.-]+$").ok());
    let mut out = String::with_capacity(body.len());
    for line in body.split_inclusive('\n') {
        let Some(text) = line.strip_suffix('\n') else {
            continue;
        };
        if text.len() > REASONING_LOG_FRAME_CHARS {
            continue;
        }
        let trimmed = text.trim();
        let passthrough = trimmed.is_empty()
            || trimmed == "data: [DONE]"
            || EVENT_LINE.as_ref().is_some_and(|re| re.is_match(trimmed));
        if passthrough {
            out.push_str(text);
        } else if let Some(payload) = trimmed.strip_prefix("data:") {
            out.push_str("data: ");
            match serde_json::from_str::<Value>(payload) {
                Ok(parsed) => out.push_str(
                    &serde_json::to_string(&redact_reasoning(&parsed)).unwrap_or_default(),
                ),
                Err(_) => out.push_str("[omitted]"),
            }
        } else {
            continue;
        }
        out.push('\n');
    }
    out
}

/// Write a translator debug stage artifact under `<dataDir>/logs/translator/<filename>`
/// when `ENABLE_REQUEST_LOGS` is active (best-effort async background write).
pub fn write_translator_stage_log(data_dir: &Path, filename: &str, payload: &Value) {
    if !TRANSLATOR_LOG_FILES.contains(&filename) {
        return;
    }
    let dir = data_dir.join("logs").join("translator");
    let path = dir.join(filename);
    let content = match payload {
        Value::String(s) => filter_reasoning_stream(s),
        other => serde_json::to_string_pretty(&redact_reasoning(other))
            .unwrap_or_else(|_| json!({}).to_string()),
    };
    tokio::spawn(async move {
        if tokio::fs::create_dir_all(&dir).await.is_ok() {
            let _ = tokio::fs::write(&path, content).await;
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // unit tests
mod tests {
    use super::*;

    #[test]
    fn reasoning_redaction_masks_signatures_only_in_typed_blocks() {
        let value = json!({
            "type": "thinking",
            "signature": "sig",
            "thoughtSignature": "ts",
            "id": "call__thought__1",
            "tool_call_id": "plain",
            "data": {"type": "redacted_thinking", "data": "enc"},
            "nested": [{"reasoning_opaque": "opaque", "text": "keep"}],
        });
        let out = redact_reasoning(&value);
        assert_eq!(out["signature"], "[redacted]");
        assert_eq!(out["thoughtSignature"], "[redacted]");
        assert_eq!(out["id"], "[redacted]");
        assert_eq!(out["tool_call_id"], "plain");
        assert_eq!(out["data"]["data"], "[redacted]");
        assert_eq!(out["nested"][0]["reasoning_opaque"], "[redacted]");
        assert_eq!(out["nested"][0]["text"], "keep");
        // Typed `data` stays untouched outside `redacted_thinking`/`reasoning.encrypted`.
        assert_eq!(redact_reasoning(&json!({"data": "x"}))["data"], "x");
    }

    #[test]
    fn reasoning_log_filter_keeps_frames_and_drops_bad_data_lines() {
        let body = concat!(
            "event: message_start\n",
            "data: {\"a\":1,\"signature\":\"s\"}\n",
            "data: not-json\n",
            ": comment\n",
            "data: [DONE]\n",
            "\n",
            "data: {\"partial\":",
        );
        assert_eq!(
            filter_reasoning_stream(body),
            concat!(
                "event: message_start\n",
                "data: {\"a\":1,\"signature\":\"[redacted]\"}\n",
                "data: [omitted]\n",
                "data: [DONE]\n",
                "\n",
            )
        );
    }

    #[test]
    fn tracing_console_capture_layer_feeds_live_event_hub() {
        let hub = LiveEventHub::new();
        hub.clear_console_logs();
        let mut rx = hub.subscribe_console();

        let subscriber = tracing_subscriber::registry().with(console_capture_layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                provider = "openai",
                status = 200u16,
                "live console capture test"
            );
        });

        let logs = hub.console_logs();
        assert!(
            logs.iter()
                .any(|l| l.contains("live console capture test") && l.contains("provider=openai")),
            "expected tracing event in LiveEventHub console_logs, got: {logs:?}"
        );

        let evt = rx
            .try_recv()
            .expect("expected broadcast ConsoleLogEvent::Line");
        match evt {
            ConsoleLogEvent::Line(line) => {
                assert!(line.contains("live console capture test"));
                assert!(line.contains("status=200"));
            }
            ConsoleLogEvent::Clear => panic!("expected Line event, got Clear"),
        }

        hub.clear_console_logs();
        assert!(hub.console_logs().is_empty());
        assert!(matches!(rx.try_recv(), Ok(ConsoleLogEvent::Clear)));
    }

    #[test]
    fn file_log_layer_mirrors_events_to_server_log() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("server.log");
        let layer = FileLogLayer::open(&log_path, false).unwrap();

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(port = 20128u16, "gateway listening for file log test");
        });

        let contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(contents.contains("gateway listening for file log test"));
        assert!(contents.contains("port=20128"));
    }
}

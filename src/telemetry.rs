//! Structured `tracing` initialization, live request/activity event bus,
//! translator console log buffer, and 7-stage file debug logger
//! (reference: `open-sse/utils/requestLogger.js`, `src/lib/db/repos/usageRepo.js`,
//! `src/lib/consoleLogBuffer.js`).

use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

const MAX_LIVE_REQUEST_LOGS: usize = 200;
const MAX_CONSOLE_LOGS: usize = 500;
const ERROR_HIGHLIGHT_DURATION: Duration = Duration::from_secs(10);

/// Initialize tracing with human-readable or JSON output.
/// Safe to call multiple times (ignores subsequent calls).
pub fn init_tracing(level: &str, json_fmt: bool) {
    let filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    if json_fmt {
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(fmt::layer().json().with_target(true))
            .try_init();
    } else {
        let _ = tracing_subscriber::registry()
            .with(filter)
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
    console_logs: Mutex<VecDeque<String>>,
    last_error_provider: Mutex<Option<(String, Instant)>>,
    usage_tx: broadcast::Sender<LiveUsageEvent>,
    console_tx: broadcast::Sender<ConsoleLogEvent>,
}

impl Default for LiveEventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveEventHub {
    pub fn new() -> Self {
        let (usage_tx, _) = broadcast::channel(256);
        let (console_tx, _) = broadcast::channel(256);
        Self {
            active: Mutex::new(HashMap::new()),
            recent_logs: Mutex::new(VecDeque::with_capacity(MAX_LIVE_REQUEST_LOGS)),
            console_logs: Mutex::new(VecDeque::with_capacity(MAX_CONSOLE_LOGS)),
            last_error_provider: Mutex::new(None),
            usage_tx,
            console_tx,
        }
    }

    pub fn subscribe_usage(&self) -> broadcast::Receiver<LiveUsageEvent> {
        self.usage_tx.subscribe()
    }

    pub fn subscribe_console(&self) -> broadcast::Receiver<ConsoleLogEvent> {
        self.console_tx.subscribe()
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
        let cleaned = strip_ansi(&line.into());
        if let Ok(mut guard) = self.console_logs.lock() {
            if guard.len() >= MAX_CONSOLE_LOGS {
                guard.pop_front();
            }
            guard.push_back(cleaned.clone());
        }
        let _ = self.console_tx.send(ConsoleLogEvent::Line(cleaned));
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
        self.console_logs
            .lock()
            .ok()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn clear_console_logs(&self) {
        if let Ok(mut guard) = self.console_logs.lock() {
            guard.clear();
        }
        let _ = self.console_tx.send(ConsoleLogEvent::Clear);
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

/// Write a translator debug stage artifact under `<dataDir>/logs/translator/<filename>`
/// when `ENABLE_REQUEST_LOGS` is active (best-effort async background write).
pub fn write_translator_stage_log(data_dir: &Path, filename: &str, payload: &Value) {
    if !TRANSLATOR_LOG_FILES.contains(&filename) {
        return;
    }
    let dir = data_dir.join("logs").join("translator");
    let path = dir.join(filename);
    let content = match payload {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| json!({}).to_string()),
    };
    tokio::spawn(async move {
        if tokio::fs::create_dir_all(&dir).await.is_ok() {
            let _ = tokio::fs::write(&path, content).await;
        }
    });
}

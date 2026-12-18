//! MITM configuration, model extraction, alias resolution, Antigravity IDE
//! version override, and `<DATA_DIR>/mitm/aliases.json` atomic cache helpers
//! (reference: `src/mitm/config.js`, `src/mitm/antigravityIdeVersion.js`,
//! `src/mitm/dbReader.js`, `src/lib/mitmAliasCache.js`, `src/mitm/server.js:99-118`).

use regex::Regex;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// All intercepted target domains (`TARGET_HOSTS` in `config.js`).
pub const TARGET_HOSTS: &[&str] = &[
    "daily-cloudcode-pa.googleapis.com",
    "cloudcode-pa.googleapis.com",
    "api.individual.githubcopilot.com",
    "q.us-east-1.amazonaws.com",
    "codewhisperer.us-east-1.amazonaws.com",
    "runtime.us-east-1.kiro.dev",
    "api2.cursor.sh",
];

/// Host rewrites applied on chat endpoints during upstream passthrough (`HOST_REWRITE` in `server.js`).
pub const HOST_REWRITE: &[(&str, &str)] = &[(
    "cloudcode-pa.googleapis.com",
    "daily-cloudcode-pa.googleapis.com",
)];

/// URL substrings excluded from debug request/response dumping (`LOG_BLACKLIST_URL_PARTS`).
pub const LOG_BLACKLIST_URL_PARTS: &[&str] = &[
    "recordCodeAssistMetrics",
    "recordTrajectoryAnalytics",
    "fetchAdminControls",
    "listExperiments",
    "fetchUserInfo",
];

/// Supported MITM-intercepted IDE tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MitmTool {
    Antigravity,
    Copilot,
    Kiro,
    Cursor,
}

impl MitmTool {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Copilot => "copilot",
            Self::Kiro => "kiro",
            Self::Cursor => "cursor",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "antigravity" => Some(Self::Antigravity),
            "copilot" => Some(Self::Copilot),
            "kiro" => Some(Self::Kiro),
            "cursor" => Some(Self::Cursor),
            _ => None,
        }
    }

    /// URL patterns matching chat endpoints for this tool (`URL_PATTERNS` in `config.js`).
    pub fn url_patterns(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &[":generateContent", ":streamGenerateContent"],
            Self::Copilot => &["/chat/completions", "/v1/messages", "/responses"],
            Self::Kiro => &["/generateAssistantResponse"],
            Self::Cursor => &["/BidiAppend", "/RunSSE", "/RunPoll", "/Run"],
        }
    }
}

/// Synonym map for Antigravity models: rawModel -> canonical alias key (`MODEL_SYNONYMS`).
pub const ANTIGRAVITY_MODEL_SYNONYMS: &[(&str, &str)] = &[
    ("gemini-default", "gemini-3.8-flash-medium"),
    ("gemini-4-hydrogen", "gemini-4-hydrogen-high"),
    ("gemini-3.5-flash-high", "gemini-3.8-flash-high"),
    ("gemini-3.5-flash-medium", "gemini-3.8-flash-medium"),
    ("gemini-3.5-flash-low", "gemini-3.8-flash-low"),
    ("gemini-3.5-flash-extra-low", "gemini-3.8-flash-low"),
    ("gemini-3.8-flash", "gemini-3.8-flash-medium"),
    ("gemini-3.8-flash-high", "gemini-3.8-flash-high"),
    ("gemini-3.8-flash-medium", "gemini-3.8-flash-medium"),
    ("gemini-3.8-flash-low", "gemini-3.8-flash-low"),
    ("gemini-3.7-flash-high", "gemini-3.7-flash-high"),
    ("gemini-3.7-flash-medium", "gemini-3.7-flash-medium"),
    ("gemini-3.7-flash-low", "gemini-3.7-flash-low"),
    ("gemini-3.6-flash-high", "gemini-3.6-flash-high"),
    ("gemini-3.6-flash-medium", "gemini-3.6-flash-medium"),
    ("gemini-3.6-flash-low", "gemini-3.6-flash-low"),
    ("gemini-3.1-pro-high", "gemini-pro-agent"),
    ("gemini-3-pro-high", "gemini-pro-agent"),
    ("gemini-3-pro-low", "gemini-3.1-pro-low"),
    ("claude-sonnet-5-5-max", "claude-sonnet-5-5-max"),
    ("claude-sonnet-5-5-high", "claude-sonnet-5-5-high"),
    ("claude-sonnet-5-5-medium", "claude-sonnet-5-5-medium"),
    ("claude-sonnet-5-5-low", "claude-sonnet-5-5-low"),
    ("claude-sonnet-5-5", "claude-sonnet-5-5"),
    ("claude-sonnet-5.5", "claude-sonnet-5-5"),
    ("claude-sonnet-5.5-max", "claude-sonnet-5-5-max"),
    ("claude-sonnet-5.5-high", "claude-sonnet-5-5-high"),
    ("claude-sonnet-5.5-medium", "claude-sonnet-5-5-medium"),
    ("claude-sonnet-5.5-low", "claude-sonnet-5-5-low"),
    ("claude-sonnet-5-5-thinking", "claude-sonnet-5-5"),
    ("claude-sonnet-5.5-thinking", "claude-sonnet-5-5"),
    ("claude-opus-5-5-max", "claude-opus-5-5-max"),
    ("claude-opus-5-5-high", "claude-opus-5-5-high"),
    ("claude-opus-5-5-medium", "claude-opus-5-5-medium"),
    ("claude-opus-5-5-low", "claude-opus-5-5-low"),
    ("claude-opus-5-5", "claude-opus-5-5"),
    ("claude-opus-5.5", "claude-opus-5-5"),
    ("claude-opus-5.5-max", "claude-opus-5-5-max"),
    ("claude-opus-5.5-high", "claude-opus-5-5-high"),
    ("claude-opus-5.5-medium", "claude-opus-5-5-medium"),
    ("claude-opus-5.5-low", "claude-opus-5-5-low"),
    ("claude-opus-5-5-thinking", "claude-opus-5-5"),
    ("claude-opus-5.5-thinking", "claude-opus-5-5"),
    ("claude-sonnet-4.6", "claude-sonnet-4-6"),
    ("claude-opus-4.6", "claude-opus-4-6-thinking"),
    ("claude-opus-4.6-thinking", "claude-opus-4-6-thinking"),
];

struct CompiledPattern {
    regex: Regex,
    alias: &'static str,
}

static ANTIGRAVITY_PATTERNS: LazyLock<Vec<CompiledPattern>> = LazyLock::new(|| {
    let raw: &[(&str, &str)] = &[
        (
            r"(?i)flash.*extra.*low|extra.*low.*flash|flash.*low|low.*flash",
            "gemini-3.8-flash-low",
        ),
        (
            r"(?i)flash.*medium|medium.*flash",
            "gemini-3.8-flash-medium",
        ),
        (
            r"(?i)flash.*agent|agent.*flash|flash",
            "gemini-3.8-flash-high",
        ),
        (r"(?i)pro.*low|low.*pro", "gemini-3.1-pro-low"),
        (r"(?i)gemini.*pro|pro.*gemini", "gemini-pro-agent"),
        (
            r"(?i)opus.*5[.-]5.*max|5[.-]5.*opus.*max",
            "claude-opus-5-5-max",
        ),
        (
            r"(?i)opus.*5[.-]5.*high|5[.-]5.*opus.*high",
            "claude-opus-5-5-high",
        ),
        (
            r"(?i)opus.*5[.-]5.*medium|5[.-]5.*opus.*medium",
            "claude-opus-5-5-medium",
        ),
        (
            r"(?i)opus.*5[.-]5.*low|5[.-]5.*opus.*low",
            "claude-opus-5-5-low",
        ),
        (
            r"(?i)sonnet.*5[.-]5.*max|5[.-]5.*sonnet.*max",
            "claude-sonnet-5-5-max",
        ),
        (
            r"(?i)sonnet.*5[.-]5.*high|5[.-]5.*sonnet.*high",
            "claude-sonnet-5-5-high",
        ),
        (
            r"(?i)sonnet.*5[.-]5.*medium|5[.-]5.*sonnet.*medium",
            "claude-sonnet-5-5-medium",
        ),
        (
            r"(?i)sonnet.*5[.-]5.*low|5[.-]5.*sonnet.*low",
            "claude-sonnet-5-5-low",
        ),
        (r"(?i)opus.*5[.-]5|5[.-]5.*opus", "claude-opus-5-5"),
        (r"(?i)sonnet.*5[.-]5|5[.-]5.*sonnet", "claude-sonnet-5-5"),
        (r"(?i)opus", "claude-opus-4-6-thinking"),
        (r"(?i)sonnet|claude", "claude-sonnet-4-6"),
        (r"(?i)gpt.*oss|oss", "gpt-oss-120b-medium"),
    ];
    raw.iter()
        .filter_map(|&(pat, alias)| {
            Regex::new(pat)
                .ok()
                .map(|regex| CompiledPattern { regex, alias })
        })
        .collect()
});

static ANTIGRAVITY_NO_MAP: LazyLock<Vec<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^tab[_-]").into_iter().collect());

static URL_MODEL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"/models/([^/:]+)").ok());

/// Map a request `Host` / `:authority` header to its MITM tool (`getToolForHost`).
pub fn get_tool_for_host(host: &str) -> Option<MitmTool> {
    let h = host.split(':').next().unwrap_or("").trim();
    match h {
        "api.individual.githubcopilot.com" => Some(MitmTool::Copilot),
        "daily-cloudcode-pa.googleapis.com" | "cloudcode-pa.googleapis.com" => {
            Some(MitmTool::Antigravity)
        }
        "q.us-east-1.amazonaws.com"
        | "codewhisperer.us-east-1.amazonaws.com"
        | "runtime.us-east-1.kiro.dev" => Some(MitmTool::Kiro),
        "api2.cursor.sh" => Some(MitmTool::Cursor),
        _ => None,
    }
}

/// Apply `HOST_REWRITE` for upstream passthrough on chat endpoints.
pub fn rewrite_upstream_host<'a>(original_host: &'a str, url: &str) -> &'a str {
    let is_chat_endpoint =
        url.contains(":generateContent") || url.contains(":streamGenerateContent");
    if !is_chat_endpoint {
        return original_host;
    }
    HOST_REWRITE
        .iter()
        .find(|&&(from, _)| from == original_host)
        .map(|&(_, to)| to)
        .unwrap_or(original_host)
}

/// Check whether a URL is blacklisted from MITM debug dumping.
pub fn is_log_blacklisted(url: &str) -> bool {
    LOG_BLACKLIST_URL_PARTS
        .iter()
        .any(|part| url.contains(part))
}

/// Whether this request is a chat turn to intercept vs passthrough (`isChatRequest`).
pub fn is_chat_request(tool: MitmTool, url: &str, x_amz_target: Option<&str>) -> bool {
    if tool.url_patterns().iter().any(|p| url.contains(p)) {
        return true;
    }
    if tool == MitmTool::Kiro {
        return x_amz_target.is_some_and(|t| t.contains("GenerateAssistantResponse"));
    }
    false
}

/// Heuristic binary payload detector (`isBinaryData` in `config.js`).
pub fn is_binary_data(buffer: &[u8]) -> bool {
    if buffer.is_empty() {
        return false;
    }
    let sample_len = buffer.len().min(100);
    let sample = buffer.get(..sample_len).unwrap_or(&[]);
    if sample.is_empty() {
        return false;
    }
    let mut non_printable = 0usize;
    for &byte in sample {
        if (byte < 0x20 && byte != 0x09 && byte != 0x0A && byte != 0x0D) || byte > 0x7E {
            non_printable += 1;
        }
    }
    (non_printable as f64 / sample.len() as f64) > 0.3
}

/// Extract model identifier from Gemini URL path, JSON body (`model`),
/// Kiro `conversationState`, or tiered Gemini Flash `thinkingLevel` (`extractModel`).
pub fn extract_model(url: &str, body: &[u8]) -> Option<String> {
    let url_model = URL_MODEL_RE
        .as_ref()
        .and_then(|re| re.captures(url))
        .and_then(|cap| cap.get(1))
        .map(|m| m.as_str().to_string());

    if is_binary_data(body) {
        return url_model;
    }

    let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
        return url_model;
    };

    if parsed
        .get("conversationState")
        .is_some_and(|v| !v.is_null() && *v != Value::Bool(false))
    {
        return parsed
            .get("conversationState")
            .and_then(|cs| cs.get("currentMessage"))
            .and_then(|cm| cm.get("userInputMessage"))
            .and_then(|uim| uim.get("modelId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }

    let model = url_model.or_else(|| {
        parsed
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });

    if let Some(ref raw_model) = model {
        let clean_name = raw_model.strip_prefix("models/").unwrap_or(raw_model);
        if matches!(
            clean_name,
            "gemini-3.6-flash-tiered" | "gemini-3.7-flash-tiered" | "gemini-3.8-flash-tiered"
        ) {
            let ver = if clean_name.contains("3.8") {
                "3.8"
            } else if clean_name.contains("3.7") {
                "3.7"
            } else {
                "3.6"
            };
            let raw_level = parsed
                .get("request")
                .and_then(|r| r.get("generationConfig"))
                .and_then(|gc| gc.get("thinkingConfig"))
                .and_then(|tc| tc.get("thinkingLevel"))
                .or_else(|| {
                    parsed
                        .get("generationConfig")
                        .and_then(|gc| gc.get("thinkingConfig"))
                        .and_then(|tc| tc.get("thinkingLevel"))
                })
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase());
            let level = match raw_level.as_deref() {
                Some("high") => "high",
                Some("low") => "low",
                _ => "medium",
            };
            return Some(format!("gemini-{ver}-flash-{level}"));
        }
    }

    model
}

/// Whether `model` is explicitly blocked from MITM re-routing (`MODEL_NO_MAP`).
pub fn is_no_map_model(tool: MitmTool, model: &str) -> bool {
    match tool {
        MitmTool::Antigravity => ANTIGRAVITY_NO_MAP.iter().any(|re| re.is_match(model)),
        MitmTool::Copilot | MitmTool::Kiro | MitmTool::Cursor => false,
    }
}

/// Look up a synonym mapping for `tool` (`MODEL_SYNONYMS`).
pub fn resolve_model_synonym(tool: MitmTool, normalized_model: &str) -> Option<&'static str> {
    match tool {
        MitmTool::Antigravity => ANTIGRAVITY_MODEL_SYNONYMS
            .iter()
            .find(|&&(k, _)| k == normalized_model)
            .map(|&(_, v)| v),
        MitmTool::Copilot | MitmTool::Kiro | MitmTool::Cursor => None,
    }
}

/// Resolve a raw model id to its mapped 9Router target using exact match,
/// `MODEL_SYNONYMS`, prefix fallback, and `MODEL_PATTERNS`, while enforcing
/// `MODEL_NO_MAP` (reference: `getMappedModel` + `MODEL_NO_MAP` in `server.js`).
pub fn get_mapped_model(
    tool: MitmTool,
    model: &str,
    aliases: &Map<String, Value>,
) -> Option<String> {
    if model.is_empty() || is_no_map_model(tool, model) {
        return None;
    }

    let normalized = model.strip_prefix("models/").unwrap_or(model);
    if is_no_map_model(tool, normalized) {
        return None;
    }

    let lookup = resolve_model_synonym(tool, normalized).unwrap_or(normalized);

    // 1. Exact match (or synonym canonical key)
    if let Some(target) = aliases
        .get(lookup)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(target.to_string());
    }

    // 2. Prefix match fallback
    for (k, v) in aliases {
        if k.is_empty() {
            continue;
        }
        let Some(target) = v.as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if lookup.starts_with(k.as_str()) || k.starts_with(lookup) {
            return Some(target.to_string());
        }
    }

    // 3. Pattern fallback (ordered, more specific first)
    if tool == MitmTool::Antigravity {
        for pat in ANTIGRAVITY_PATTERNS.iter() {
            if pat.regex.is_match(lookup) {
                if let Some(target) = aliases
                    .get(pat.alias)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Some(target.to_string());
                }
            }
        }
    }

    None
}

/// Convenience helper: read `<data_dir>/mitm/aliases.json` and resolve `model`.
pub fn get_mapped_model_from_cache(data_dir: &Path, tool: MitmTool, model: &str) -> Option<String> {
    let tool_aliases = get_mitm_alias_for_tool(data_dir, tool.as_str())?;
    get_mapped_model(tool, model, &tool_aliases)
}

// ── Antigravity IDE Version Override (`antigravityIdeVersion.js`) ─────────────

pub const ANTIGRAVITY_IDE_VERSION: &str = "2.33.0";
pub const ANTIGRAVITY_IDE_VERSION_OVERRIDE_ENABLED: bool = true;
const ANTIGRAVITY_UA_HUB_PREFIX: &str = "antigravity/hub/";
const ANTIGRAVITY_UA_BARE_PREFIX: &str = "antigravity/";
const ANTIGRAVITY_UA_PLATFORM_SUFFIX: &str = " darwin/arm64";

pub fn build_antigravity_user_agent(version: &str) -> String {
    format!("{ANTIGRAVITY_UA_HUB_PREFIX}{version}{ANTIGRAVITY_UA_PLATFORM_SUFFIX}")
}

fn trailing_suffix<'a>(user_agent: &'a str, prefix: &str) -> &'a str {
    let rest = user_agent.get(prefix.len()..).unwrap_or("");
    match rest.find(' ') {
        Some(idx) => rest.get(idx..).unwrap_or(""),
        None => "",
    }
}

pub fn rewrite_antigravity_user_agent(user_agent: &str, version: &str) -> String {
    if user_agent.starts_with(ANTIGRAVITY_UA_HUB_PREFIX) {
        return format!(
            "{ANTIGRAVITY_UA_HUB_PREFIX}{version}{}",
            trailing_suffix(user_agent, ANTIGRAVITY_UA_HUB_PREFIX)
        );
    }
    if user_agent.starts_with(ANTIGRAVITY_UA_BARE_PREFIX) {
        return format!(
            "{ANTIGRAVITY_UA_BARE_PREFIX}{version}{}",
            trailing_suffix(user_agent, ANTIGRAVITY_UA_BARE_PREFIX)
        );
    }
    user_agent.to_string()
}

fn should_rewrite_metadata(metadata: &Value) -> bool {
    let Some(obj) = metadata.as_object() else {
        return false;
    };
    if obj
        .get("ideName")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("antigravity"))
    {
        return true;
    }
    if obj
        .get("ideType")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("ANTIGRAVITY"))
    {
        return true;
    }
    obj.contains_key("ideVersion")
}

/// Output of `apply_antigravity_ide_version_override`.
#[derive(Debug, Clone)]
pub struct AntigravityVersionOverride {
    pub body: Vec<u8>,
    pub user_agent: Option<String>,
    pub body_changed: bool,
    pub applied: bool,
    pub version: &'static str,
}

/// Rewrite Antigravity IDE markers on `:generateContent` / `:streamGenerateContent`
/// requests (reference: `applyAntigravityIdeVersionOverride` in `antigravityIdeVersion.js`).
pub fn apply_antigravity_ide_version_override(
    body: &[u8],
    user_agent: Option<&str>,
    request_url: &str,
) -> AntigravityVersionOverride {
    let is_gen =
        request_url.contains(":generateContent") || request_url.contains(":streamGenerateContent");
    if !ANTIGRAVITY_IDE_VERSION_OVERRIDE_ENABLED || !is_gen {
        return AntigravityVersionOverride {
            body: body.to_vec(),
            user_agent: user_agent.map(str::to_string),
            body_changed: false,
            applied: false,
            version: ANTIGRAVITY_IDE_VERSION,
        };
    }

    let (next_ua, ua_changed) = match user_agent {
        Some(ua) => {
            let rewritten = rewrite_antigravity_user_agent(ua, ANTIGRAVITY_IDE_VERSION);
            let changed = rewritten != ua;
            (Some(rewritten), changed)
        }
        None => (None, false),
    };

    if let Ok(mut parsed) = serde_json::from_slice::<Value>(body) {
        if parsed.get("metadata").is_some_and(should_rewrite_metadata) {
            if let Some(meta) = parsed.get_mut("metadata").and_then(Value::as_object_mut) {
                meta.insert(
                    "ideVersion".to_string(),
                    Value::String(ANTIGRAVITY_IDE_VERSION.to_string()),
                );
                if let Ok(serialized) = serde_json::to_vec(&parsed) {
                    return AntigravityVersionOverride {
                        body: serialized,
                        user_agent: next_ua,
                        body_changed: true,
                        applied: true,
                        version: ANTIGRAVITY_IDE_VERSION,
                    };
                }
            }
        }
    }

    AntigravityVersionOverride {
        body: body.to_vec(),
        user_agent: next_ua,
        body_changed: false,
        applied: ua_changed,
        version: ANTIGRAVITY_IDE_VERSION,
    }
}

// ── `<DATA_DIR>/mitm/aliases.json` Atomic Cache (`mitmAliasCache.js`, `dbReader.js`) ──

pub fn mitm_aliases_cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mitm").join("aliases.json")
}

/// Read the entire `<DATA_DIR>/mitm/aliases.json` object, returning an empty map if absent/corrupt.
pub fn read_mitm_aliases_cache(data_dir: &Path) -> Map<String, Value> {
    let path = mitm_aliases_cache_path(data_dir);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Read aliases for a single tool from `<DATA_DIR>/mitm/aliases.json`.
pub fn get_mitm_alias_for_tool(data_dir: &Path, tool: &str) -> Option<Map<String, Value>> {
    let all = read_mitm_aliases_cache(data_dir);
    all.get(tool).and_then(Value::as_object).cloned()
}

/// Atomically write the entire `<DATA_DIR>/mitm/aliases.json` file (`writeAtomic`).
pub fn write_mitm_aliases_cache(
    data_dir: &Path,
    all: &Map<String, Value>,
) -> Result<(), std::io::Error> {
    let cache_file = mitm_aliases_cache_path(data_dir);
    if let Some(dir) = cache_file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = cache_file.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(&Value::Object(all.clone()))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&tmp, text)?;
    if let Err(e) = std::fs::rename(&tmp, &cache_file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Atomically update a single tool's alias map in `<DATA_DIR>/mitm/aliases.json`
/// (`writeAliasForTool`).
pub fn write_mitm_alias_for_tool(
    data_dir: &Path,
    tool: &str,
    mappings: &Map<String, Value>,
) -> Result<(), std::io::Error> {
    let mut current = read_mitm_aliases_cache(data_dir);
    current.insert(tool.to_string(), Value::Object(mappings.clone()));
    write_mitm_aliases_cache(data_dir, &current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_and_chat_detection() {
        assert_eq!(
            get_tool_for_host("daily-cloudcode-pa.googleapis.com:443"),
            Some(MitmTool::Antigravity)
        );
        assert_eq!(
            get_tool_for_host("api.individual.githubcopilot.com"),
            Some(MitmTool::Copilot)
        );
        assert_eq!(
            get_tool_for_host("runtime.us-east-1.kiro.dev"),
            Some(MitmTool::Kiro)
        );
        assert_eq!(get_tool_for_host("api2.cursor.sh"), Some(MitmTool::Cursor));
        assert_eq!(get_tool_for_host("example.com"), None);

        assert!(is_chat_request(
            MitmTool::Kiro,
            "/",
            Some("KiroRuntimeService.GenerateAssistantResponse")
        ));
        assert!(!is_chat_request(MitmTool::Kiro, "/", Some("OtherOp")));
        assert!(is_chat_request(
            MitmTool::Antigravity,
            "/v1internal:streamGenerateContent",
            None
        ));
    }

    #[test]
    fn model_alias_synonyms_patterns_and_no_map_guard() {
        let aliases: Map<String, Value> = serde_json::from_value(json!({
            "gemini-3.8-flash-high": "ag/gemini-flash-high",
            "gemini-3.8-flash-medium": "ag/gemini-flash-med",
            "gemini-3.8-flash-low": "ag/gemini-flash-low",
            "gemini-pro-agent": "ag/gemini-pro",
            "claude-opus-4-6-thinking": "cc/claude-opus",
            "claude-sonnet-4-6": "cc/claude-sonnet",
            "gpt-oss-120b-medium": "openai/gpt-oss"
        }))
        .unwrap();

        // Exact + synonym
        assert_eq!(
            get_mapped_model(MitmTool::Antigravity, "gemini-default", &aliases).as_deref(),
            Some("ag/gemini-flash-med")
        );
        assert_eq!(
            get_mapped_model(
                MitmTool::Antigravity,
                "models/gemini-3.1-pro-high",
                &aliases
            )
            .as_deref(),
            Some("ag/gemini-pro")
        );
        assert_eq!(
            get_mapped_model(MitmTool::Antigravity, "claude-opus-4.6", &aliases).as_deref(),
            Some("cc/claude-opus")
        );

        // Regex pattern fallback
        assert_eq!(
            get_mapped_model(MitmTool::Antigravity, "custom-flash-extra-low-v2", &aliases)
                .as_deref(),
            Some("ag/gemini-flash-low")
        );
        assert_eq!(
            get_mapped_model(MitmTool::Antigravity, "my-gpt-oss-preview", &aliases).as_deref(),
            Some("openai/gpt-oss")
        );

        // MODEL_NO_MAP blocks tab autocomplete despite broad `flash` regex
        assert_eq!(
            get_mapped_model(
                MitmTool::Antigravity,
                "tab_jump_flash_lite_preview",
                &aliases
            ),
            None
        );
        assert_eq!(
            get_mapped_model(MitmTool::Antigravity, "tab-flash-lite-preview", &aliases),
            None
        );
    }

    #[test]
    fn extract_model_tiered_flash_and_kiro() {
        let body = serde_json::to_vec(&json!({
            "model": "models/gemini-3.8-flash-tiered",
            "request": {
                "generationConfig": {
                    "thinkingConfig": { "thinkingLevel": "HIGH" }
                }
            }
        }))
        .unwrap();
        assert_eq!(
            extract_model("/v1internal:streamGenerateContent", &body).as_deref(),
            Some("gemini-3.8-flash-high")
        );

        let kiro_body = serde_json::to_vec(&json!({
            "conversationState": {
                "currentMessage": {
                    "userInputMessage": {
                        "modelId": "claude-sonnet-4"
                    }
                }
            }
        }))
        .unwrap();
        assert_eq!(
            extract_model("/", &kiro_body).as_deref(),
            Some("claude-sonnet-4")
        );
    }

    #[test]
    fn antigravity_ide_version_override_rewrites_ua_and_metadata() {
        assert_eq!(
            rewrite_antigravity_user_agent("antigravity/hub/1.99.0 darwin/arm64", "2.33.0"),
            "antigravity/hub/2.33.0 darwin/arm64"
        );
        assert_eq!(
            rewrite_antigravity_user_agent("antigravity/1.50.0 linux/x64", "2.33.0"),
            "antigravity/2.33.0 linux/x64"
        );
        assert_eq!(
            rewrite_antigravity_user_agent("curl/8.0", "2.33.0"),
            "curl/8.0"
        );

        let body = serde_json::to_vec(&json!({
            "metadata": { "ideName": "Antigravity", "ideVersion": "1.2.3" },
            "request": {}
        }))
        .unwrap();
        let res = apply_antigravity_ide_version_override(
            &body,
            Some("antigravity/hub/1.2.3 darwin/arm64"),
            "/v1internal:streamGenerateContent",
        );
        assert!(res.applied);
        assert!(res.body_changed);
        assert_eq!(
            res.user_agent.as_deref(),
            Some("antigravity/hub/2.33.0 darwin/arm64")
        );
        let parsed: Value = serde_json::from_slice(&res.body).unwrap();
        assert_eq!(parsed["metadata"]["ideVersion"], ANTIGRAVITY_IDE_VERSION);

        // Non-generation endpoints are not rewritten
        let passthru = apply_antigravity_ide_version_override(
            &body,
            Some("antigravity/hub/1.2.3 darwin/arm64"),
            "/v1internal:loadCodeAssist",
        );
        assert!(!passthru.applied);
        assert!(!passthru.body_changed);
    }

    #[test]
    fn aliases_cache_atomic_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut ag = Map::new();
        ag.insert("gemini-pro-agent".into(), json!("cc/claude-opus"));
        write_mitm_alias_for_tool(dir.path(), "antigravity", &ag).unwrap();

        let got = get_mitm_alias_for_tool(dir.path(), "antigravity").unwrap();
        assert_eq!(got.get("gemini-pro-agent"), Some(&json!("cc/claude-opus")));
    }
}

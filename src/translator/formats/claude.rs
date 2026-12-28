//! Claude request finalisation and tool-name cloaking
//! (reference: `open-sse/translator/formats/claude.js`, `open-sse/utils/claudeCloaking.js`).
//!
//! OWNER: translator agent "claude". Signatures below are the contract used by
//! `translator::pipeline`; implementations are ported from the reference.

#[path = "claude_cloaking.rs"]
mod cloaking;
#[path = "claude_signature.rs"]
mod signature;
#[path = "claude_thinking_store.rs"]
mod thinking_store;

use crate::formats::Format;
use crate::registry;
use crate::registry::capabilities::get_capabilities_for_model;
use crate::registry::replay::{resolve_thinking_replay, ThinkingReplay};
use crate::translator::concerns::{js_string, truthy};
use crate::translator::schema::{claude_block, role, DEFAULT_MAX_TOKENS};
use crate::types::{Credentials, RawHeaders};
use axum::http::HeaderMap;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

/// System prompt identifying Claude Code (`CLAUDE_SYSTEM_PROMPT` in `config/appConstants.js`).
pub const CLAUDE_SYSTEM_PROMPT: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

const TRAILING_USER_PLACEHOLDER: &str = "Continue.";
const SIGNATURE_WARN_PREFIX_LEN: usize = 4;
const MAX_WARNED_SIGNATURE_PREFIXES: usize = 100;

static HAIKU_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)haiku").ok());
static HAIKU_VER_AFTER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)haiku[-._]?(\d+)").ok());
static HAIKU_VER_BEFORE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[^\d.])(\d+)(?:[-._]\d+)?[-._]?haiku").ok());
static CLAUDE_SERVER_TOOL_USE_ID: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^srvtoolu_[a-zA-Z0-9_]+$").ok());
static MID_CONVERSATION_SYSTEM_MODEL: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^claude-(opus|fable|sonnet-5-5|haiku-5-5)").ok());
static WARNED_SIGNATURE_PREFIXES: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub use thinking_store::{
    build_thinking_recovery_body, forget_claude_thinking, hydrate_claude_thinking,
    is_known_claude_signature, remember_claude_signatures, restore_claude_thinking,
    store_claude_thinking,
};

fn cache_control_5m() -> Value {
    json!({ "type": "ephemeral" })
}

fn cache_control_1h() -> Value {
    json!({ "type": "ephemeral", "ttl": "1h" })
}

/// `lastCacheableToolIndex(tools)`: last tool whose `defer_loading !== true`.
pub fn last_cacheable_tool_index(tools: &[Value]) -> Option<usize> {
    tools
        .iter()
        .rposition(|t| t.get("defer_loading") != Some(&Value::Bool(true)))
}

fn is_contentful_block(block: &Value) -> bool {
    let Some(btype) = block.get("type").and_then(Value::as_str) else {
        return false;
    };
    if btype == claude_block::TEXT {
        return block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    }
    matches!(
        btype,
        claude_block::TOOL_USE
            | claude_block::TOOL_RESULT
            | claude_block::IMAGE
            | claude_block::DOCUMENT
            | claude_block::CONTAINER_UPLOAD
    )
}

/// `hasValidContent(msg)`.
pub fn has_valid_content(msg: &Value) -> bool {
    match msg.get("content") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(v @ Value::Object(_)) => is_contentful_block(v),
        Some(Value::Array(arr)) => arr.iter().any(is_contentful_block),
        _ => false,
    }
}

fn normalize_message_content(msg: &mut Value) {
    let Some(obj) = msg.as_object_mut() else {
        return;
    };
    if let Some(c) = obj.get_mut("content") {
        if let Some(cobj) = c.as_object_mut() {
            cobj.shift_remove("cache_control");
            let taken = std::mem::replace(c, Value::Null);
            *c = Value::Array(vec![taken]);
        }
    }
}

fn count_cache_control_blocks(body: &Value) -> usize {
    let mut n = 0;
    if let Some(Value::Array(system)) = body.get("system") {
        for b in system {
            if truthy(b.get("cache_control")) {
                n += 1;
            }
        }
    }
    if let Some(Value::Array(tools)) = body.get("tools") {
        for t in tools {
            if truthy(t.get("cache_control")) {
                n += 1;
            }
        }
    }
    if let Some(Value::Array(messages)) = body.get("messages") {
        for m in messages {
            match m.get("content") {
                Some(Value::Array(blocks)) => {
                    for b in blocks {
                        if truthy(b.get("cache_control")) {
                            n += 1;
                        }
                    }
                }
                Some(Value::Object(c)) if truthy(c.get("cache_control")) => {
                    n += 1;
                }
                _ => {}
            }
        }
    }
    n
}

#[derive(Clone, Copy)]
enum CacheLoc {
    System(usize),
    Tool(usize),
    MsgBlock(usize, usize),
}

fn cap_cache_control_blocks(body: &mut Value) {
    let last_sys_idx = body
        .get("system")
        .and_then(Value::as_array)
        .and_then(|a| a.len().checked_sub(1));
    let last_tool_idx = body
        .get("tools")
        .and_then(Value::as_array)
        .and_then(|a| last_cacheable_tool_index(a));

    let mut head_count = 0usize;
    let mut rest: Vec<CacheLoc> = Vec::new();

    if let Some(Value::Array(system)) = body.get("system") {
        for (i, b) in system.iter().enumerate() {
            if truthy(b.get("cache_control")) {
                if Some(i) == last_sys_idx {
                    head_count += 1;
                } else {
                    rest.push(CacheLoc::System(i));
                }
            }
        }
    }
    if let Some(Value::Array(tools)) = body.get("tools") {
        for (i, t) in tools.iter().enumerate() {
            if truthy(t.get("cache_control")) {
                if Some(i) == last_tool_idx {
                    head_count += 1;
                } else {
                    rest.push(CacheLoc::Tool(i));
                }
            }
        }
    }
    if let Some(Value::Array(messages)) = body.get("messages") {
        for (mi, m) in messages.iter().enumerate() {
            if let Some(Value::Array(blocks)) = m.get("content") {
                for (bi, b) in blocks.iter().enumerate() {
                    if truthy(b.get("cache_control")) {
                        rest.push(CacheLoc::MsgBlock(mi, bi));
                    }
                }
            }
        }
    }

    let keep = 4usize.saturating_sub(head_count);
    let drop_count = rest.len().saturating_sub(keep);
    for loc in rest.into_iter().take(drop_count) {
        match loc {
            CacheLoc::System(i) => {
                if let Some(b) = body
                    .get_mut("system")
                    .and_then(Value::as_array_mut)
                    .and_then(|a| a.get_mut(i))
                    .and_then(Value::as_object_mut)
                {
                    b.shift_remove("cache_control");
                }
            }
            CacheLoc::Tool(i) => {
                if let Some(t) = body
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
                    .and_then(|a| a.get_mut(i))
                    .and_then(Value::as_object_mut)
                {
                    t.shift_remove("cache_control");
                }
            }
            CacheLoc::MsgBlock(mi, bi) => {
                if let Some(b) = body
                    .get_mut("messages")
                    .and_then(Value::as_array_mut)
                    .and_then(|ms| ms.get_mut(mi))
                    .and_then(|m| m.get_mut("content"))
                    .and_then(Value::as_array_mut)
                    .and_then(|bs| bs.get_mut(bi))
                    .and_then(Value::as_object_mut)
                {
                    b.shift_remove("cache_control");
                }
            }
        }
    }
}

fn content_to_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::Array(arr)) => arr.clone(),
        Some(other) => vec![json!({ "type": claude_block::TEXT, "text": other })],
        None => vec![json!({ "type": claude_block::TEXT, "text": null })],
    }
}

/// `fixToolUseOrdering(messages)`.
pub fn fix_tool_use_ordering(mut messages: Vec<Value>) -> Vec<Value> {
    if messages.len() <= 1 {
        return messages;
    }

    // Pass 1: Fix assistant messages with tool_use — remove text after tool_use
    for msg in &mut messages {
        if msg.get("role").and_then(Value::as_str) == Some(role::ASSISTANT) {
            if let Some(Value::Array(content)) = msg.get_mut("content") {
                let has_tool_use = content
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE));
                if has_tool_use {
                    let mut new_content = Vec::with_capacity(content.len());
                    let mut found_tool_use = false;
                    for block in std::mem::take(content) {
                        let btype = block.get("type").and_then(Value::as_str);
                        if btype == Some(claude_block::TOOL_USE) {
                            found_tool_use = true;
                            new_content.push(block);
                        } else if btype == Some(claude_block::THINKING)
                            || btype == Some(claude_block::REDACTED_THINKING)
                            || !found_tool_use
                        {
                            new_content.push(block);
                        }
                    }
                    *content = new_content;
                }
            }
        }
    }

    // Pass 2: Merge consecutive same-role messages
    let mut merged: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        let msg_role = msg.get("role").cloned().unwrap_or(Value::Null);
        let same_role = merged
            .last()
            .is_some_and(|last| last.get("role") == Some(&msg_role));
        if same_role {
            if let Some(last) = merged.last_mut() {
                let last_content = content_to_blocks(last.get("content"));
                let msg_content = content_to_blocks(msg.get("content"));
                let mut tool_results = Vec::new();
                let mut other_content = Vec::new();
                for b in last_content.into_iter().chain(msg_content) {
                    if b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_RESULT) {
                        tool_results.push(b);
                    } else {
                        other_content.push(b);
                    }
                }
                tool_results.extend(other_content);
                if let Some(obj) = last.as_object_mut() {
                    obj.insert("content".into(), Value::Array(tool_results));
                }
            }
        } else {
            let content = content_to_blocks(msg.get("content"));
            let mut m = Map::new();
            m.insert("role".into(), msg_role);
            m.insert("content".into(), Value::Array(content));
            merged.push(Value::Object(m));
        }
    }

    merged
}

fn is_adaptive_thinking_unsupported(model: &str) -> bool {
    if !HAIKU_RE.as_ref().is_some_and(|re| re.is_match(model)) {
        return false;
    }
    let ver = HAIKU_VER_AFTER_RE
        .as_ref()
        .and_then(|re| re.captures(model))
        .and_then(|c| c.get(1))
        .or_else(|| {
            HAIKU_VER_BEFORE_RE
                .as_ref()
                .and_then(|re| re.captures(model))
                .and_then(|c| c.get(1))
        })
        .and_then(|m| m.as_str().parse::<u32>().ok());
    match ver {
        Some(v) => v < 5,
        None => true,
    }
}

/// `claudeReplayPolicy(provider, model)`.
pub fn claude_replay_policy(provider: Option<&str>, model: &str) -> ThinkingReplay {
    match provider.filter(|p| !p.is_empty()) {
        Some(p) => resolve_thinking_replay(p, Format::Claude, model),
        None => ThinkingReplay::default(),
    }
}

/// `handlesThinkingBlocks(provider, policy)`.
fn handles_thinking_blocks(provider: Option<&str>, policy: &ThinkingReplay) -> bool {
    policy.protocol.as_deref() == Some("anthropic")
        || policy.text_only
        || provider.is_some_and(|p| p.starts_with("anthropic-compatible"))
}

/// `isKeepableClaudeBlock(block)` — redacted blocks carry `data`, not `signature`.
fn is_keepable_claude_block(block: &Value, provider: Option<&str>, model: Option<&str>) -> bool {
    let redacted =
        block.get("type").and_then(Value::as_str) == Some(claude_block::REDACTED_THINKING);
    let Some(Value::String(value)) = block.get(if redacted { "data" } else { "signature" }) else {
        return false;
    };
    if value.is_empty() {
        return false;
    }
    redacted || is_keepable_claude_signature(Some(value), provider, model)
}

fn is_keepable_claude_signature(
    sig: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
) -> bool {
    if is_known_claude_signature(sig, provider, model) {
        return true;
    }
    if sig.is_some_and(signature::is_valid_claude_signature) {
        return true;
    }
    if let Some(s) = sig {
        let prefix: String = s.trim().chars().take(SIGNATURE_WARN_PREFIX_LEN).collect();
        if !prefix.is_empty() {
            if let Ok(mut warned) = WARNED_SIGNATURE_PREFIXES.lock() {
                if !warned.contains(&prefix) && warned.len() < MAX_WARNED_SIGNATURE_PREFIXES {
                    warned.insert(prefix.clone());
                    tracing::warn!(
                        provider = provider.unwrap_or(""),
                        model = model.unwrap_or(""),
                        prefix = %prefix,
                        "dropped thinking with unrecognized signature"
                    );
                }
            }
        }
    }
    false
}

fn restore_signed_thinking(
    msg_content: &mut Vec<Value>,
    thinking_type: Option<&str>,
    model: Option<&str>,
    provider: Option<&str>,
    connection_id: Option<&str>,
) -> bool {
    if thinking_type != Some("enabled") && thinking_type != Some("adaptive") {
        return false;
    }
    let tool_use_ids: Vec<String> = msg_content
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE))
        .filter_map(|b| b.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let Some(segments) = restore_claude_thinking(&tool_use_ids, provider, model, connection_id)
    else {
        return false;
    };
    let mut restored = false;
    let mut cursor = 0usize;
    for seg in segments {
        let owner = msg_content[cursor..].iter().position(|b| {
            b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE)
                && b.get("id").and_then(Value::as_str) == Some(seg.tool_use_id.as_str())
        });
        let Some(rel_owner) = owner else {
            continue;
        };
        let abs_owner = cursor + rel_owner;
        let block_count = seg.blocks.len();
        if block_count > 0 {
            msg_content.splice(cursor..cursor, seg.blocks);
            restored = true;
        }
        cursor = abs_owner + block_count + 1;
    }
    restored
}

fn build_thinking_placeholder(provider: Option<&str>, unsigned: bool) -> Value {
    let mut block = Map::new();
    block.insert("type".into(), json!(claude_block::THINKING));
    block.insert("thinking".into(), json!("."));
    if provider != Some("deepseek") && !unsigned {
        block.insert(
            "signature".into(),
            Value::String(signature::DEFAULT_THINKING_CLAUDE_SIGNATURE.to_string()),
        );
    }
    Value::Object(block)
}

/// `addDefaultThinking(body, provider, policy)`.
///
/// Runs after translation and after `normalize_claude_passthrough`, so native and
/// restored thinking are already in place when placeholders are considered.
pub fn add_default_thinking(body: &mut Value, provider: Option<&str>) {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let policy = claude_replay_policy(provider, &model);
    if !handles_thinking_blocks(provider, &policy) {
        return;
    }
    let thinking_type = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str);
    if thinking_type != Some("enabled") && !(policy.text_only && thinking_type == Some("adaptive"))
    {
        return;
    }
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return;
    };
    if messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        != Some(role::USER)
    {
        return;
    }
    let placeholder = build_thinking_placeholder(provider, policy.text_only);
    for msg in messages.iter_mut() {
        if msg.get("role").and_then(Value::as_str) != Some(role::ASSISTANT) {
            continue;
        }
        let Some(Value::Array(content)) = msg.get_mut("content") else {
            continue;
        };
        let has_thinking = content.iter().any(|b| {
            matches!(
                b.get("type").and_then(Value::as_str),
                Some(claude_block::THINKING) | Some(claude_block::REDACTED_THINKING)
            )
        });
        let has_tool_use = content
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE));
        if !has_thinking && has_tool_use {
            content.insert(0, placeholder.clone());
        }
    }
}

fn has_foreign_server_tool_use_id(block: &Value) -> bool {
    if block.get("type").and_then(Value::as_str) != Some(claude_block::SERVER_TOOL_USE) {
        return false;
    }
    let id = match block.get("id") {
        Some(Value::Null) | None => String::new(),
        Some(v) => js_string(v),
    };
    !CLAUDE_SERVER_TOOL_USE_ID
        .as_ref()
        .is_some_and(|re| re.is_match(&id))
}

/// `shouldUseMidConversationSystem(body, model)`.
pub fn should_use_mid_conversation_system(body: &Value, model: &str) -> bool {
    let has_system = match body.get("system") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        _ => false,
    };
    let has_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let Some(Value::Array(messages)) = body.get("messages") else {
        return false;
    };
    let first_system = messages
        .iter()
        .position(|m| m.get("role").and_then(Value::as_str) == Some(role::SYSTEM));
    let has_user_before = first_system.is_some_and(|idx| {
        idx > 0
            && messages[..idx]
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some(role::USER))
    });
    has_system
        && has_tools
        && has_user_before
        && MID_CONVERSATION_SYSTEM_MODEL
            .as_ref()
            .is_some_and(|re| re.is_match(model))
}

/// `normalizeClaudePassthrough(body, model, provider)` (Claude Code native passthrough).
pub fn normalize_claude_passthrough(body: &mut Value, model: &str, provider: &str) {
    if !body.is_object() {
        return;
    }
    let provider_opt = if provider.is_empty() {
        None
    } else {
        Some(provider)
    };
    let keep_system_role = provider == "claude" && should_use_mid_conversation_system(body, model);

    // 1. Downgrade adaptive thinking for models that don't support it
    if body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        == Some("adaptive")
        && is_adaptive_thinking_unsupported(model)
    {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "thinking".into(),
                json!({ "type": "enabled", "budget_tokens": 10000 }),
            );
        }
    }

    // 2. Strip effort param for models that don't support it (keep other output_config fields)
    if is_adaptive_thinking_unsupported(model) {
        if let Some(obj) = body.as_object_mut() {
            let remove_oc = if let Some(Value::Object(oc)) = obj.get_mut("output_config") {
                if oc.get("effort").is_some_and(|v| !v.is_null()) {
                    oc.shift_remove("effort");
                }
                oc.is_empty()
            } else {
                false
            };
            if remove_oc {
                obj.shift_remove("output_config");
            }
        }
    }

    let original_last_role = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|ms| ms.last())
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(str::to_string);

    // 3. Wrap bare content-block objects as one-element arrays before folding
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for msg in messages.iter_mut() {
            normalize_message_content(msg);
        }
    }

    // 4. Fold mid-conversation system messages into neighbouring turn
    if !keep_system_role {
        if let Some(Value::Array(raw_messages)) = body.get_mut("messages") {
            let mut messages: Vec<Value> = Vec::with_capacity(raw_messages.len());
            for msg in std::mem::take(raw_messages) {
                if msg.get("role").and_then(Value::as_str) != Some(role::SYSTEM) {
                    messages.push(msg);
                    continue;
                }
                let text = match msg.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(arr)) => arr
                        .iter()
                        .map(|b| match b {
                            Value::String(s) => s.as_str(),
                            other => other.get("text").and_then(Value::as_str).unwrap_or(""),
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                if text.trim().is_empty() {
                    continue;
                }
                let block = json!({ "type": claude_block::TEXT, "text": text });
                let prev_is_user = messages
                    .last()
                    .is_some_and(|p| p.get("role").and_then(Value::as_str) == Some(role::USER));
                if prev_is_user {
                    if let Some(prev) = messages.last_mut() {
                        let mut content = match prev.get("content") {
                            Some(Value::String(s)) => {
                                vec![json!({ "type": claude_block::TEXT, "text": s })]
                            }
                            Some(Value::Array(a)) => a.clone(),
                            _ => Vec::new(),
                        };
                        content.push(block);
                        if let Some(pobj) = prev.as_object_mut() {
                            pobj.insert("content".into(), Value::Array(content));
                        }
                    }
                } else {
                    messages.push(json!({ "role": role::USER, "content": [block] }));
                }
            }
            *raw_messages = messages;
        }
    }

    // 5. Drop thinking blocks whose signature is not Claude's (combo mixes models,
    // so foreign signatures leak into history and Anthropic rejects them).
    let policy = claude_replay_policy(provider_opt, model);
    let mut dropped_server_tool_use_ids: HashSet<String> = HashSet::new();
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for msg in messages.iter_mut() {
            if msg.get("role").and_then(Value::as_str) != Some(role::ASSISTANT) {
                continue;
            }
            let Some(Value::Array(content)) = msg.get_mut("content") else {
                continue;
            };
            let mut kept = Vec::with_capacity(content.len());
            for block in std::mem::take(content) {
                let btype = block.get("type").and_then(Value::as_str);
                if btype == Some(claude_block::THINKING)
                    || btype == Some(claude_block::REDACTED_THINKING)
                {
                    if is_keepable_claude_block(&block, provider_opt, Some(model)) {
                        kept.push(block);
                    }
                    continue;
                }
                if has_foreign_server_tool_use_id(&block) {
                    if let Some(id_val) = block.get("id").filter(|v| !v.is_null()) {
                        dropped_server_tool_use_ids.insert(js_string(id_val));
                    }
                    continue;
                }
                kept.push(block);
            }
            *content = kept;
        }
    }

    if !dropped_server_tool_use_ids.is_empty() {
        if let Some(Value::Array(messages)) = body.get_mut("messages") {
            for msg in messages.iter_mut() {
                if let Some(Value::Array(content)) = msg.get_mut("content") {
                    content.retain(|block| {
                        let btype = block.get("type").and_then(Value::as_str);
                        let is_result = btype == Some(claude_block::TOOL_RESULT)
                            || btype == Some(claude_block::WEB_SEARCH_TOOL_RESULT);
                        if !is_result {
                            return true;
                        }
                        let tid = match block.get("tool_use_id") {
                            Some(Value::Null) | None => String::new(),
                            Some(v) => js_string(v),
                        };
                        !dropped_server_tool_use_ids.contains(&tid)
                    });
                }
            }
        }
    }

    // 6. Drop empty text/thinking blocks and emptied messages
    let keep_signed_empty_thinking = policy.protocol.as_deref() == Some("anthropic");
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        let mut retained = Vec::with_capacity(messages.len());
        for mut msg in std::mem::take(messages) {
            let keep = match msg.get_mut("content") {
                Some(Value::String(s)) => !s.trim().is_empty(),
                Some(Value::Array(blocks)) => {
                    blocks.retain(|block| {
                        let btype = block.get("type").and_then(Value::as_str);
                        if btype == Some(claude_block::TEXT) {
                            let t = match block.get("text") {
                                Some(Value::Null) | None => String::new(),
                                Some(v) => js_string(v),
                            };
                            if t.trim().is_empty() {
                                return false;
                            }
                        }
                        if btype == Some(claude_block::THINKING) {
                            let th = match block.get("thinking") {
                                Some(Value::Null) | None => String::new(),
                                Some(v) => js_string(v),
                            };
                            if th.trim().is_empty()
                                && !(keep_signed_empty_thinking
                                    && is_keepable_claude_block(block, provider_opt, Some(model)))
                            {
                                return false;
                            }
                        }
                        true
                    });
                    !blocks.is_empty()
                }
                _ => true,
            };
            if keep {
                retained.push(msg);
            }
        }
        *messages = ensure_trailing_user_turn(retained, original_last_role.as_deref());
    }
}

/// `ensureTrailingUserTurn(messages, clientLastRole)`.
pub fn ensure_trailing_user_turn(
    mut messages: Vec<Value>,
    client_last_role: Option<&str>,
) -> Vec<Value> {
    if client_last_role == Some(role::ASSISTANT) {
        return messages;
    }
    let ends_with_assistant = messages
        .last()
        .is_some_and(|m| m.get("role").and_then(Value::as_str) == Some(role::ASSISTANT));
    if !ends_with_assistant {
        return messages;
    }
    messages.push(json!({
        "role": role::USER,
        "content": [{ "type": claude_block::TEXT, "text": TRAILING_USER_PLACEHOLDER }]
    }));
    messages
}

fn mark_last_cacheable_block(msg: &mut Value) -> bool {
    let Some(Value::Array(content)) = msg.get_mut("content") else {
        return false;
    };
    for block in content.iter_mut().rev() {
        let Some(bobj) = block.as_object_mut() else {
            continue;
        };
        let btype = bobj.get("type").and_then(Value::as_str);
        if btype == Some(claude_block::THINKING) || btype == Some(claude_block::REDACTED_THINKING) {
            continue;
        }
        bobj.insert("cache_control".into(), cache_control_5m());
        return true;
    }
    false
}

fn mark_final_tool_results(body: &mut Value) -> bool {
    let count = count_cache_control_blocks(body);
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return false;
    };
    let Some(last) = messages.last_mut() else {
        return false;
    };
    if last.get("role").and_then(Value::as_str) != Some(role::USER) {
        return false;
    }
    let Some(Value::Array(content)) = last.get("content") else {
        return false;
    };
    let has_tool_result = content
        .iter()
        .any(|b| b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_RESULT));
    if !has_tool_result {
        return false;
    }
    if content.iter().any(|b| truthy(b.get("cache_control"))) {
        return false;
    }
    if count >= 4 {
        return false;
    }
    mark_last_cacheable_block(last)
}

/// `anchorClaudeCache(body)`: pin cache breakpoints on the final passthrough body.
pub fn anchor_claude_cache(body: &mut Value) {
    if !body.is_object() {
        return;
    }
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for msg in messages.iter_mut() {
            normalize_message_content(msg);
        }
    }
    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        for t in tools.iter_mut() {
            if t.get("defer_loading") == Some(&Value::Bool(true)) {
                if let Some(tobj) = t.as_object_mut() {
                    tobj.shift_remove("cache_control");
                }
            }
        }
    }

    if let Some(Value::Array(system)) = body.get_mut("system") {
        let last = system.len().checked_sub(1);
        for (i, block) in system.iter_mut().enumerate() {
            let Some(bobj) = block.as_object_mut() else {
                continue;
            };
            if Some(i) == last {
                bobj.insert("cache_control".into(), cache_control_1h());
            } else {
                bobj.shift_remove("cache_control");
            }
        }
    }

    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        let last = last_cacheable_tool_index(tools);
        for (i, tool) in tools.iter_mut().enumerate() {
            let Some(tobj) = tool.as_object_mut() else {
                continue;
            };
            if Some(i) == last {
                tobj.insert("cache_control".into(), cache_control_1h());
            } else {
                tobj.shift_remove("cache_control");
            }
        }
    }

    if count_cache_control_blocks(body) >= 4 {
        cap_cache_control_blocks(body);
        return;
    }

    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        let mut anchored = false;
        for msg in messages.iter_mut().rev() {
            let Some(Value::Array(content)) = msg.get_mut("content") else {
                continue;
            };
            for block in content.iter_mut() {
                if let Some(bobj) = block.as_object_mut() {
                    bobj.shift_remove("cache_control");
                }
            }
            if anchored || msg.get("role").and_then(Value::as_str) != Some(role::ASSISTANT) {
                continue;
            }
            anchored = mark_last_cacheable_block(msg);
        }

        if !anchored {
            for msg in messages.iter_mut().rev() {
                if mark_last_cacheable_block(msg) {
                    break;
                }
            }
        }
    }

    mark_final_tool_results(body);
}

/// `hoistToolResultImages(body)`.
pub fn hoist_tool_result_images(mut body: Value) -> Value {
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return body;
    };
    for msg in messages.iter_mut() {
        if msg.get("role").and_then(Value::as_str) != Some(role::USER) {
            continue;
        }
        let Some(Value::Array(content)) = msg.get_mut("content") else {
            continue;
        };
        let mut hoisted: Vec<Value> = Vec::new();
        for block in content.iter_mut() {
            if block.get("type").and_then(Value::as_str) != Some(claude_block::TOOL_RESULT) {
                continue;
            }
            let Some(Value::Array(inner)) = block.get("content") else {
                continue;
            };
            let has_images = inner
                .iter()
                .any(|c| c.get("type").and_then(Value::as_str) == Some(claude_block::IMAGE));
            if !has_images {
                continue;
            }
            let tool_use_id = match block.get("tool_use_id") {
                Some(Value::Null) | None => "undefined".to_string(),
                Some(v) => js_string(v),
            };
            let mut images = Vec::new();
            let mut rest = Vec::new();
            for c in inner {
                if c.get("type").and_then(Value::as_str) == Some(claude_block::IMAGE) {
                    images.push(c.clone());
                } else {
                    rest.push(c.clone());
                }
            }
            hoisted.push(json!({
                "type": claude_block::TEXT,
                "text": format!("[Image from tool result {tool_use_id}]")
            }));
            hoisted.extend(images);
            let new_content = if rest.is_empty() {
                vec![json!({ "type": claude_block::TEXT, "text": "(image attached below)" })]
            } else {
                rest
            };
            if let Some(bobj) = block.as_object_mut() {
                bobj.insert("content".into(), Value::Array(new_content));
            }
        }
        if !hoisted.is_empty() {
            content.extend(hoisted);
        }
    }
    body
}

/// `prepareClaudeRequest(body, provider, apiKey, connectionId, rawHeaders, clientSessionId)`.
pub fn prepare_claude_request(
    mut body: Value,
    provider: Option<&str>,
    api_key: Option<&str>,
    connection_id: Option<&str>,
    raw_headers: &RawHeaders,
    client_session_id: Option<&str>,
) -> Value {
    let provider_transport = provider.and_then(registry::transport);
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if provider_transport.is_some_and(|t| t.quirk("dropOutputConfig")) && model != "MiniMax-M4" {
        if let Some(obj) = body.as_object_mut() {
            obj.shift_remove("output_config");
        }
    }

    let is_anthropic_serving = provider == Some("claude")
        || provider.is_some_and(|p| p.starts_with("anthropic-compatible-"));
    if !is_anthropic_serving {
        if let Some(obj) = body.as_object_mut() {
            obj.shift_remove("context_management");
        }
    }

    let model_caps = get_capabilities_for_model(provider.unwrap_or(""), &model);
    if let Some(ref off_type) = model_caps.thinking_off_type {
        if body
            .get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            == Some("disabled")
        {
            if let Some(obj) = body.as_object_mut() {
                obj.insert("thinking".into(), json!({ "type": off_type }));
                if let Some(Value::Object(oc)) = obj.get_mut("output_config") {
                    if matches!(
                        oc.get("effort").and_then(Value::as_str),
                        Some("xhigh") | Some("max")
                    ) {
                        oc.insert("effort".into(), json!("high"));
                    }
                }
            }
        }
    }

    if model_caps.forced_tool_choice == Some(false) {
        let tc_type = body
            .get("tool_choice")
            .and_then(|tc| tc.get("type"))
            .and_then(Value::as_str);
        if tc_type == Some("any") || tc_type == Some("tool") {
            let disable_parallel = body
                .get("tool_choice")
                .and_then(|tc| tc.get("disable_parallel_tool_use"))
                .cloned();
            let mut new_tc = Map::new();
            new_tc.insert("type".into(), json!("auto"));
            if let Some(dp) = disable_parallel {
                new_tc.insert("disable_parallel_tool_use".into(), dp);
            }
            if let Some(obj) = body.as_object_mut() {
                obj.insert("tool_choice".into(), Value::Object(new_tc));
            }
        }
    }

    // Clamp max_tokens and reconcile against thinking.budget_tokens
    if let Some(raw_max) = body
        .get("max_tokens")
        .and_then(Value::as_f64)
        .filter(|v| *v != 0.0)
    {
        let ceiling = model_caps
            .max_output_tokens
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_MAX_TOKENS);
        let mut max_tokens = raw_max as i64;
        if max_tokens > ceiling {
            max_tokens = ceiling;
        }
        let mut new_budget: Option<i64> = None;
        if body
            .get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            == Some("enabled")
        {
            if let Some(budget_f) = body
                .get("thinking")
                .and_then(|t| t.get("budget_tokens"))
                .and_then(Value::as_f64)
                .filter(|b| *b != 0.0)
            {
                let budget = budget_f as i64;
                if budget >= max_tokens {
                    max_tokens = (budget + 1024).min(ceiling);
                    if budget >= max_tokens {
                        new_budget = Some((max_tokens - 1024).max(1024));
                    }
                }
            }
        }
        if let Some(obj) = body.as_object_mut() {
            obj.insert("max_tokens".into(), json!(max_tokens));
            if let Some(b) = new_budget {
                if let Some(Value::Object(thinking)) = obj.get_mut("thinking") {
                    thinking.insert("budget_tokens".into(), json!(b));
                }
            }
        }
    }

    // 1. System: remove all cache_control, add only to last block with ttl 1h
    if let Some(Value::Array(system)) = body.get_mut("system") {
        let len = system.len();
        for (i, block) in system.iter_mut().enumerate() {
            if let Some(bobj) = block.as_object_mut() {
                bobj.shift_remove("cache_control");
                if i + 1 == len {
                    bobj.insert("cache_control".into(), cache_control_1h());
                }
            }
        }
    }

    // 2. Messages
    let thinking_type = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .map(str::to_string);

    if let Some(Value::Array(raw_messages)) = body.get_mut("messages") {
        let len = raw_messages.len();
        let original_last_role = raw_messages
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut filtered: Vec<Value> = Vec::with_capacity(len);

        // Pass 1: normalize content, strip cache_control, filter empty messages
        for (i, mut msg) in std::mem::take(raw_messages).into_iter().enumerate() {
            normalize_message_content(&mut msg);
            if let Some(Value::Array(content)) = msg.get_mut("content") {
                for block in content.iter_mut() {
                    if let Some(bobj) = block.as_object_mut() {
                        bobj.shift_remove("cache_control");
                    }
                }
            }
            let is_final_assistant =
                i + 1 == len && msg.get("role").and_then(Value::as_str) == Some(role::ASSISTANT);
            if is_final_assistant || has_valid_content(&msg) {
                filtered.push(msg);
            }
        }

        // Pass 1.5: fix tool_use/tool_result ordering & ensure trailing user turn
        filtered = fix_tool_use_ordering(filtered);
        filtered = ensure_trailing_user_turn(filtered, original_last_role.as_deref());

        let last_message_is_user = filtered
            .last()
            .is_some_and(|m| m.get("role").and_then(Value::as_str) == Some(role::USER));
        let policy = claude_replay_policy(provider, &model);
        let is_claude_native = policy.protocol.as_deref() == Some("anthropic");
        let text_only = policy.text_only;
        let thinking_enabled = last_message_is_user
            && (thinking_type.as_deref() == Some("enabled")
                || (text_only && thinking_type.as_deref() == Some("adaptive")));

        // Pass 2 (reverse): add cache_control to last assistant + handle thinking blocks
        let process_thinking = handles_thinking_blocks(provider, &policy);
        let mut last_assistant_processed = false;

        for msg in filtered.iter_mut().rev() {
            if msg.get("role").and_then(Value::as_str) != Some(role::ASSISTANT) {
                continue;
            }
            let Some(Value::Array(content)) = msg.get_mut("content") else {
                continue;
            };

            if !last_assistant_processed && !content.is_empty() {
                for block in content.iter_mut().rev() {
                    let btype = block.get("type").and_then(Value::as_str);
                    if btype != Some(claude_block::THINKING)
                        && btype != Some(claude_block::REDACTED_THINKING)
                    {
                        if let Some(bobj) = block.as_object_mut() {
                            bobj.insert("cache_control".into(), cache_control_5m());
                        }
                        break;
                    }
                }
                last_assistant_processed = true;
            }

            if process_thinking {
                let mut has_tool_use = false;
                let mut has_kept_thinking = false;
                let mut kept: Vec<Value> = Vec::with_capacity(content.len());

                for block in std::mem::take(content) {
                    let btype = block.get("type").and_then(Value::as_str);
                    let is_thinking = btype == Some(claude_block::THINKING)
                        || btype == Some(claude_block::REDACTED_THINKING);
                    if is_thinking {
                        let thinking_text = match block.get("thinking") {
                            Some(Value::Null) | None => String::new(),
                            Some(v) => js_string(v),
                        };
                        let has_text = !thinking_text.trim().is_empty();
                        let valid = is_keepable_claude_block(&block, provider, Some(&model));
                        if is_claude_native && !valid {
                            continue;
                        }
                        if !has_text && !valid {
                            continue;
                        }
                        if text_only && !has_text {
                            continue;
                        }
                        has_kept_thinking = true;
                        kept.push(block);
                        continue;
                    }
                    if btype == Some(claude_block::TOOL_USE) {
                        has_tool_use = true;
                    }
                    kept.push(block);
                }

                if is_claude_native
                    && !has_kept_thinking
                    && has_tool_use
                    && restore_signed_thinking(
                        &mut kept,
                        thinking_type.as_deref(),
                        Some(&model),
                        provider,
                        connection_id,
                    )
                {
                    has_kept_thinking = true;
                }

                // `textOnly` providers get a bare placeholder; policy handles the rest.
                if text_only && thinking_enabled && !has_kept_thinking && has_tool_use {
                    kept.insert(0, build_thinking_placeholder(provider, true));
                }

                *content = kept;
            }
        }

        *raw_messages = filtered;
    }

    // 3. Tools: filter built-in tools for non-Anthropic providers, then handle cache_control
    let mut remove_empty_tools = false;
    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        if provider != Some("claude") {
            let supported_types: Option<Vec<&str>> = provider_transport
                .and_then(|t| t.quirks.get("claudeSupportedToolTypes"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect());
            let has_whitelist = supported_types.is_some();

            let mut next_tools = Vec::with_capacity(tools.len());
            for mut tool in std::mem::take(tools) {
                let t = tool.get("type").and_then(Value::as_str);
                let keep = match t {
                    None | Some("") | Some("function") => true,
                    Some(other) => supported_types
                        .as_ref()
                        .is_some_and(|list| list.contains(&other)),
                };
                if !keep {
                    continue;
                }
                if let Some(func) = tool.get("function").filter(|v| truthy(Some(v))).cloned() {
                    let mut mapped = Map::new();
                    if let Some(n) = func.get("name") {
                        mapped.insert("name".into(), n.clone());
                    }
                    if let Some(d) = func.get("description") {
                        mapped.insert("description".into(), d.clone());
                    }
                    if let Some(p) = func.get("parameters") {
                        mapped.insert("input_schema".into(), p.clone());
                    }
                    next_tools.push(Value::Object(mapped));
                } else if has_whitelist {
                    next_tools.push(tool);
                } else {
                    if let Some(tobj) = tool.as_object_mut() {
                        tobj.shift_remove("type");
                    }
                    next_tools.push(tool);
                }
            }
            *tools = next_tools;
        }

        let last_cacheable = last_cacheable_tool_index(tools);
        for (i, tool) in tools.iter_mut().enumerate() {
            if let Some(tobj) = tool.as_object_mut() {
                tobj.shift_remove("cache_control");
                if Some(i) == last_cacheable {
                    tobj.insert("cache_control".into(), cache_control_1h());
                }
            }
        }

        if tools.is_empty() {
            remove_empty_tools = true;
        }
    }
    if remove_empty_tools {
        if let Some(obj) = body.as_object_mut() {
            obj.shift_remove("tools");
            obj.shift_remove("tool_choice");
        }
    }

    // Hoist tool_result images for non-Anthropic endpoints
    if provider != Some("claude")
        && !provider.is_some_and(|p| p.starts_with("anthropic-compatible"))
    {
        body = hoist_tool_result_images(body);
    }

    // Cache final tool results in a tool loop
    mark_final_tool_results(&mut body);

    // Apply cloaking for OAuth tokens (billing header + fake user ID)
    let is_cloakable_provider = provider == Some("claude")
        || provider.is_some_and(|p| p.starts_with("anthropic-compatible"));
    if is_cloakable_provider {
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            let sid = client_session_id
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    cloaking::resolve_session_id(raw_headers, &body, connection_id, "claude")
                });
            body = cloaking::apply_cloaking(body, key, Some(&sid));
        }
    }

    body
}

/// `cloakClaudeTools(body)` → `(body, toolNameMap)`.
pub fn cloak_claude_tools(body: Value) -> (Value, Option<IndexMap<String, String>>) {
    cloaking::cloak_claude_tools(body)
}

/// `decloakStreamChunk(chunk, toolNameMap)`.
pub fn decloak_stream_chunk(
    chunk: Value,
    tool_name_map: Option<&IndexMap<String, String>>,
) -> Value {
    cloaking::decloak_stream_chunk(chunk, tool_name_map)
}

/// `decloakToolNames(body, toolNameMap)` for non-streaming Claude bodies.
pub fn decloak_tool_names(body: Value, tool_name_map: Option<&IndexMap<String, String>>) -> Value {
    cloaking::decloak_tool_names(body, tool_name_map)
}

/// `applyCloaking(body, apiKey, sessionId)`.
pub fn apply_cloaking(body: Value, api_key: &str, session_id: Option<&str>) -> Value {
    cloaking::apply_cloaking(body, api_key, session_id)
}

/// `finalizeClaudeRequest(body, provider, format, credentials)` (executor-side fingerprinting).
pub fn finalize_claude_request(
    body: Value,
    provider: &str,
    format: Format,
    credentials: &Credentials,
) -> Value {
    cloaking::finalize_claude_request(body, provider, format, credentials)
}

/// `applyClaudeRequestHeaders(headers, provider, model, body, credentials)`.
pub fn apply_claude_request_headers(
    headers: &mut IndexMap<String, String>,
    provider: &str,
    model: &str,
    body: &Value,
    credentials: &Credentials,
) {
    cloaking::apply_claude_request_headers(headers, provider, model, body, credentials);
}

/// `isOfficialAnthropicBase(url)`.
pub fn is_official_anthropic_base(url: &str) -> bool {
    cloaking::is_official_anthropic_base(url)
}

/// `extractClaudeSessionIdFromUserId(userId)`.
pub fn extract_claude_session_id_from_user_id(user_id: Option<&Value>) -> Option<String> {
    cloaking::extract_claude_session_id_from_user_id(user_id)
}

/// Result of `classifyClaudeError(status, error, headers)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeErrorClass {
    pub request_scoped: bool,
    pub resets_at_ms: Option<i64>,
    pub cooldown_ms: Option<i64>,
}

/// `classifyClaudeError(status, errorText, headers)`; `None` when not classified.
pub fn classify_claude_error(
    status: u16,
    error: &str,
    headers: Option<&HeaderMap>,
) -> Option<ClaudeErrorClass> {
    cloaking::classify_claude_error(status, error, headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_thinking_haiku_version_check() {
        assert!(is_adaptive_thinking_unsupported(
            "claude-haiku-4-5-20251001"
        ));
        assert!(is_adaptive_thinking_unsupported("claude-3-5-haiku"));
        assert!(is_adaptive_thinking_unsupported("claude-haiku"));
        assert!(!is_adaptive_thinking_unsupported("claude-haiku-5-5"));
        assert!(!is_adaptive_thinking_unsupported("claude-sonnet-4-5"));
    }

    #[test]
    fn trailing_user_turn_guard() {
        let msgs = vec![json!({"role": "assistant", "content": [{"type": "text", "text": "hi"}]})];
        let fixed = ensure_trailing_user_turn(msgs.clone(), Some("user"));
        assert_eq!(fixed.len(), 2);
        assert_eq!(fixed[1]["role"], json!("user"));
        assert_eq!(fixed[1]["content"][0]["text"], json!("Continue."));

        // Real prefill (client ended on assistant) is preserved
        let prefill = ensure_trailing_user_turn(msgs, Some("assistant"));
        assert_eq!(prefill.len(), 1);
    }

    #[test]
    fn fix_tool_use_ordering_strips_trailing_text_and_merges() {
        let msgs = vec![
            json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "before"},
                    {"type": "tool_use", "id": "t1", "name": "f", "input": {}},
                    {"type": "text", "text": "after-should-drop"}
                ]
            }),
            json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}),
        ];
        let out = fix_tool_use_ordering(msgs);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["content"].as_array().unwrap().len(), 2);
        // tool_result moved before text when merging user turns
        assert_eq!(out[1]["content"][0]["type"], json!("tool_result"));
        assert_eq!(out[1]["content"][1]["type"], json!("text"));
    }

    #[test]
    fn anchor_claude_cache_caps_at_four_and_respects_defer_loading() {
        let mut body = json!({
            "system": [{"type": "text", "text": "sys"}],
            "tools": [
                {"name": "a", "input_schema": {}},
                {"name": "b", "defer_loading": true, "cache_control": {"type": "ephemeral"}, "input_schema": {}}
            ],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "u1"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "a1"}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "1", "content": "ok"}]}
            ]
        });
        anchor_claude_cache(&mut body);
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral", "ttl": "1h"})
        );
        assert!(body["tools"][1].get("cache_control").is_none());
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(count_cache_control_blocks(&body), 4);
    }

    #[test]
    fn normalize_passthrough_folds_system_and_drops_foreign_server_tool() {
        let mut body = json!({
            "thinking": { "type": "adaptive" },
            "output_config": { "effort": "high" },
            "messages": [
                { "role": "user", "content": "hello" },
                { "role": "system", "content": "reminder" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "server_tool_use", "id": "call_123", "name": "analyze_image", "input": {} },
                        { "type": "text", "text": "done" }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "web_search_tool_result", "tool_use_id": "call_123", "content": [] },
                        { "type": "text", "text": "next" }
                    ]
                }
            ]
        });
        normalize_claude_passthrough(&mut body, "claude-haiku-4-5-20251001", "claude");
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 10000})
        );
        assert!(body.get("output_config").is_none());
        // System folded into first user turn
        assert_eq!(body["messages"][0]["content"][1]["text"], json!("reminder"));
        // Foreign server_tool_use and its result stripped
        assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][2]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn thinking_store_restore_in_prepare_claude_request() {
        thinking_store::clear_claude_thinking_store();
        let sig = signature::DEFAULT_THINKING_CLAUDE_SIGNATURE;
        assert!(store_claude_thinking(
            &[
                json!({"type": "thinking", "thinking": "plan", "signature": sig}),
                json!({"type": "tool_use", "id": "toolu_restore_1", "name": "f", "input": {}})
            ],
            Some("claude"),
            Some("claude-sonnet-4-20250514"),
            Some("conn-1"),
        ));
        let body = json!({
            "model": "claude-sonnet-4",
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "max_tokens": 4096,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "go"}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_restore_1", "name": "f", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_restore_1", "content": "ok"}]}
            ]
        });
        let out = prepare_claude_request(
            body,
            Some("claude"),
            None,
            Some("conn-1"),
            &RawHeaders::new(),
            None,
        );
        assert_eq!(out["messages"][1]["content"][0]["type"], json!("thinking"));
        assert_eq!(out["messages"][1]["content"][0]["thinking"], json!("plan"));
        assert_eq!(out["messages"][1]["content"][0]["signature"], json!(sig));
    }
}

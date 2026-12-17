//! Token Savers & Prompt Modifiers
//! (reference: `open-sse/rtk/{index,caveman,ponytail,customPrompt}.js`).
//!
//! Respects per-request `X-9Router-Token-Saver: off` opt-out header.

use crate::db::Settings;
use crate::translator::concerns::web_tools::apply_rea_allow;
use axum::http::HeaderMap;
use serde_json::{json, Value};

const RTK_MAX_TOOL_RESULT_CHARS: usize = 12_000;
const RTK_HEAD_CHARS: usize = 6_000;
const RTK_TAIL_CHARS: usize = 4_000;

/// True when the caller explicitly opted out of token savers via `X-9Router-Token-Saver: off`.
pub fn is_token_saver_opted_out(headers: &HeaderMap) -> bool {
    headers
        .get("x-9router-token-saver")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false"
            )
        })
}

/// Compress oversized `tool` / `tool_result` outputs (head + tail preservation) (`rtk/index.js`).
pub fn apply_rtk_compression(body: &mut Value) {
    let compress_str = |s: &str| -> Option<String> {
        if s.len() <= RTK_MAX_TOOL_RESULT_CHARS {
            return None;
        }
        let head: String = s.chars().take(RTK_HEAD_CHARS).collect();
        let tail_start = s
            .char_indices()
            .rev()
            .nth(RTK_TAIL_CHARS)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let tail = &s[tail_start..];
        let omitted = s.len().saturating_sub(head.len() + tail.len());
        Some(format!(
            "{head}\n\n... [9Router RTK compressed {omitted} chars of tool output] ...\n\n{tail}"
        ))
    };

    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "tool" {
                if let Some(s) = msg.get("content").and_then(Value::as_str) {
                    if let Some(c) = compress_str(s) {
                        if let Some(o) = msg.as_object_mut() {
                            o.insert("content".into(), json!(c));
                        }
                    }
                }
            } else if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        if let Some(s) = b.get("content").and_then(Value::as_str) {
                            if let Some(c) = compress_str(s) {
                                if let Some(o) = b.as_object_mut() {
                                    o.insert("content".into(), json!(c));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn prepend_system_instruction(body: &mut Value, instruction: &str) {
    if instruction.trim().is_empty() {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        if let Some(first) = msgs.first_mut() {
            if first.get("role").and_then(Value::as_str) == Some("system") {
                if let Some(existing) = first
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if !existing.contains(instruction) {
                        if let Some(m) = first.as_object_mut() {
                            m.insert(
                                "content".into(),
                                json!(format!("{existing}\n\n{instruction}")),
                            );
                        }
                    }
                    return;
                }
            }
        }
        msgs.insert(0, json!({ "role": "system", "content": instruction }));
    } else if let Some(Value::String(sys)) = obj.get_mut("system") {
        if !sys.contains(instruction) {
            sys.push_str("\n\n");
            sys.push_str(instruction);
        }
    }
}

/// Caveman concise-output prompt modifier (`open-sse/rtk/caveman.js`).
pub fn apply_caveman_prompt(body: &mut Value, level: &str) {
    let instruction = match level.to_ascii_lowercase().as_str() {
        "lite" => "Respond concisely. Skip filler words while preserving every technical detail.",
        "ultra" => "Ultra-terse technical fragments only. Drop articles and filler. Keep exact code, paths, and facts.",
        _ => "Respond tersely like caveman technical notes: answer first, zero fluff, keep every technical fact and identifier intact.",
    };
    prepend_system_instruction(body, instruction);
}

/// Ponytail compact structured response modifier (`open-sse/rtk/ponytail.js`).
pub fn apply_ponytail_prompt(body: &mut Value, level: &str) {
    let instruction = match level.to_ascii_lowercase().as_str() {
        "strict" => {
            "Use compact bullet lists with minimal prose. Never repeat the user's question."
        }
        _ => "Keep responses tightly structured and concise. Avoid preambles and redundant recaps.",
    };
    prepend_system_instruction(body, instruction);
}

/// Inject `settings.customPromptPairs` few-shot user/assistant turns (`open-sse/rtk/customPrompt.js`).
pub fn apply_custom_prompt_pairs(body: &mut Value, settings: &Settings) {
    let Some(pairs) = settings
        .get("customPromptPairs")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return;
    };
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let insert_at = msgs
        .iter()
        .take_while(|m| m.get("role").and_then(Value::as_str) == Some("system"))
        .count();
    let mut injected = Vec::new();
    for pair in pairs {
        let user = pair
            .get("user")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let assistant = pair
            .get("assistant")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !user.is_empty() {
            injected.push(json!({ "role": "user", "content": user }));
        }
        if !assistant.is_empty() {
            injected.push(json!({ "role": "assistant", "content": assistant }));
        }
    }
    if !injected.is_empty() {
        for (offset, msg) in injected.into_iter().enumerate() {
            msgs.insert(insert_at + offset, msg);
        }
    }
}

/// Apply all enabled token savers & prompt modifiers according to `settings` and `headers`.
pub fn apply_request_modifiers(body: &mut Value, settings: &Settings, headers: &HeaderMap) {
    if settings.bool_key("reaAllowEnabled") {
        apply_rea_allow(body);
    }
    apply_custom_prompt_pairs(body, settings);

    if is_token_saver_opted_out(headers) {
        return;
    }
    if settings.bool_key("rtkEnabled") {
        apply_rtk_compression(body);
    }
    if settings.bool_key("cavemanEnabled") {
        let level = settings.str_key("cavemanLevel").unwrap_or("full");
        apply_caveman_prompt(body, level);
    }
    if settings.bool_key("ponytailEnabled") {
        let level = settings.str_key("ponytailLevel").unwrap_or("normal");
        apply_ponytail_prompt(body, level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtk_compresses_oversized_tool_output_and_respects_opt_out() {
        let big = "x".repeat(20_000);
        let mut body = json!({
            "messages": [
                { "role": "user", "content": "check" },
                { "role": "tool", "tool_call_id": "1", "content": big }
            ]
        });
        apply_rtk_compression(&mut body);
        let compressed = body["messages"][1]["content"].as_str().unwrap();
        assert!(compressed.len() < 11_000);
        assert!(compressed.contains("9Router RTK compressed"));

        let mut h = HeaderMap::new();
        h.insert("x-9router-token-saver", "off".parse().unwrap());
        assert!(is_token_saver_opted_out(&h));
    }
}

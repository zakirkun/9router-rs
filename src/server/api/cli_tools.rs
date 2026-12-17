//! Host CLI tool configuration readers/writers, profiles, Cowork MCP registry/tools,
//! and Antigravity MITM manager/aliases
//! (reference: `src/app/api/cli-tools/**/route.js`).

pub mod claude;
pub mod codex;
pub mod common;
pub mod cowork;
pub mod grok_build;
pub mod hermes;
pub mod mitm;
pub mod opencode;
pub mod toml_codec;
pub mod tools_misc;

use crate::error::json_response;
use axum::body::Bytes;
use axum::response::Response;
use serde_json::{json, Map, Value};

/// All 19 CLI tools tracked by `GET /api/cli-tools/all-statuses` and `9router show`.
pub const ALL_CLI_TOOLS: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "droid",
    "openclaw",
    "hermes",
    "cowork",
    "cline",
    "kilo",
    "deepseek-tui",
    "jcode",
    "grok-build",
    "devin",
    "pi",
    "omp",
    "crush",
    "forge",
    "smelt",
    "codewhale",
];

/// Inspect a single CLI tool's local configuration (used by `9router show`).
pub async fn inspect_cli_tool(tool: &str) -> Value {
    let raw = match tool {
        "claude" => claude::get_status_value().await,
        "codex" => codex::get_status_value().await,
        "opencode" => opencode::opencode_status_value().await,
        "droid" => opencode::droid_status_value().await,
        "openclaw" => opencode::openclaw_status_value().await,
        "hermes" => hermes::get_status_value(None).await.map(|(_, v)| v),
        "cowork" => cowork::get_status_value().await,
        "cline" => tools_misc::cline_status_value().await,
        "kilo" => tools_misc::kilo_status_value().await,
        "deepseek-tui" => tools_misc::deepseek_tui_status_value().await,
        "jcode" => tools_misc::jcode_status_value().await,
        "grok-build" => grok_build::get_status_value().await,
        "devin" => tools_misc::devin_status_value().await,
        "pi" => tools_misc::pi_status_value().await,
        "omp" => tools_misc::omp_status_value().await,
        "crush" => tools_misc::crush_status_value().await,
        "forge" => tools_misc::forge_status_value().await,
        "smelt" => tools_misc::smelt_status_value().await,
        "codewhale" => tools_misc::codewhale_status_value().await,
        other => Err(format!("Unsupported CLI tool: {other}")),
    };
    match raw {
        Ok(mut val) => {
            if let Some(obj) = val.as_object_mut() {
                obj.entry("tool".to_string()).or_insert_with(|| json!(tool));
                let has_9r = obj
                    .get("has9Router")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                obj.entry("configured".to_string())
                    .or_insert_with(|| json!(has_9r));
            }
            val
        }
        Err(err) => json!({
            "tool": tool,
            "installed": false,
            "configured": false,
            "error": err,
        }),
    }
}

/// Apply 9Router endpoint/API-key/model configuration to a local CLI tool
/// (used by `9router connect`).
pub async fn apply_cli_tool_config(
    tool: &str,
    base_url: &str,
    api_key: Option<&str>,
    model: Option<&str>,
) -> Result<Value, String> {
    let key = api_key.unwrap_or_default();
    let effective_model = model.unwrap_or("default");
    match tool {
        "claude" => {
            let mut env = Map::new();
            env.insert("ANTHROPIC_BASE_URL".into(), json!(base_url));
            if !key.is_empty() {
                env.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(key));
            }
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                env.insert("ANTHROPIC_DEFAULT_SONNET_MODEL".into(), json!(m));
            }
            let body = serde_json::to_vec(&json!({ "env": env })).map_err(|e| e.to_string())?;
            let resp = claude::post(Bytes::from(body)).await;
            extract_cli_apply_response(tool, resp).await
        }
        "codex" => {
            let body = serde_json::to_vec(&json!({
                "baseUrl": base_url,
                "apiKey": if key.is_empty() { "sk_9router" } else { key },
                "model": effective_model,
            }))
            .map_err(|e| e.to_string())?;
            let resp = codex::settings_post(Bytes::from(body)).await;
            extract_cli_apply_response(tool, resp).await
        }
        "opencode" => {
            let models = vec![Value::String(effective_model.to_string())];
            opencode::opencode_apply_with_key(base_url, key, &models, Some(effective_model), None)
                .await
        }
        "cline" => {
            let body = serde_json::to_vec(&json!({
                "baseUrl": base_url,
                "apiKey": key,
                "model": effective_model,
            }))
            .map_err(|e| e.to_string())?;
            let resp = tools_misc::cline_post(Bytes::from(body)).await;
            extract_cli_apply_response(tool, resp).await
        }
        "kilo" => {
            let body = serde_json::to_vec(&json!({
                "baseUrl": base_url,
                "apiKey": key,
                "model": effective_model,
            }))
            .map_err(|e| e.to_string())?;
            let resp = tools_misc::kilo_post(Bytes::from(body)).await;
            extract_cli_apply_response(tool, resp).await
        }
        "jcode" => {
            let body = serde_json::to_vec(&json!({
                "baseUrl": base_url,
                "apiKey": key,
                "model": effective_model,
            }))
            .map_err(|e| e.to_string())?;
            let resp = tools_misc::jcode_post(Bytes::from(body)).await;
            extract_cli_apply_response(tool, resp).await
        }
        other => Err(format!(
            "Offline CLI connect is not supported for '{other}'; configure it from the dashboard"
        )),
    }
}

async fn extract_cli_apply_response(tool: &str, resp: Response) -> Result<Value, String> {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "tool": tool }));
    if status.is_success() {
        Ok(val)
    } else {
        let msg = val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Failed to apply settings");
        Err(msg.to_string())
    }
}

// ── Explicit per-route handler re-exports (all 27 reference routes) ──────────

pub use claude::{
    delete as claude_settings_delete, get as claude_settings_get, post as claude_settings_post,
};
pub use codex::{
    profiles_delete as codex_profiles_delete, profiles_get as codex_profiles_get,
    profiles_post as codex_profiles_post, settings_delete as codex_settings_delete,
    settings_get as codex_settings_get, settings_post as codex_settings_post,
};
pub use cowork::{
    mcp_registry_get as cowork_mcp_registry, mcp_tools_post as cowork_mcp_tools,
    settings_delete as cowork_settings_delete, settings_get as cowork_settings_get,
    settings_post as cowork_settings_post,
};
pub use grok_build::{
    delete as grok_build_settings_delete, get as grok_build_settings_get,
    post as grok_build_settings_post,
};
pub use hermes::{
    profiles_get as hermes_profiles_get, settings_delete as hermes_settings_delete,
    settings_get as hermes_settings_get, settings_post as hermes_settings_post,
};
pub use mitm::{
    alias_get as antigravity_mitm_alias_get, alias_put as antigravity_mitm_alias_put,
    mitm_delete as antigravity_mitm_delete, mitm_get as antigravity_mitm_get,
    mitm_patch as antigravity_mitm_patch, mitm_post as antigravity_mitm_post,
};
pub use opencode::{
    droid_delete as droid_settings_delete, droid_get as droid_settings_get,
    droid_post as droid_settings_post, openclaw_delete as openclaw_settings_delete,
    openclaw_get as openclaw_settings_get, openclaw_post as openclaw_settings_post,
    opencode_delete as opencode_settings_delete, opencode_get as opencode_settings_get,
    opencode_patch as opencode_settings_patch, opencode_post as opencode_settings_post,
};
pub use tools_misc::{
    cline_delete as cline_settings_delete, cline_get as cline_settings_get,
    cline_post as cline_settings_post, codewhale_delete as codewhale_settings_delete,
    codewhale_get as codewhale_settings_get, codewhale_post as codewhale_settings_post,
    copilot_delete as copilot_settings_delete, copilot_get as copilot_settings_get,
    copilot_post as copilot_settings_post, crush_delete as crush_settings_delete,
    crush_get as crush_settings_get, crush_post as crush_settings_post,
    deepseek_tui_delete as deepseek_tui_settings_delete,
    deepseek_tui_get as deepseek_tui_settings_get, deepseek_tui_post as deepseek_tui_settings_post,
    devin_get as devin_settings_get, forge_delete as forge_settings_delete,
    forge_get as forge_settings_get, forge_post as forge_settings_post,
    jcode_delete as jcode_settings_delete, jcode_get as jcode_settings_get,
    jcode_post as jcode_settings_post, kilo_delete as kilo_settings_delete,
    kilo_get as kilo_settings_get, kilo_post as kilo_settings_post,
    omp_delete as omp_settings_delete, omp_get as omp_settings_get, omp_post as omp_settings_post,
    pi_delete as pi_settings_delete, pi_get as pi_settings_get, pi_post as pi_settings_post,
    smelt_delete as smelt_settings_delete, smelt_get as smelt_settings_get,
    smelt_post as smelt_settings_post,
};

/// `GET /api/cli-tools/all-statuses` — gather all 19 CLI tool statuses in one round-trip
/// (reference: `src/app/api/cli-tools/all-statuses/route.js`, exact key order).
pub async fn all_statuses() -> Response {
    let (
        claude_res,
        codex_res,
        opencode_res,
        droid_res,
        openclaw_res,
        hermes_res,
        cowork_res,
        cline_res,
        kilo_res,
        deepseek_tui_res,
        jcode_res,
        grok_build_res,
        devin_res,
        pi_res,
        omp_res,
        crush_res,
        forge_res,
        smelt_res,
        codewhale_res,
    ) = tokio::join!(
        claude::get_status_value(),
        codex::get_status_value(),
        opencode::opencode_status_value(),
        opencode::droid_status_value(),
        opencode::openclaw_status_value(),
        hermes::get_status_value(None),
        cowork::get_status_value(),
        tools_misc::cline_status_value(),
        tools_misc::kilo_status_value(),
        tools_misc::deepseek_tui_status_value(),
        tools_misc::jcode_status_value(),
        grok_build::get_status_value(),
        tools_misc::devin_status_value(),
        tools_misc::pi_status_value(),
        tools_misc::omp_status_value(),
        tools_misc::crush_status_value(),
        tools_misc::forge_status_value(),
        tools_misc::smelt_status_value(),
        tools_misc::codewhale_status_value(),
    );

    let mut out = Map::new();
    out.insert("claude".into(), claude_res.unwrap_or(Value::Null));
    out.insert("codex".into(), codex_res.unwrap_or(Value::Null));
    out.insert("opencode".into(), opencode_res.unwrap_or(Value::Null));
    out.insert("droid".into(), droid_res.unwrap_or(Value::Null));
    out.insert("openclaw".into(), openclaw_res.unwrap_or(Value::Null));
    out.insert(
        "hermes".into(),
        hermes_res.map(|(_, v)| v).unwrap_or(Value::Null),
    );
    out.insert("cowork".into(), cowork_res.unwrap_or(Value::Null));
    out.insert("cline".into(), cline_res.unwrap_or(Value::Null));
    out.insert("kilo".into(), kilo_res.unwrap_or(Value::Null));
    out.insert(
        "deepseek-tui".into(),
        deepseek_tui_res.unwrap_or(Value::Null),
    );
    out.insert("jcode".into(), jcode_res.unwrap_or(Value::Null));
    out.insert("grok-build".into(), grok_build_res.unwrap_or(Value::Null));
    out.insert("devin".into(), devin_res.unwrap_or(Value::Null));
    out.insert("pi".into(), pi_res.unwrap_or(Value::Null));
    out.insert("omp".into(), omp_res.unwrap_or(Value::Null));
    out.insert("crush".into(), crush_res.unwrap_or(Value::Null));
    out.insert("forge".into(), forge_res.unwrap_or(Value::Null));
    out.insert("smelt".into(), smelt_res.unwrap_or(Value::Null));
    out.insert("codewhale".into(), codewhale_res.unwrap_or(Value::Null));

    json_response(200, &Value::Object(out), &[])
}

//! Settings repository (reference: `src/lib/db/repos/settingsRepo.js`).
//!
//! Settings are a single JSON document (`settings.data`, id = 1) merged over
//! `DEFAULT_SETTINGS`. [`Settings`] wraps the merged document and exposes typed
//! accessors for the keys the gateway interprets.

use crate::db::{parse_json, Db, DbError};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

/// `DEFAULT_SETTINGS` (key order preserved).
static DEFAULT_SETTINGS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let headroom = std::env::var("HEADROOM_URL").unwrap_or_else(|_| "http://localhost:8787".into());
    let v = json!({
        "cloudEnabled": false,
        "tunnelEnabled": false,
        "tunnelUrl": "",
        "tunnelProvider": "cloudflare",
        "tailscaleEnabled": false,
        "tailscaleUrl": "",
        "stickyRoundRobinLimit": 3,
        "providerStrategies": {},
        "quotaVisibility": {},
        "comboStrategy": "fallback",
        "comboStickyRoundRobinLimit": 1,
        "comboStrategies": {},
        "capacityAdapter": {
            "vision": { "enabled": true, "roundRobin": false, "models": [] },
            "pdf": { "enabled": false, "roundRobin": false, "models": [] },
            "audioInput": { "enabled": true, "roundRobin": false, "models": [] },
            "videoInput": { "enabled": false, "roundRobin": false, "models": [] }
        },
        "requireLogin": true,
        "requireApiKey": true,
        "tunnelDashboardAccess": true,
        "authMode": "password",
        "ssoType": "oidc",
        "oidcIssuerUrl": "",
        "oidcClientId": "",
        "oidcClientSecret": "",
        "oidcScopes": "openid profile email",
        "oidcLoginLabel": "Sign in with OIDC",
        "samlEntryPoint": "",
        "samlIssuer": "urn:9router:sp",
        "samlCert": "",
        "samlLoginLabel": "Sign in with SAML SSO",
        "samlAttributeEmail": "email",
        "samlAttributeName": "name",
        "enableObservability": false,
        "observabilityMaxRecords": 1000,
        "observabilityBatchSize": 20,
        "observabilityFlushIntervalMs": 5000,
        "observabilityMaxJsonSize": 5,
        "outboundProxyEnabled": false,
        "outboundProxyUrl": "",
        "outboundNoProxy": "",
        "mitmRouterBaseUrl": "http://localhost:20128",
        "dnsToolEnabled": {},
        "rtkEnabled": true,
        "headroomEnabled": false,
        "headroomUrl": headroom,
        "headroomCompressUserMessages": false,
        "headroomTimeoutMs": 3000,
        "cavemanEnabled": false,
        "cavemanLevel": "full",
        "ponytailEnabled": false,
        "ponytailLevel": "full",
        "customPromptEnabled": false,
        "customPrompt": "",
        "customPromptConfig": null,
        "reaAllowEnabled": false,
        "pxpipeEnabled": false,
        "pxpipeAutoInstall": true,
        "pxpipeMinChars": 25000,
        "pxpipeTimeoutMs": 15000,
        "providerOverrides": {}
    });
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
});

/// Merged settings document (`mergeWithDefaults(raw)`).
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct Settings(pub Map<String, Value>);

impl Default for Settings {
    fn default() -> Self {
        merge_with_defaults(&Map::new())
    }
}

fn legacy_prompt_config(system: Option<&Value>) -> Value {
    match system {
        Some(Value::String(s)) if !s.is_empty() => {
            json!({ "active": "Default", "presets": [{ "name": "Default", "system": s, "pairs": [] }] })
        }
        _ => json!({ "active": "", "presets": [] }),
    }
}

/// `mergeWithDefaults(raw)`.
pub fn merge_with_defaults(raw: &Map<String, Value>) -> Settings {
    let mut merged = DEFAULT_SETTINGS.clone();
    for (k, v) in raw {
        merged.insert(k.clone(), v.clone());
    }
    // Note: the reference's `outboundProxyEnabled` inference only fires for keys that
    // are `undefined` after the spread, which JSON-backed settings never produce.
    if let Some(Value::Object(cap)) = merged.get_mut("capacityAdapter") {
        for entry in cap.values_mut() {
            if let Some(Value::Array(models)) = entry.get_mut("models") {
                for m in models.iter_mut() {
                    if m.as_str() == Some("oc/mimo-v2.5-free") {
                        *m = Value::String("oc/mimo-v2.6-flash-free".into());
                    }
                }
            }
        }
    }
    let presets_ok = merged
        .get("customPromptConfig")
        .and_then(|c| c.get("presets"))
        .is_some_and(Value::is_array);
    if !presets_ok {
        let cfg = legacy_prompt_config(merged.get("customPrompt"));
        merged.insert("customPromptConfig".into(), cfg);
    } else {
        let active = merged
            .get("customPromptConfig")
            .and_then(|c| c.get("active"))
            .cloned()
            .unwrap_or(Value::Null);
        let system = merged
            .get("customPromptConfig")
            .and_then(|c| c.get("presets"))
            .and_then(Value::as_array)
            .and_then(|p| p.iter().find(|x| x.get("name") == Some(&active)))
            .and_then(|p| p.get("system"))
            .cloned()
            .filter(|v| !v.is_null())
            .unwrap_or_else(|| Value::String(String::new()));
        merged.insert("customPrompt".into(), system);
    }
    Settings(merged)
}

impl Settings {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    pub fn bool_key(&self, key: &str) -> bool {
        crate::translator::concerns::truthy(self.0.get(key))
    }

    pub fn require_api_key(&self) -> bool {
        self.bool_key("requireApiKey")
    }

    /// `settings.requireLogin !== false`.
    pub fn require_login(&self) -> bool {
        self.0.get("requireLogin") != Some(&Value::Bool(false))
    }

    pub fn tunnel_dashboard_access(&self) -> bool {
        self.0.get("tunnelDashboardAccess") == Some(&Value::Bool(true))
    }

    /// Stored bcrypt hash (`settings.password`).
    pub fn password_hash(&self) -> Option<&str> {
        self.0
            .get("password")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn str_key(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(Value::as_str)
    }

    /// `providerStrategies[provider]` object.
    pub fn provider_strategy(&self, provider: &str) -> Option<&Map<String, Value>> {
        self.0
            .get("providerStrategies")
            .and_then(|p| p.get(provider))
            .and_then(Value::as_object)
    }

    /// Account selection strategy: provider override → global → `fill-first`.
    pub fn fallback_strategy(&self, provider: &str) -> String {
        self.provider_strategy(provider)
            .and_then(|p| p.get("fallbackStrategy"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| self.str_key("fallbackStrategy").filter(|s| !s.is_empty()))
            .unwrap_or("fill-first")
            .to_string()
    }

    /// Sticky round-robin limit: provider override → global → 3 (falsy values skipped).
    pub fn sticky_round_robin_limit(&self, provider: &str) -> i64 {
        let pick = |v: Option<&Value>| {
            v.and_then(Value::as_f64)
                .filter(|f| *f != 0.0)
                .map(|f| f as i64)
        };
        pick(
            self.provider_strategy(provider)
                .and_then(|p| p.get("stickyRoundRobinLimit")),
        )
        .or_else(|| pick(self.0.get("stickyRoundRobinLimit")))
        .unwrap_or(3)
    }

    /// Combo strategy for a combo name: `comboStrategies[name].fallbackStrategy` → global → `fallback`.
    pub fn combo_strategy(&self, combo: &str) -> String {
        self.combo_config(combo)
            .and_then(|c| c.get("fallbackStrategy"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| self.str_key("comboStrategy").filter(|s| !s.is_empty()))
            .unwrap_or("fallback")
            .to_string()
    }

    pub fn combo_config(&self, combo: &str) -> Option<&Map<String, Value>> {
        self.0
            .get("comboStrategies")
            .and_then(|c| c.get(combo))
            .and_then(Value::as_object)
    }

    /// `settings.comboStickyRoundRobinLimit` (raw; normalised by the combo layer).
    pub fn combo_sticky_limit(&self) -> Option<&Value> {
        self.0.get("comboStickyRoundRobinLimit")
    }

    /// `providerOverrides[provider]`.
    pub fn provider_overrides(&self, provider: &str) -> Option<&Map<String, Value>> {
        self.0
            .get("providerOverrides")
            .and_then(|p| p.get(provider))
            .and_then(Value::as_object)
    }

    /// `providerThinking[provider]`.
    pub fn provider_thinking(&self, provider: &str) -> Option<&Map<String, Value>> {
        self.0
            .get("providerThinking")
            .and_then(|p| p.get(provider))
            .and_then(Value::as_object)
    }

    pub fn cc_filter_naming(&self) -> bool {
        self.bool_key("ccFilterNaming")
    }
}

fn read_raw(conn: &rusqlite::Connection) -> Result<Map<String, Value>, DbError> {
    let row: Option<String> = conn
        .query_row("SELECT data FROM settings WHERE id = 1", [], |r| r.get(0))
        .optional()?;
    Ok(match parse_json(row, json!({})) {
        Value::Object(m) => m,
        _ => Map::new(),
    })
}

impl Db {
    /// `getSettings()`.
    pub async fn get_settings(&self) -> Result<Settings, DbError> {
        self.call(|c| Ok(merge_with_defaults(&read_raw(c)?))).await
    }

    /// `exportSettings()`: the raw stored document.
    pub async fn get_raw_settings(&self) -> Result<Map<String, Value>, DbError> {
        self.call(|c| read_raw(c)).await
    }

    /// `updateSettings(updates)`: atomic read-merge-write.
    pub async fn update_settings(&self, updates: Map<String, Value>) -> Result<Settings, DbError> {
        self.call(move |c| {
            let tx = c.transaction()?;
            let current = read_raw(&tx)?;
            let mut next = current.clone();
            for (k, v) in &updates {
                next.insert(k.clone(), v.clone());
            }
            if let Some(Value::String(prompt)) = updates.get("customPrompt") {
                if !crate::translator::concerns::truthy(updates.get("customPromptConfig")) {
                    let active_name = current.get("customPromptConfig").and_then(|c| c.get("active")).cloned();
                    let mut cfg = current.get("customPromptConfig").cloned().unwrap_or(Value::Null);
                    let mut updated = false;
                    if let Some(Value::Array(presets)) = cfg.get_mut("presets") {
                        if let Some(p) = presets.iter_mut().find(|p| p.get("name") == active_name.as_ref()) {
                            if let Some(obj) = p.as_object_mut() {
                                obj.insert("system".into(), Value::String(prompt.clone()));
                                updated = true;
                            }
                        }
                    }
                    if updated {
                        next.insert("customPromptConfig".into(), cfg);
                    } else {
                        next.insert("customPromptConfig".into(), legacy_prompt_config(Some(&Value::String(prompt.clone()))));
                    }
                }
            }
            if next.get("customPromptConfig").is_some_and(|v| crate::translator::concerns::truthy(Some(v))) {
                next.remove("customPrompt");
            }
            tx.execute(
                "INSERT INTO settings(id, data) VALUES(1, ?1) ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                [serde_json::to_string(&Value::Object(next.clone()))?],
            )?;
            tx.commit()?;
            Ok(merge_with_defaults(&next))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn defaults_and_update() {
        let db = Db::open_in_memory().unwrap();
        let s = db.get_settings().await.unwrap();
        assert!(s.require_api_key());
        assert!(s.require_login());
        assert_eq!(s.fallback_strategy("openai"), "fill-first");
        assert_eq!(s.sticky_round_robin_limit("openai"), 3);
        assert_eq!(s.combo_strategy("x"), "fallback");
        assert_eq!(
            s.get("customPromptConfig").unwrap(),
            &json!({"active":"","presets":[]})
        );

        let mut patch = Map::new();
        patch.insert("requireLogin".into(), json!(false));
        patch.insert(
            "providerStrategies".into(),
            json!({"openai": {"fallbackStrategy": "round-robin", "stickyRoundRobinLimit": 5}}),
        );
        let s = db.update_settings(patch).await.unwrap();
        assert!(!s.require_login());
        assert_eq!(s.fallback_strategy("openai"), "round-robin");
        assert_eq!(s.sticky_round_robin_limit("openai"), 5);
        let raw = db.get_raw_settings().await.unwrap();
        assert_eq!(raw.get("requireLogin"), Some(&json!(false)));
    }

    #[tokio::test]
    async fn legacy_custom_prompt() {
        let db = Db::open_in_memory().unwrap();
        let mut patch = Map::new();
        patch.insert("customPrompt".into(), json!("be nice"));
        let s = db.update_settings(patch).await.unwrap();
        assert_eq!(s.get("customPrompt"), Some(&json!("be nice")));
        let raw = db.get_raw_settings().await.unwrap();
        assert!(!raw.contains_key("customPrompt"));
    }
}

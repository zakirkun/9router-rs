//! Error classification, exponential backoff and per-model cooldown locks
//! (reference: `open-sse/config/errorConfig.js`, `open-sse/services/accountFallback.js`).

use crate::db::Connection;
use crate::util::parse_iso_ms;
use chrono::{Datelike, TimeZone, Utc};
use serde_json::{Map, Value};

pub const BACKOFF_BASE_MS: i64 = 2_000;
pub const BACKOFF_MAX_MS: i64 = 5 * 60 * 1000;
pub const BACKOFF_MAX_LEVEL: i64 = 15;
pub const TRANSIENT_COOLDOWN_MS: i64 = 30 * 1000;
pub const MAX_RATE_LIMIT_COOLDOWN_MS: i64 = 30 * 60 * 1000;

const COOLDOWN_LONG_MS: i64 = 2 * 60 * 1000;
const COOLDOWN_SHORT_MS: i64 = 5 * 1000;

pub const MODEL_LOCK_PREFIX: &str = "modelLock_";
pub const MODEL_LOCK_ALL: &str = "modelLock___all";

const GITHUB_MONTHLY_USAGE_LIMIT: &str = "you've reached your additional usage limit for your plan";

struct ErrorRule {
    provider: Option<&'static str>,
    text: Option<&'static str>,
    status: Option<u16>,
    cooldown_ms: i64,
    backoff: bool,
    model_scoped: bool,
}

const ERROR_RULES: &[ErrorRule] = &[
    // Text-based rules (priority order matching open-sse/config/errorConfig.js)
    ErrorRule {
        provider: Some("codex"),
        text: Some("model is not supported when using codex with a chatgpt account"),
        status: None,
        cooldown_ms: MAX_RATE_LIMIT_COOLDOWN_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: Some("codebuddy-intl"),
        text: Some("request illegal"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: Some("codebuddy-intl"),
        text: Some("conversation id missing"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: Some("nvidia"),
        text: Some("degraded"),
        status: None,
        cooldown_ms: 15 * 60 * 1000,
        backoff: false,
        model_scoped: true,
    },
    ErrorRule {
        provider: None,
        text: Some("no credentials"),
        status: None,
        cooldown_ms: COOLDOWN_LONG_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("request not allowed"),
        status: None,
        cooldown_ms: COOLDOWN_SHORT_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("improperly formed request"),
        status: None,
        cooldown_ms: COOLDOWN_LONG_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("rate limit"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("too many requests"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("rate_limit_exceeded"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("tokens per minute"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("requests per minute"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("exceeded your current quota"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("quota exceeded"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("insufficient credit"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("credit balance is too low"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("capacity"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: Some("overloaded"),
        status: None,
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
    // Status-based rules
    ErrorRule {
        provider: None,
        text: None,
        status: Some(401),
        cooldown_ms: COOLDOWN_LONG_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: None,
        status: Some(402),
        cooldown_ms: COOLDOWN_LONG_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: None,
        status: Some(403),
        cooldown_ms: COOLDOWN_LONG_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: None,
        status: Some(404),
        cooldown_ms: COOLDOWN_LONG_MS,
        backoff: false,
        model_scoped: false,
    },
    ErrorRule {
        provider: None,
        text: None,
        status: Some(429),
        cooldown_ms: 0,
        backoff: true,
        model_scoped: false,
    },
];

/// Classification result of [`check_fallback_error`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackDecision {
    pub should_fallback: bool,
    pub cooldown_ms: i64,
    pub new_backoff_level: Option<i64>,
    pub request_scoped: bool,
    pub model_scoped: bool,
}

/// `getQuotaCooldown(backoffLevel)`: level 1 → 2s, level 2 → 4s, ..., max 5m.
pub fn get_quota_cooldown(backoff_level: i64) -> i64 {
    let exp = (backoff_level - 1).clamp(0, 30) as u32;
    let cooldown = BACKOFF_BASE_MS.saturating_mul(1i64.checked_shl(exp).unwrap_or(i64::MAX));
    cooldown.min(BACKOFF_MAX_MS)
}

/// `checkFallbackError(status, errorText, backoffLevel, provider)`.
pub fn check_fallback_error(
    status: u16,
    error_text: &str,
    backoff_level: i64,
    provider: Option<&str>,
) -> FallbackDecision {
    let lower = error_text.to_ascii_lowercase();
    for rule in ERROR_RULES {
        if let Some(req_provider) = rule.provider {
            if provider != Some(req_provider) {
                continue;
            }
        }
        if let Some(needle) = rule.text {
            if !lower.is_empty() && lower.contains(needle) {
                if rule.backoff {
                    let new_level = (backoff_level + 1).min(BACKOFF_MAX_LEVEL);
                    return FallbackDecision {
                        should_fallback: true,
                        cooldown_ms: get_quota_cooldown(new_level),
                        new_backoff_level: Some(new_level),
                        request_scoped: false,
                        model_scoped: false,
                    };
                }
                return FallbackDecision {
                    should_fallback: true,
                    cooldown_ms: rule.cooldown_ms,
                    new_backoff_level: None,
                    request_scoped: false,
                    model_scoped: rule.model_scoped,
                };
            }
        }
        if let Some(rule_status) = rule.status {
            if rule_status == status {
                if rule.backoff {
                    let new_level = (backoff_level + 1).min(BACKOFF_MAX_LEVEL);
                    return FallbackDecision {
                        should_fallback: true,
                        cooldown_ms: get_quota_cooldown(new_level),
                        new_backoff_level: Some(new_level),
                        request_scoped: false,
                        model_scoped: false,
                    };
                }
                return FallbackDecision {
                    should_fallback: true,
                    cooldown_ms: rule.cooldown_ms,
                    new_backoff_level: None,
                    request_scoped: false,
                    model_scoped: false,
                };
            }
        }
    }

    // Request-scoped 4xx (not 401/402/403/429): credential is healthy; combo still advances.
    if (400..500).contains(&status) && !matches!(status, 401 | 402 | 403 | 429) {
        return FallbackDecision {
            should_fallback: false,
            cooldown_ms: 0,
            new_backoff_level: None,
            request_scoped: true,
            model_scoped: false,
        };
    }

    FallbackDecision {
        should_fallback: true,
        cooldown_ms: TRANSIENT_COOLDOWN_MS,
        new_backoff_level: None,
        request_scoped: false,
        model_scoped: false,
    }
}

/// `githubMonthlyResetMs(status, errorText, provider)`.
pub fn github_monthly_reset_ms(
    status: u16,
    error_text: &str,
    provider: Option<&str>,
) -> Option<i64> {
    if provider != Some("github") || status != 402 {
        return None;
    }
    if !error_text
        .to_ascii_lowercase()
        .contains(GITHUB_MONTHLY_USAGE_LIMIT)
    {
        return None;
    }
    let now = Utc::now();
    let (year, month) = if now.month() == 12 {
        (now.year() + 1, 1)
    } else {
        (now.year(), now.month() + 1)
    };
    Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0)
        .single()
        .map(|dt| dt.timestamp_millis())
}

/// `getModelLockKey(model)`.
pub fn model_lock_key(model: Option<&str>) -> String {
    match model.filter(|m| !m.is_empty()) {
        Some(m) => format!("{MODEL_LOCK_PREFIX}{m}"),
        None => MODEL_LOCK_ALL.to_string(),
    }
}

/// `isModelLockActive(connection, model)`.
/// Checks both the model-specific lock and the account-wide `modelLock___all` lock so an
/// expired per-model lock never masks an active account-wide lock.
pub fn is_model_lock_active(conn: &Connection, model: Option<&str>, now_ms: i64) -> bool {
    let key = model_lock_key(model);
    if conn
        .str_field(&key)
        .and_then(parse_iso_ms)
        .is_some_and(|t| t > now_ms)
    {
        return true;
    }
    if key != MODEL_LOCK_ALL {
        return conn
            .str_field(MODEL_LOCK_ALL)
            .and_then(parse_iso_ms)
            .is_some_and(|t| t > now_ms);
    }
    false
}

/// `getEarliestModelLockUntil(connection)` → epoch ms of earliest active `modelLock_*`.
pub fn earliest_model_lock_until_ms(conn: &Connection, now_ms: i64) -> Option<i64> {
    conn.lock_keys()
        .filter_map(|(_, val)| val.as_str().and_then(parse_iso_ms))
        .filter(|&t| t > now_ms)
        .min()
}

/// `buildModelLockUpdate(model, cooldownMs)` → map with one `modelLock_*` ISO string.
pub fn build_model_lock_update(
    model: Option<&str>,
    cooldown_ms: i64,
) -> (String, Map<String, Value>) {
    let key = model_lock_key(model);
    let until =
        chrono::DateTime::from_timestamp_millis(Utc::now().timestamp_millis() + cooldown_ms)
            .unwrap_or_else(Utc::now)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
    let mut map = Map::new();
    map.insert(key.clone(), Value::String(until));
    (key, map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_curve() {
        assert_eq!(get_quota_cooldown(1), 2_000);
        assert_eq!(get_quota_cooldown(2), 4_000);
        assert_eq!(get_quota_cooldown(3), 8_000);
        assert_eq!(get_quota_cooldown(15), BACKOFF_MAX_MS);
    }

    #[test]
    fn error_rules() {
        let d = check_fallback_error(429, "slow down", 0, None);
        assert!(d.should_fallback);
        assert_eq!(d.cooldown_ms, 2_000);
        assert_eq!(d.new_backoff_level, Some(1));

        // Groq 413 with rate_limit_exceeded matches text rule before request-scoped 4xx
        let d = check_fallback_error(413, "rate_limit_exceeded TPM", 1, Some("groq"));
        assert!(d.should_fallback);
        assert_eq!(d.new_backoff_level, Some(2));
        assert_eq!(d.cooldown_ms, 4_000);

        // Plain 400 validation error is request-scoped
        let d = check_fallback_error(400, "invalid parameter", 0, Some("openai"));
        assert!(!d.should_fallback);
        assert!(d.request_scoped);

        // 500 is transient 30s
        let d = check_fallback_error(500, "internal", 0, None);
        assert!(d.should_fallback);
        assert_eq!(d.cooldown_ms, TRANSIENT_COOLDOWN_MS);
    }
}

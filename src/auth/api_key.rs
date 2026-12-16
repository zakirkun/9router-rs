//! API key generation, CRC verification, header extraction, access & limit validation
//! (reference: `src/shared/utils/{apiKey,keyAccess,keyLimits}.js`, `src/sse/services/keyAccess.js`).

use crate::auth::machine_id::constant_time_eq;
use crate::db::api_keys::{is_expired, normalize_allow_list, ApiKey, KeyAccess, KeyLimit};
use axum::http::HeaderMap;
use chrono::{DateTime, Datelike, Local, TimeZone, Utc};
use hmac::{Hmac, Mac};
use rand::Rng;
use serde_json::{json, Value};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const API_KEY_NAME_MAX_LENGTH: usize = 100;
pub const API_KEY_NOTE_MAX_LENGTH: usize = 500;
pub const KEY_ACCESS_MAX_ENTRIES: usize = 200;
pub const KEY_ACCESS_MAX_ENTRY_LENGTH: usize = 256;
pub const KEY_LIMIT_MAX_USD: f64 = 1_000_000.0;
pub const KEY_LIMIT_MAX_TOKENS: f64 = 1_000_000_000_000.0;

const KEY_ID_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Parsed API key (`parseApiKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedApiKey {
    pub machine_id: Option<String>,
    pub key_id: String,
    pub is_new_format: bool,
}

fn generate_key_id() -> String {
    let mut rng = rand::rng();
    (0..6)
        .map(|_| {
            let idx = rng.random_range(0..KEY_ID_CHARS.len());
            KEY_ID_CHARS[idx] as char
        })
        .collect()
}

/// 8-hex-char HMAC-SHA256 CRC matching `generateCrc(machineId, keyId)`.
pub fn generate_crc(secret: &str, machine_id: &str, key_id: &str) -> String {
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(machine_id.as_bytes());
    mac.update(key_id.as_bytes());
    let hex_str = hex::encode(mac.finalize().into_bytes());
    hex_str.chars().take(8).collect()
}

/// `generateApiKeyWithMachine(machineId)` → `(key, keyId)`.
pub fn generate_api_key_with_machine(secret: &str, machine_id: &str) -> (String, String) {
    let key_id = generate_key_id();
    let crc = generate_crc(secret, machine_id, &key_id);
    (format!("sk-{machine_id}-{key_id}-{crc}"), key_id)
}

/// `parseApiKey(apiKey)` supporting both `sk-{machineId}-{keyId}-{crc8}` and legacy `sk-{random8}`.
pub fn parse_api_key(secret: &str, api_key: &str) -> Option<ParsedApiKey> {
    if !api_key.starts_with("sk-") {
        return None;
    }
    let parts: Vec<&str> = api_key.split('-').collect();
    if parts.len() == 4 {
        let (machine_id, key_id, crc) = (parts[1], parts[2], parts[3]);
        let expected = generate_crc(secret, machine_id, key_id);
        if !constant_time_eq(crc.as_bytes(), expected.as_bytes()) {
            return None;
        }
        return Some(ParsedApiKey {
            machine_id: Some(machine_id.to_string()),
            key_id: key_id.to_string(),
            is_new_format: true,
        });
    }
    if parts.len() == 2 {
        return Some(ParsedApiKey {
            machine_id: None,
            key_id: parts[1].to_string(),
            is_new_format: false,
        });
    }
    None
}

/// `extractApiKey(request)` (chat/embeddings): Bearer or `x-api-key`.
pub fn extract_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(tok) = auth.strip_prefix("Bearer ") {
            return Some(tok.to_string());
        }
    }
    if let Some(k) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if !k.is_empty() {
            return Some(k.to_string());
        }
    }
    None
}

/// `extractClientApiKey(request)` (guard + keyAccess): Bearer, `x-api-key`, `x-goog-api-key`, `?key=`.
pub fn extract_client_api_key(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(k) = extract_api_key(headers) {
        return Some(k);
    }
    if let Some(k) = headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()) {
        if !k.is_empty() {
            return Some(k.to_string());
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "key" && !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// `validateKeyAccessInput(input)`.
pub fn validate_key_access_input(input: &Value) -> Result<KeyAccess, String> {
    let Some(obj) = input.as_object() else {
        return Err("access must be an object".to_string());
    };
    let Some(restricted) = obj.get("restricted").and_then(Value::as_bool) else {
        return Err("access.restricted must be a boolean".to_string());
    };
    if !restricted {
        return Ok(KeyAccess {
            restricted: false,
            allow: Vec::new(),
        });
    }
    let Some(allow_arr) = obj.get("allow").and_then(Value::as_array) else {
        return Err("access.allow must be an array".to_string());
    };
    if allow_arr.len() > KEY_ACCESS_MAX_ENTRIES {
        return Err(format!(
            "access.allow can have at most {KEY_ACCESS_MAX_ENTRIES} entries"
        ));
    }
    for item in allow_arr {
        let Some(s) = item.as_str() else {
            return Err("access.allow entries must be strings".to_string());
        };
        if s.trim().len() > KEY_ACCESS_MAX_ENTRY_LENGTH {
            return Err(format!(
                "access.allow entries must be {KEY_ACCESS_MAX_ENTRY_LENGTH} characters or fewer"
            ));
        }
    }
    Ok(KeyAccess {
        restricted: true,
        allow: normalize_allow_list(&Value::Array(allow_arr.clone())),
    })
}

/// Validated limit/expiry patch (`validateKeyLimitInput`).
#[derive(Debug, Clone, Default)]
pub struct ValidatedKeyLimitPatch {
    pub limit: Option<Option<KeyLimit>>,
    pub expires_at: Option<Option<String>>,
}

/// `validateKeyLimitInput(body)`.
pub fn validate_key_limit_input(body: &Value) -> Result<ValidatedKeyLimitPatch, String> {
    let mut out = ValidatedKeyLimitPatch::default();
    if let Some(lim) = body.get("limit") {
        if lim.is_null() {
            out.limit = Some(None);
        } else {
            let Some(obj) = lim.as_object() else {
                return Err("limit must be an object or null".to_string());
            };
            let t = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(t, "usd" | "tokens") {
                return Err("limit.type must be one of: usd, tokens".to_string());
            }
            let r = obj.get("reset").and_then(Value::as_str).unwrap_or("");
            if !matches!(r, "never" | "daily" | "weekly" | "monthly") {
                return Err("limit.reset must be one of: never, daily, weekly, monthly".to_string());
            }
            let max = if t == "tokens" {
                KEY_LIMIT_MAX_TOKENS
            } else {
                KEY_LIMIT_MAX_USD
            };
            let n = obj.get("value").and_then(Value::as_f64).unwrap_or(f64::NAN);
            if !n.is_finite() || n <= 0.0 || n > max {
                return Err(format!(
                    "Limit must be greater than 0 and at most {}",
                    max as i64
                ));
            }
            if t == "tokens" && n.fract() != 0.0 {
                return Err("Token limit must be a whole number".to_string());
            }
            out.limit = Some(Some(KeyLimit {
                limit_type: t.to_string(),
                value: n,
                reset: r.to_string(),
            }));
        }
    }
    if let Some(exp) = body.get("expiresAt") {
        if exp.is_null() || exp.as_str() == Some("") {
            out.expires_at = Some(None);
        } else if let Some(s) = exp.as_str() {
            let dt = DateTime::parse_from_rfc3339(s)
                .map_err(|_| "expiresAt must be a valid date".to_string())?;
            out.expires_at = Some(Some(
                dt.with_timezone(&Utc)
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string(),
            ));
        } else {
            return Err("expiresAt must be a valid date".to_string());
        }
    }
    Ok(out)
}

/// `[start, end)` bounds in ISO-8601 UTC for `limitPeriodBounds(reset)` (local calendar periods).
pub fn limit_period_bounds(reset: &str) -> (Option<String>, Option<String>) {
    let now = Local::now();
    let naive_date = now.date_naive();
    let (start_date, end_date) = match reset {
        "daily" => (Some(naive_date), naive_date.succ_opt()),
        "weekly" => {
            let days_from_mon = naive_date.weekday().num_days_from_monday() as i64;
            let mon = naive_date - chrono::Duration::days(days_from_mon);
            (Some(mon), Some(mon + chrono::Duration::days(7)))
        }
        "monthly" => {
            let first = naive_date.with_day(1);
            let next_month = if naive_date.month() == 12 {
                chrono::NaiveDate::from_ymd_opt(naive_date.year() + 1, 1, 1)
            } else {
                chrono::NaiveDate::from_ymd_opt(naive_date.year(), naive_date.month() + 1, 1)
            };
            (first, next_month)
        }
        _ => (None, None),
    };
    let to_iso = |d: Option<chrono::NaiveDate>| -> Option<String> {
        let ndt = d?.and_hms_opt(0, 0, 0)?;
        let local_dt = Local.from_local_datetime(&ndt).earliest()?;
        Some(
            local_dt
                .with_timezone(&Utc)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string(),
        )
    };
    (to_iso(start_date), to_iso(end_date))
}

/// `keyLimitStatus(key, usage)` JSON object (or `Null` if no limit/expiry).
pub fn key_limit_status_json(key: &ApiKey, cost: f64, tokens: i64) -> Value {
    let expired = is_expired(key.expires_at.as_deref());
    let Some(limit) = &key.limit else {
        if key.expires_at.is_none() {
            return Value::Null;
        }
        return json!({
            "expired": expired,
            "expiresAt": key.expires_at,
            "limit": null
        });
    };
    let used = if limit.limit_type == "tokens" {
        tokens as f64
    } else {
        cost
    };
    let (_, end_iso) = limit_period_bounds(&limit.reset);
    json!({
        "expired": expired,
        "expiresAt": key.expires_at,
        "limit": limit,
        "used": used,
        "ratio": used / limit.value,
        "blocked": used >= limit.value,
        "resetsAt": end_iso
    })
}

/// Client-facing 403 message (`keyAccessDeniedMessage`).
pub fn key_access_denied_message(requested: &str) -> String {
    format!("This API key is not allowed to use model \"{requested}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_roundtrip_and_crc() {
        let secret = "endpoint-proxy-api-key-secret";
        let (key, key_id) = generate_api_key_with_machine(secret, "0123456789abcdef");
        let parsed = parse_api_key(secret, &key).unwrap();
        assert!(parsed.is_new_format);
        assert_eq!(parsed.machine_id.as_deref(), Some("0123456789abcdef"));
        assert_eq!(parsed.key_id, key_id);
        // Tampered CRC fails.
        assert!(parse_api_key(secret, &format!("{key}x")).is_none());
        assert!(parse_api_key("other-secret", &key).is_none());
        // Legacy format passes.
        let legacy = parse_api_key(secret, "sk-abcdef12").unwrap();
        assert!(!legacy.is_new_format);
    }

    #[test]
    fn header_extraction() {
        let mut h = HeaderMap::new();
        h.insert("x-goog-api-key", "gkey".parse().unwrap());
        assert_eq!(extract_api_key(&h), None);
        assert_eq!(extract_client_api_key(&h, None).as_deref(), Some("gkey"));
        assert_eq!(
            extract_client_api_key(&HeaderMap::new(), Some("a=1&key=qkey")).as_deref(),
            Some("qkey")
        );
    }

    #[test]
    fn validates_access_and_limits() {
        let a = validate_key_access_input(
            &json!({"restricted": true, "allow": [" openai/gpt-4o ", "OPENAI/GPT-4O"]}),
        )
        .unwrap();
        assert_eq!(a.allow, vec!["openai/gpt-4o"]);
        assert!(validate_key_access_input(&json!({"restricted": true, "allow": "bad"})).is_err());

        let lim = validate_key_limit_input(
            &json!({"limit": {"type": "tokens", "value": 1000, "reset": "daily"}}),
        )
        .unwrap();
        assert_eq!(lim.limit.unwrap().unwrap().value, 1000.0);
        assert!(validate_key_limit_input(
            &json!({"limit": {"type": "tokens", "value": 1.5, "reset": "daily"}})
        )
        .is_err());
    }
}

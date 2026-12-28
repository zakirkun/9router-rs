//! Startup/shutdown lifecycle orchestration, quota auto-ping scheduler, and anchored
//! ping schedule calculation
//! (reference: `src/instrumentation.js`, `src/shared/services/initializeApp.js`,
//! `src/shared/services/quotaAutoPing.js`, `src/shared/services/quotaPingSchedule.js`,
//! `src/shared/constants/config.js`).

use crate::db::{now_iso, Connection, ConnectionFilter, Db, Settings};
use crate::executor::{
    check_and_refresh_token, persist_refreshed_credentials_to_db, DefaultExecutor, ExecuteRequest,
};
use crate::registry;
use crate::state::AppState;
use crate::types::Credentials;
use crate::util::parse_iso_ms;
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

// ── Constants (QUOTA_AUTOPING_CONFIG, initializeApp, quotaPingSchedule) ──────

/// Defer heavy startup tasks by 3s so first HTTP requests are not starved (`STARTUP_DEFER_MS`).
pub const STARTUP_DEFER_MS: u64 = 3_000;

/// Quota auto-ping scheduler tick interval (60s).
pub const QUOTA_AUTOPING_TICK_INTERVAL_MS: u64 = 60_000;

/// Fire reactive ping once reset passes within 5s lead tolerance (`pingLeadMs`).
pub const QUOTA_AUTOPING_PING_LEAD_MS: i64 = 5_000;

/// Re-fetch usage when within 5m of a cached reset (`refreshAheadMs`).
pub const QUOTA_AUTOPING_REFRESH_AHEAD_MS: i64 = 300_000;

/// Back off failed ping attempts for 15m (`failureCooldownMs`).
pub const QUOTA_AUTOPING_FAILURE_COOLDOWN_MS: i64 = 900_000;

/// Grace window for anchored schedule slots that became due while busy/down (30m).
pub const SLOT_GRACE_MS: i64 = 30 * 60 * 1000;

pub const PING_SCHEDULE_DEFAULT_ANCHOR: &str = "09:30";
pub const PING_SCHEDULE_DEFAULT_WINDOW_HOURS: f64 = 5.0;
pub const PING_SCHEDULE_DEFAULT_SLOTS_PER_DAY: usize = 3;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

const CLAUDE_PING_URL: &str = "https://api.anthropic.com/v1/messages?beta=true";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const CLAUDE_CLI_VERSION: &str = "2.1.337";
const CLAUDE_CLI_BETA: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05,advanced-tool-use-2025-11-20,effort-2025-11-24,structured-outputs-2025-12-15,fast-mode-2026-02-01,redact-thinking-2026-02-12,token-efficient-tools-2026-03-28";
const CLAUDE_USAGE_CACHE_TTL_MS: i64 = 300_000;
const CLAUDE_OAUTH_429_COOLDOWN_MS: i64 = 180_000;

#[derive(Debug, Clone, Copy)]
struct ProviderAutoPingConfig {
    provider: &'static str,
    settings_key: &'static str,
    quota_key: &'static str,
    ping_when_reset_at_slides: bool,
    reset_at_drift_ms: i64,
    min_ping_interval_ms: i64,
    skip_when_blocking_quota_exhausted: bool,
    ping_model: &'static str,
    ping_text: &'static str,
    ping_max_tokens: u32,
    ping_instructions: Option<&'static str>,
    ping_reasoning_effort: Option<&'static str>,
}

const AUTOPING_PROVIDERS: &[ProviderAutoPingConfig] = &[
    ProviderAutoPingConfig {
        provider: "claude",
        settings_key: "claudeAutoPing",
        quota_key: "session (5h)",
        ping_when_reset_at_slides: false,
        reset_at_drift_ms: 0,
        min_ping_interval_ms: 0,
        skip_when_blocking_quota_exhausted: false,
        ping_model: "claude-haiku-4-5-20251001",
        ping_text: "hi",
        ping_max_tokens: 1,
        ping_instructions: None,
        ping_reasoning_effort: None,
    },
    ProviderAutoPingConfig {
        provider: "codex",
        settings_key: "codexAutoPing",
        quota_key: "session",
        ping_when_reset_at_slides: true,
        reset_at_drift_ms: 30_000,
        min_ping_interval_ms: 600_000,
        skip_when_blocking_quota_exhausted: true,
        ping_model: "gpt-5.6-terra",
        ping_text: "hi",
        ping_max_tokens: 1,
        ping_instructions: Some("Reply with OK."),
        ping_reasoning_effort: Some("none"),
    },
];

// ── Timezone & Anchored Ping Schedule (`quotaPingSchedule.js`) ───────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DstRule {
    /// US/Canada: 2nd Sunday of March 02:00 local std -> 1st Sunday of November 02:00 local dst.
    UsCanada,
    /// EU/UK: last Sunday of March 01:00 UTC -> last Sunday of October 01:00 UTC.
    Europe,
    /// Australia: 1st Sunday of October 02:00 local std -> 1st Sunday of April 03:00 local dst.
    Australia,
    /// New Zealand: last Sunday of September 02:00 local std -> 1st Sunday of April 03:00 local dst.
    NewZealand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimezoneSpec {
    Local,
    FixedMinutes(i32),
    Dst {
        std_minutes: i32,
        dst_minutes: i32,
        rule: DstRule,
    },
}

fn nth_sunday_day(year: i32, month: u32, nth: u32) -> Option<u32> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let offset = (7 - first.weekday().num_days_from_sunday()) % 7;
    let day = 1 + offset + (nth.saturating_sub(1)) * 7;
    NaiveDate::from_ymd_opt(year, month, day).map(|d| d.day())
}

fn last_sunday_day(year: i32, month: u32) -> Option<u32> {
    let (next_y, next_m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let last = NaiveDate::from_ymd_opt(next_y, next_m, 1)?.pred_opt()?;
    let back = last.weekday().num_days_from_sunday();
    Some(last.day().saturating_sub(back))
}

fn utc_epoch_ms(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> Option<i64> {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
        .single()
        .map(|dt| dt.timestamp_millis())
}

impl TimezoneSpec {
    fn offset_ms_at_utc(self, utc_ms: i64) -> i64 {
        match self {
            Self::Local => Utc
                .timestamp_millis_opt(utc_ms)
                .single()
                .map(|dt| i64::from(dt.with_timezone(&Local).offset().local_minus_utc()) * 1000)
                .unwrap_or(0),
            Self::FixedMinutes(m) => i64::from(m) * 60_000,
            Self::Dst {
                std_minutes,
                dst_minutes,
                rule,
            } => {
                let Some(dt) = Utc.timestamp_millis_opt(utc_ms).single() else {
                    return i64::from(std_minutes) * 60_000;
                };
                let year = dt.year();
                let is_dst = match rule {
                    DstRule::UsCanada => {
                        let start = nth_sunday_day(year, 3, 2)
                            .and_then(|d| utc_epoch_ms(year, 3, d, 2, 0))
                            .map(|ms| ms - i64::from(std_minutes) * 60_000);
                        let end = nth_sunday_day(year, 11, 1)
                            .and_then(|d| utc_epoch_ms(year, 11, d, 2, 0))
                            .map(|ms| ms - i64::from(dst_minutes) * 60_000);
                        matches!((start, end), (Some(s), Some(e)) if utc_ms >= s && utc_ms < e)
                    }
                    DstRule::Europe => {
                        let start =
                            last_sunday_day(year, 3).and_then(|d| utc_epoch_ms(year, 3, d, 1, 0));
                        let end =
                            last_sunday_day(year, 10).and_then(|d| utc_epoch_ms(year, 10, d, 1, 0));
                        matches!((start, end), (Some(s), Some(e)) if utc_ms >= s && utc_ms < e)
                    }
                    DstRule::Australia => {
                        let end_apr = nth_sunday_day(year, 4, 1)
                            .and_then(|d| utc_epoch_ms(year, 4, d, 3, 0))
                            .map(|ms| ms - i64::from(dst_minutes) * 60_000);
                        let start_oct = nth_sunday_day(year, 10, 1)
                            .and_then(|d| utc_epoch_ms(year, 10, d, 2, 0))
                            .map(|ms| ms - i64::from(std_minutes) * 60_000);
                        matches!((end_apr, start_oct), (Some(e), Some(s)) if utc_ms < e || utc_ms >= s)
                    }
                    DstRule::NewZealand => {
                        let end_apr = nth_sunday_day(year, 4, 1)
                            .and_then(|d| utc_epoch_ms(year, 4, d, 3, 0))
                            .map(|ms| ms - i64::from(dst_minutes) * 60_000);
                        let start_sep = last_sunday_day(year, 9)
                            .and_then(|d| utc_epoch_ms(year, 9, d, 2, 0))
                            .map(|ms| ms - i64::from(std_minutes) * 60_000);
                        matches!((end_apr, start_sep), (Some(e), Some(s)) if utc_ms < e || utc_ms >= s)
                    }
                };
                let mins = if is_dst { dst_minutes } else { std_minutes };
                i64::from(mins) * 60_000
            }
        }
    }
}

fn parse_fixed_offset_minutes(raw: &str) -> Option<i32> {
    let s = raw
        .strip_prefix("UTC")
        .or_else(|| raw.strip_prefix("GMT"))
        .unwrap_or(raw);
    if s.is_empty() {
        return None;
    }
    let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
        (1, r)
    } else {
        let r = s.strip_prefix('-')?;
        (-1, r)
    };
    let (h, m): (i32, i32) = if let Some((hs, ms)) = rest.split_once(':') {
        if hs.is_empty() || hs.len() > 2 || ms.len() != 2 {
            return None;
        }
        (hs.parse().ok()?, ms.parse().ok()?)
    } else if rest.len() == 4 && rest.chars().all(|c| c.is_ascii_digit()) {
        (rest.get(0..2)?.parse().ok()?, rest.get(2..4)?.parse().ok()?)
    } else if !rest.is_empty() && rest.len() <= 2 && rest.chars().all(|c| c.is_ascii_digit()) {
        (rest.parse().ok()?, 0)
    } else {
        return None;
    };
    if h > 14 || m > 59 || (h == 14 && m > 0) {
        return None;
    }
    Some(sign * (h * 60 + m))
}

fn parse_etc_gmt(raw: &str) -> Option<i32> {
    let rest = raw.strip_prefix("Etc/GMT")?;
    if rest.is_empty() {
        return Some(0);
    }
    // POSIX `Etc/GMT+N` has inverted sign: `Etc/GMT+5` is UTC-5, `Etc/GMT-7` is UTC+7.
    let (sign, digits) = if let Some(d) = rest.strip_prefix('+') {
        (-1, d)
    } else {
        let d = rest.strip_prefix('-')?;
        (1, d)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = digits.parse().ok()?;
    if hours > 14 {
        return None;
    }
    Some(sign * hours * 60)
}

fn parse_timezone(tz: &str) -> Option<TimezoneSpec> {
    let trimmed = tz.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed {
        "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT" | "Etc/Universal" | "Z" => {
            return Some(TimezoneSpec::FixedMinutes(0));
        }
        "Local" => return Some(TimezoneSpec::Local),
        // US & Canada (DST)
        "America/New_York" | "America/Toronto" | "America/Detroit" | "US/Eastern" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: -5 * 60,
                dst_minutes: -4 * 60,
                rule: DstRule::UsCanada,
            });
        }
        "America/Chicago" | "America/Winnipeg" | "US/Central" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: -6 * 60,
                dst_minutes: -5 * 60,
                rule: DstRule::UsCanada,
            });
        }
        "America/Denver" | "America/Edmonton" | "US/Mountain" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: -7 * 60,
                dst_minutes: -6 * 60,
                rule: DstRule::UsCanada,
            });
        }
        "America/Los_Angeles" | "America/Vancouver" | "US/Pacific" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: -8 * 60,
                dst_minutes: -7 * 60,
                rule: DstRule::UsCanada,
            });
        }
        "America/Anchorage" | "US/Alaska" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: -9 * 60,
                dst_minutes: -8 * 60,
                rule: DstRule::UsCanada,
            });
        }
        "America/Halifax" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: -4 * 60,
                dst_minutes: -3 * 60,
                rule: DstRule::UsCanada,
            });
        }
        "America/St_Johns" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: -(3 * 60 + 30),
                dst_minutes: -(2 * 60 + 30),
                rule: DstRule::UsCanada,
            });
        }
        // Europe & UK (DST)
        "Europe/London" | "Europe/Dublin" | "Europe/Lisbon" | "Atlantic/Canary" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: 0,
                dst_minutes: 60,
                rule: DstRule::Europe,
            });
        }
        "Europe/Paris" | "Europe/Berlin" | "Europe/Amsterdam" | "Europe/Brussels"
        | "Europe/Madrid" | "Europe/Rome" | "Europe/Zurich" | "Europe/Vienna" | "Europe/Warsaw"
        | "Europe/Prague" | "Europe/Stockholm" | "Europe/Oslo" | "Europe/Copenhagen"
        | "Europe/Budapest" | "Europe/Belgrade" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: 60,
                dst_minutes: 120,
                rule: DstRule::Europe,
            });
        }
        "Europe/Athens" | "Europe/Bucharest" | "Europe/Helsinki" | "Europe/Sofia"
        | "Europe/Kyiv" | "Europe/Kiev" | "Europe/Tallinn" | "Europe/Riga" | "Europe/Vilnius" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: 120,
                dst_minutes: 180,
                rule: DstRule::Europe,
            });
        }
        // Australia & New Zealand (DST)
        "Australia/Sydney" | "Australia/Melbourne" | "Australia/Hobart" | "Australia/Canberra" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: 10 * 60,
                dst_minutes: 11 * 60,
                rule: DstRule::Australia,
            });
        }
        "Australia/Adelaide" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: 9 * 60 + 30,
                dst_minutes: 10 * 60 + 30,
                rule: DstRule::Australia,
            });
        }
        "Pacific/Auckland" => {
            return Some(TimezoneSpec::Dst {
                std_minutes: 12 * 60,
                dst_minutes: 13 * 60,
                rule: DstRule::NewZealand,
            });
        }
        // Major fixed-offset IANA zones
        "Pacific/Honolulu" | "US/Hawaii" => return Some(TimezoneSpec::FixedMinutes(-10 * 60)),
        "America/Phoenix" => return Some(TimezoneSpec::FixedMinutes(-7 * 60)),
        "America/Mexico_City" | "America/Costa_Rica" | "America/Guatemala" => {
            return Some(TimezoneSpec::FixedMinutes(-6 * 60));
        }
        "America/Bogota" | "America/Lima" | "America/Panama" => {
            return Some(TimezoneSpec::FixedMinutes(-5 * 60));
        }
        "America/Caracas" | "America/La_Paz" => return Some(TimezoneSpec::FixedMinutes(-4 * 60)),
        "America/Sao_Paulo" | "America/Argentina/Buenos_Aires" | "America/Montevideo" => {
            return Some(TimezoneSpec::FixedMinutes(-3 * 60));
        }
        "Atlantic/Reykjavik" | "Africa/Accra" => return Some(TimezoneSpec::FixedMinutes(0)),
        "Africa/Lagos" => return Some(TimezoneSpec::FixedMinutes(60)),
        "Africa/Johannesburg" | "Africa/Cairo" => return Some(TimezoneSpec::FixedMinutes(120)),
        "Europe/Moscow" | "Europe/Istanbul" | "Asia/Istanbul" | "Asia/Riyadh" | "Asia/Baghdad"
        | "Asia/Qatar" | "Asia/Kuwait" | "Africa/Nairobi" | "Africa/Addis_Ababa" => {
            return Some(TimezoneSpec::FixedMinutes(3 * 60))
        }
        "Asia/Tehran" => return Some(TimezoneSpec::FixedMinutes(3 * 60 + 30)),
        "Asia/Dubai" | "Asia/Muscat" | "Asia/Baku" | "Asia/Tbilisi" => {
            return Some(TimezoneSpec::FixedMinutes(4 * 60));
        }
        "Asia/Karachi" | "Asia/Tashkent" => return Some(TimezoneSpec::FixedMinutes(5 * 60)),
        "Asia/Kolkata" | "Asia/Calcutta" | "Asia/Colombo" => {
            return Some(TimezoneSpec::FixedMinutes(5 * 60 + 30));
        }
        "Asia/Kathmandu" | "Asia/Katmandu" => {
            return Some(TimezoneSpec::FixedMinutes(5 * 60 + 45));
        }
        "Asia/Dhaka" | "Asia/Almaty" => return Some(TimezoneSpec::FixedMinutes(6 * 60)),
        "Asia/Yangon" | "Asia/Rangoon" => return Some(TimezoneSpec::FixedMinutes(6 * 60 + 30)),
        "Asia/Ho_Chi_Minh" | "Asia/Saigon" | "Asia/Bangkok" | "Asia/Jakarta"
        | "Asia/Phnom_Penh" | "Asia/Vientiane" => return Some(TimezoneSpec::FixedMinutes(7 * 60)),
        "Asia/Singapore" | "Asia/Shanghai" | "Asia/Hong_Kong" | "Asia/Taipei" | "Asia/Manila"
        | "Asia/Kuala_Lumpur" | "Asia/Chongqing" | "Asia/Macau" | "Australia/Perth" => {
            return Some(TimezoneSpec::FixedMinutes(8 * 60))
        }
        "Asia/Tokyo" | "Asia/Seoul" => return Some(TimezoneSpec::FixedMinutes(9 * 60)),
        "Australia/Darwin" => return Some(TimezoneSpec::FixedMinutes(9 * 60 + 30)),
        "Australia/Brisbane" => return Some(TimezoneSpec::FixedMinutes(10 * 60)),
        _ => {}
    }

    if let Some(m) = parse_etc_gmt(trimmed) {
        return Some(TimezoneSpec::FixedMinutes(m));
    }
    if let Some(m) = parse_fixed_offset_minutes(trimmed) {
        return Some(TimezoneSpec::FixedMinutes(m));
    }
    None
}

/// True when `timezone` is a recognized IANA or fixed-offset timezone string.
pub fn is_valid_timezone(timezone: &str) -> bool {
    parse_timezone(timezone).is_some()
}

/// Return the default local timezone identifier (`getLocalTimezone()`).
pub fn get_local_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let trimmed = tz.trim();
        if is_valid_timezone(trimmed) {
            return trimmed.to_string();
        }
    }
    let offset_secs = Local::now().offset().local_minus_utc();
    if offset_secs == 0 {
        return "UTC".to_string();
    }
    let sign = if offset_secs >= 0 { '+' } else { '-' };
    let abs_mins = offset_secs.unsigned_abs() / 60;
    let hours = abs_mins / 60;
    let mins = abs_mins % 60;
    format!("{sign}{hours:02}:{mins:02}")
}

/// Normalized anchored ping schedule (`normalizePingSchedule` in `quotaPingSchedule.js`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PingSchedule {
    pub enabled: bool,
    pub anchor: String,
    pub timezone: String,
    pub window_hours: f64,
    pub slots_per_day: usize,
}

/// A concrete scheduled ping slot with its local-date key and UTC epoch timestamp in ms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingSlot {
    pub key: String,
    pub index: usize,
    pub at: i64,
}

/// Parse `"HH:MM"` or `"H:MM"` anchor string (`parseAnchor` in `quotaPingSchedule.js`).
pub fn parse_anchor(anchor: &str) -> Option<(u32, u32)> {
    let trimmed = anchor.trim();
    let (h_str, m_str) = trimmed.split_once(':')?;
    if h_str.is_empty()
        || h_str.len() > 2
        || m_str.len() != 2
        || !h_str.chars().all(|c| c.is_ascii_digit())
        || !m_str.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let hour: u32 = h_str.parse().ok()?;
    let minute: u32 = m_str.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// Maximum slots that fit inside a 24-hour day for a given window size (`maxSlotsPerDay`).
pub fn max_slots_per_day(window_hours: f64) -> usize {
    if !window_hours.is_finite() || window_hours <= 0.0 {
        return 1;
    }
    ((24.0 / window_hours).floor() as i64).max(1) as usize
}

fn clamp_json_number(val: Option<&Value>, fallback: f64, min: f64, max: f64) -> f64 {
    let parsed = match val {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok()
            }
        }
        _ => None,
    };
    match parsed.filter(|f| f.is_finite()) {
        Some(v) => v.clamp(min, max),
        None => fallback,
    }
}

/// Normalize a raw schedule JSON object, returning `None` when absent or not enabled
/// (`normalizePingSchedule` in `quotaPingSchedule.js`).
pub fn normalize_ping_schedule(raw: Option<&Value>) -> Option<PingSchedule> {
    let obj = raw?.as_object()?;
    if obj.get("enabled") != Some(&Value::Bool(true)) {
        return None;
    }
    let (hour, minute) = obj
        .get("anchor")
        .and_then(Value::as_str)
        .and_then(parse_anchor)
        .unwrap_or((9, 30));
    let anchor = format!("{hour:02}:{minute:02}");
    let timezone = obj
        .get("timezone")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tz| is_valid_timezone(tz))
        .map(str::to_string)
        .unwrap_or_else(get_local_timezone);
    let window_hours = clamp_json_number(
        obj.get("windowHours"),
        PING_SCHEDULE_DEFAULT_WINDOW_HOURS,
        0.5,
        24.0,
    );
    let max_slots = max_slots_per_day(window_hours) as f64;
    let slots_per_day = clamp_json_number(
        obj.get("slotsPerDay"),
        PING_SCHEDULE_DEFAULT_SLOTS_PER_DAY as f64,
        1.0,
        max_slots,
    )
    .round() as usize;

    Some(PingSchedule {
        enabled: true,
        anchor,
        timezone,
        window_hours,
        slots_per_day,
    })
}

fn zoned_ymd(utc_ms: i64, tz: TimezoneSpec) -> Option<(i32, u32, u32)> {
    let offset_ms = tz.offset_ms_at_utc(utc_ms);
    let dt = Utc.timestamp_millis_opt(utc_ms + offset_ms).single()?;
    Some((dt.year(), dt.month(), dt.day()))
}

/// Convert wall-clock `{ year, month, day, hour, minute }` in `tz` to UTC epoch ms
/// with a second pass to handle DST transitions (`zonedWallClockToUtcMs`).
fn zoned_wall_clock_to_utc_ms(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    tz: TimezoneSpec,
) -> Option<i64> {
    let naive = utc_epoch_ms(year, month, day, hour, minute)?;
    let offset = tz.offset_ms_at_utc(naive);
    let candidate = naive - offset;
    let refined = tz.offset_ms_at_utc(candidate);
    Some(if refined == offset {
        candidate
    } else {
        naive - refined
    })
}

fn slots_for_anchor_day(schedule: &PingSchedule, anchor_day_ms: i64) -> Vec<PingSlot> {
    let Some((hour, minute)) = parse_anchor(&schedule.anchor) else {
        return Vec::new();
    };
    let tz = parse_timezone(&schedule.timezone).unwrap_or(TimezoneSpec::FixedMinutes(0));
    let Some((year, month, day)) = zoned_ymd(anchor_day_ms, tz) else {
        return Vec::new();
    };
    let Some(first_at) = zoned_wall_clock_to_utc_ms(year, month, day, hour, minute, tz) else {
        return Vec::new();
    };
    let date = format!("{year:04}-{month:02}-{day:02}");
    let step_ms = (schedule.window_hours * HOUR_MS as f64).round() as i64;
    (0..schedule.slots_per_day)
        .map(|index| PingSlot {
            key: format!("{date}#{index}"),
            index,
            at: first_at + (index as i64) * step_ms,
        })
        .collect()
}

/// Compute all schedule slots across yesterday, today, and tomorrow sorted ascending
/// (`getScheduleSlots` in `quotaPingSchedule.js`).
pub fn get_schedule_slots(schedule: &PingSchedule, now_ms: i64) -> Vec<PingSlot> {
    if !schedule.enabled {
        return Vec::new();
    }
    let mut slots = Vec::with_capacity(schedule.slots_per_day * 3);
    slots.extend(slots_for_anchor_day(schedule, now_ms - DAY_MS));
    slots.extend(slots_for_anchor_day(schedule, now_ms));
    slots.extend(slots_for_anchor_day(schedule, now_ms + DAY_MS));
    slots.sort_by_key(|s| s.at);
    slots
}

/// Most recent slot that is due (`slot.at <= now_ms`) and inside `grace_ms`
/// (`getDuePingSlot` in `quotaPingSchedule.js`).
pub fn get_due_ping_slot(schedule: &PingSchedule, now_ms: i64, grace_ms: i64) -> Option<PingSlot> {
    get_schedule_slots(schedule, now_ms)
        .into_iter()
        .rfind(|slot| slot.at <= now_ms && now_ms - slot.at <= grace_ms)
}

/// Next upcoming slot strictly after `now_ms` (`getNextPingSlot`).
pub fn get_next_ping_slot(schedule: &PingSchedule, now_ms: i64) -> Option<PingSlot> {
    get_schedule_slots(schedule, now_ms)
        .into_iter()
        .find(|slot| slot.at > now_ms)
}

/// Format `"HH:MM"` labels for each daily slot (`getScheduleSlotLabels`).
pub fn get_schedule_slot_labels(schedule: &PingSchedule) -> Vec<String> {
    if !schedule.enabled {
        return Vec::new();
    }
    let Some((hour, minute)) = parse_anchor(&schedule.anchor) else {
        return Vec::new();
    };
    let start_mins = (hour * 60 + minute) as f64;
    (0..schedule.slots_per_day)
        .map(|index| {
            let total = (start_mins + (index as f64) * schedule.window_hours * 60.0)
                .round()
                .rem_euclid(1440.0) as u32;
            format!("{:02}:{:02}", total / 60, total % 60)
        })
        .collect()
}

// ── Quota Auto-Ping Scheduler (`quotaAutoPing.js`) ───────────────────────────

/// True when any account opted into reactive auto-ping or has an enabled ping schedule
/// (`hasQuotaAutoPingEnabled` in `initializeApp.js` / `hasAnyAutoPingEnabled` in `quotaAutoPing.js`).
pub fn has_quota_auto_ping_enabled(settings: &Settings) -> bool {
    AUTOPING_PROVIDERS.iter().any(|cfg| {
        let Some(section) = settings.get(cfg.settings_key).and_then(Value::as_object) else {
            return false;
        };
        let has_conn = section
            .get("connections")
            .and_then(Value::as_object)
            .is_some_and(|m| {
                m.values()
                    .any(|v| crate::translator::concerns::truthy(Some(v)))
            });
        let has_schedule = section
            .get("schedules")
            .and_then(Value::as_object)
            .is_some_and(|m| {
                m.values()
                    .any(|v| normalize_ping_schedule(Some(v)).is_some())
            });
        has_conn || has_schedule
    })
}

fn normalize_reset_key(reset_at: &str) -> String {
    let Some(ms) = parse_iso_ms(reset_at) else {
        return reset_at.to_string();
    };
    let floored = ms.div_euclid(60_000) * 60_000;
    Utc.timestamp_millis_opt(floored)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| reset_at.to_string())
}

fn get_reset_drift_ms(previous_reset_at: &str, next_reset_at: &str) -> i64 {
    let (Some(prev_ms), Some(next_ms)) =
        (parse_iso_ms(previous_reset_at), parse_iso_ms(next_reset_at))
    else {
        return 0;
    };
    next_ms - prev_ms
}

fn to_finite_f64(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
            }
        }
        _ => None,
    }
}

/// True when a quota entry indicates 0 remaining (`isQuotaExhausted`).
pub fn is_quota_exhausted(quota: Option<&Value>) -> bool {
    let Some(obj) = quota.and_then(Value::as_object) else {
        return false;
    };
    if obj.get("unlimited") == Some(&Value::Bool(true)) {
        return false;
    }
    if let Some(remaining) = to_finite_f64(obj.get("remaining")) {
        return remaining <= 0.0;
    }
    if let (Some(used), Some(total)) = (
        to_finite_f64(obj.get("used")),
        to_finite_f64(obj.get("total")),
    ) {
        return total > 0.0 && used >= total;
    }
    false
}

fn is_blocking_quota_name(name: &str, session_key: &str) -> bool {
    name != session_key && !name.to_ascii_lowercase().contains("session")
}

/// True when any non-session quota window (e.g. weekly) is exhausted (`hasExhaustedBlockingQuota`).
pub fn has_exhausted_blocking_quota(quotas: &Map<String, Value>, session_key: &str) -> bool {
    quotas
        .iter()
        .any(|(name, q)| is_blocking_quota_name(name, session_key) && is_quota_exhausted(Some(q)))
}

fn was_pinged_recently(conn: &Connection, interval_ms: i64, now_ms: i64) -> bool {
    if interval_ms <= 0 {
        return false;
    }
    conn.str_field("lastPingAt")
        .and_then(parse_iso_ms)
        .is_some_and(|last_ms| now_ms - last_ms < interval_ms)
}

fn should_ping_for_reset(
    cfg: &ProviderAutoPingConfig,
    cached_reset: Option<&str>,
    reset_at: &str,
    now_ms: i64,
) -> bool {
    if cfg.ping_when_reset_at_slides {
        return cached_reset
            .is_some_and(|prev| get_reset_drift_ms(prev, reset_at) >= cfg.reset_at_drift_ms);
    }
    parse_iso_ms(reset_at).is_some_and(|reset_ms| now_ms >= reset_ms - QUOTA_AUTOPING_PING_LEAD_MS)
}

#[derive(Default)]
struct AutoPingRuntimeCache {
    reset_cache: HashMap<String, String>,
    failure_cache: HashMap<String, i64>,
    claude_usage_cache: HashMap<String, (Value, i64)>,
    claude_429_cooldown: HashMap<String, i64>,
}

static AUTO_PING_CACHE: LazyLock<Mutex<AutoPingRuntimeCache>> =
    LazyLock::new(|| Mutex::new(AutoPingRuntimeCache::default()));
static AUTO_PING_TICK_RUNNING: AtomicBool = AtomicBool::new(false);
static AUTO_PING_SCHEDULER_ACTIVE: AtomicBool = AtomicBool::new(false);
static AUTO_PING_STOP_NOTIFY: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));
static AUTO_PING_HANDLE: LazyLock<Mutex<Option<tokio::task::JoinHandle<()>>>> =
    LazyLock::new(|| Mutex::new(None));

static LIFECYCLE_STOP_NOTIFY: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));
static DEFERRED_STARTUP_HANDLE: LazyLock<Mutex<Option<tokio::task::JoinHandle<()>>>> =
    LazyLock::new(|| Mutex::new(None));

fn map_stainless_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "MacOS",
        "windows" => "Windows",
        "linux" => "Linux",
        "freebsd" => "FreeBSD",
        _ => "Other",
    }
}

fn map_stainless_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "other",
    }
}

fn parse_reset_time_value(val: Option<&Value>) -> Value {
    let Some(v) = val else {
        return Value::Null;
    };
    match v {
        Value::Null => Value::Null,
        Value::Number(n) => {
            if let Some(num) = n.as_f64().filter(|f| f.is_finite()) {
                let ms = if num < 1e12 {
                    (num * 1000.0) as i64
                } else {
                    num as i64
                };
                Utc.timestamp_millis_opt(ms)
                    .single()
                    .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Value::Null;
            }
            if trimmed.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(num) = trimmed.parse::<i64>() {
                    let ms = if num < 1_000_000_000_000 {
                        num * 1000
                    } else {
                        num
                    };
                    return Utc
                        .timestamp_millis_opt(ms)
                        .single()
                        .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
                        .unwrap_or(Value::Null);
                }
            }
            DateTime::parse_from_rfc3339(trimmed)
                .map(|d| {
                    json!(d
                        .with_timezone(&Utc)
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string())
                })
                .unwrap_or_else(|_| json!(trimmed))
        }
        _ => Value::Null,
    }
}

/// Hydrate per-connection proxy pool settings onto `provider_specific_data` with
/// `strictProxy: false` (matching `quotaAutoPing.js:102-110`).
async fn hydrate_autoping_proxy(db: &Db, psd: &mut Map<String, Value>) {
    let raw_pool_id = psd
        .get("proxyPoolId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let pool_id = if raw_pool_id == "__none__" {
        String::new()
    } else {
        raw_pool_id
    };
    if !pool_id.is_empty() {
        if let Ok(Some(pool)) = db.get_proxy_pool_by_id(&pool_id).await {
            let is_active = pool.get("isActive") == Some(&Value::Bool(true));
            let proxy_url = pool
                .get("proxyUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let no_proxy = pool
                .get("noProxy")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let pool_type = pool.get("type").and_then(Value::as_str).unwrap_or("http");
            if is_active && !proxy_url.is_empty() {
                if matches!(pool_type, "vercel" | "cloudflare" | "deno" | "netlify") {
                    psd.insert("connectionProxyEnabled".into(), json!(false));
                    psd.insert("connectionProxyUrl".into(), json!(""));
                    psd.insert("connectionNoProxy".into(), json!(no_proxy));
                    psd.insert("vercelRelayUrl".into(), json!(proxy_url));
                } else {
                    psd.insert("connectionProxyEnabled".into(), json!(true));
                    psd.insert("connectionProxyUrl".into(), json!(proxy_url));
                    psd.insert("connectionNoProxy".into(), json!(no_proxy));
                    psd.insert("vercelRelayUrl".into(), json!(""));
                }
            }
        }
    }
    psd.insert("strictProxy".into(), json!(false));
}

fn usage_url_from_registry(provider: &str, key: &str, fallback: &str) -> String {
    registry::transport(provider)
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

async fn fetch_claude_quota_usage(state: &AppState, creds: &Credentials) -> Result<Value, String> {
    let Some(token) = creds.access_token_str() else {
        return Err("missing Claude access token".into());
    };
    let now_ms = Utc::now().timestamp_millis();
    let (cached_fresh, stale, in_429_cooldown) = AUTO_PING_CACHE
        .lock()
        .map(|g| {
            let hit = g.claude_usage_cache.get(token);
            let fresh = hit.and_then(|(val, exp)| (*exp > now_ms).then(|| val.clone()));
            let stale = hit.map(|(val, _)| val.clone());
            let cooling = g
                .claude_429_cooldown
                .get(token)
                .is_some_and(|&until| now_ms < until);
            (fresh, stale, cooling)
        })
        .unwrap_or((None, None, false));

    if let Some(val) = cached_fresh {
        return Ok(val);
    }
    if in_429_cooldown {
        return Ok(stale.unwrap_or_else(|| json!({})));
    }

    let oauth_url = usage_url_from_registry(
        "claude",
        "oauthUrl",
        "https://api.anthropic.com/api/oauth/usage",
    );
    let url = format!("{oauth_url}?cedar_ember=1");
    let client = state.http.client_for(&url, Some(creds))?;
    let resp = tokio::time::timeout(
        Duration::from_secs(12),
        client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header(
                "User-Agent",
                format!("claude-cli/{CLAUDE_CLI_VERSION} (external, cli)"),
            )
            .send(),
    )
    .await
    .map_err(|_| "Claude usage request timed out".to_string())?
    .map_err(|e| e.to_string())?;

    let status = resp.status().as_u16();
    if status == 429 {
        if let Ok(mut g) = AUTO_PING_CACHE.lock() {
            g.claude_429_cooldown.insert(
                token.to_string(),
                Utc::now().timestamp_millis() + CLAUDE_OAUTH_429_COOLDOWN_MS,
            );
        }
        return Ok(stale.unwrap_or_else(|| json!({})));
    }
    if status == 401 {
        return Err("Claude OAuth token unauthorized (401)".into());
    }
    if !resp.status().is_success() {
        return Ok(stale.unwrap_or_else(|| json!({})));
    }

    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let mut quotas = Map::new();
    let make_quota = |w: &Map<String, Value>| -> Option<Value> {
        let used = w.get("utilization").and_then(Value::as_f64)?;
        let remaining = (100.0 - used).max(0.0);
        Some(json!({
            "used": used,
            "total": 100,
            "remaining": remaining,
            "remainingPercentage": remaining,
            "resetAt": parse_reset_time_value(w.get("resets_at")),
            "unlimited": false,
        }))
    };
    if let Some(w) = data.get("five_hour").and_then(Value::as_object) {
        if let Some(q) = make_quota(w) {
            quotas.insert("session (5h)".into(), q);
        }
    }
    if let Some(w) = data.get("seven_day").and_then(Value::as_object) {
        if let Some(q) = make_quota(w) {
            quotas.insert("weekly (7d)".into(), q);
        }
    }
    if let Some(obj) = data.as_object() {
        for (k, v) in obj {
            if let Some(suffix) = k.strip_prefix("seven_day_") {
                if let Some(w) = v.as_object() {
                    if let Some(q) = make_quota(w) {
                        quotas.insert(format!("weekly {suffix} (7d)"), q);
                    }
                }
            }
        }
    }
    if let Some(limits) = data.get("limits").and_then(Value::as_array) {
        for limit in limits {
            if limit.get("kind").and_then(Value::as_str) != Some("weekly_scoped") {
                continue;
            }
            let model_name = limit
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if model_name.is_empty() {
                continue;
            }
            if let Some(pct) = limit.get("percent").and_then(Value::as_f64) {
                let used = pct.clamp(0.0, 100.0);
                let remaining = (100.0 - used).max(0.0);
                quotas.insert(
                    format!("weekly {model_name} (7d)"),
                    json!({
                        "used": used,
                        "total": 100,
                        "remaining": remaining,
                        "remainingPercentage": remaining,
                        "resetAt": parse_reset_time_value(limit.get("resets_at")),
                        "unlimited": false,
                    }),
                );
            }
        }
    }

    let result = json!({ "quotas": Value::Object(quotas) });
    if let Ok(mut g) = AUTO_PING_CACHE.lock() {
        g.claude_usage_cache.insert(
            token.to_string(),
            (
                result.clone(),
                Utc::now().timestamp_millis() + CLAUDE_USAGE_CACHE_TTL_MS,
            ),
        );
    }
    Ok(result)
}

fn format_codex_window(window: &Value) -> Value {
    let used = to_finite_f64(
        window
            .get("used_percent")
            .or_else(|| window.get("percent_used")),
    )
    .unwrap_or(0.0)
    .clamp(0.0, 100.0);
    json!({
        "used": used,
        "total": 100,
        "remaining": (100.0 - used).max(0.0),
        "resetAt": parse_reset_time_value(
            window
                .get("reset_at")
                .or_else(|| window.get("resets_at"))
                .or_else(|| window.get("resetAt"))
        ),
        "unlimited": false,
    })
}

fn append_codex_windows(quotas: &mut Map<String, Value>, prefix: &str, snapshot: Option<&Value>) {
    let Some(snap) = snapshot.filter(|v| v.is_object()) else {
        return;
    };
    let rl = snap
        .get("rate_limit")
        .filter(|v| v.is_object())
        .unwrap_or(snap);
    let primary = rl
        .get("primary_window")
        .or_else(|| rl.get("primary"))
        .or_else(|| snap.get("primary_window"))
        .or_else(|| snap.get("primary"));
    let secondary = rl
        .get("secondary_window")
        .or_else(|| rl.get("secondary"))
        .or_else(|| snap.get("secondary_window"))
        .or_else(|| snap.get("secondary"));
    if let Some(p) = primary.filter(|v| v.is_object()) {
        let key = if prefix.is_empty() {
            "session".to_string()
        } else {
            format!("{prefix}_session")
        };
        quotas.insert(key, format_codex_window(p));
    }
    if let Some(s) = secondary.filter(|v| v.is_object()) {
        let key = if prefix.is_empty() {
            "weekly".to_string()
        } else {
            format!("{prefix}_weekly")
        };
        quotas.insert(key, format_codex_window(s));
    }
}

async fn fetch_codex_quota_usage(state: &AppState, creds: &Credentials) -> Result<Value, String> {
    let Some(token) = creds.access_token_str() else {
        return Err("missing Codex access token".into());
    };
    let url = usage_url_from_registry("codex", "url", "https://chatgpt.com/backend-api/wham/usage");
    let client = state.http.client_for(&url, Some(creds))?;
    let mut req = client
        .get(&url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json");
    if let Some(account_id) = creds
        .psd_str("workspaceId")
        .or_else(|| creds.psd_str("accountId"))
        .or_else(|| creds.psd_str("chatgptAccountId"))
    {
        req = req.header("ChatGPT-Account-ID", account_id);
    }
    let resp = tokio::time::timeout(Duration::from_secs(12), req.send())
        .await
        .map_err(|_| "Codex usage request timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    if status == 401 {
        return Err("Codex OAuth token unauthorized (401)".into());
    }
    if !resp.status().is_success() {
        return Ok(json!({}));
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let normal_rl = data
        .get("rate_limit")
        .or_else(|| data.get("rate_limits"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/codex"));
    let review_rl = data
        .get("code_review_rate_limit")
        .or_else(|| data.get("review_rate_limit"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/code_review"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/codex_review"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/review"))
        .or_else(|| {
            data.get("additional_rate_limits")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find(|e| {
                        let id = e
                            .get("limit_name")
                            .or_else(|| e.get("metered_feature"))
                            .or_else(|| e.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        id.contains("review")
                    })
                })
        });
    let spark_rl = data
        .get("spark_rate_limit")
        .or_else(|| data.get("gpt_5_3_codex_spark_rate_limit"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/gpt-5.3-codex-spark"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/spark"))
        .or_else(|| {
            data.get("additional_rate_limits")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find(|e| {
                        let id = e
                            .get("limit_name")
                            .or_else(|| e.get("metered_feature"))
                            .or_else(|| e.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        id.contains("spark")
                    })
                })
        });
    let mut quotas = Map::new();
    append_codex_windows(&mut quotas, "", normal_rl);
    append_codex_windows(&mut quotas, "review", review_rl);
    append_codex_windows(&mut quotas, "spark", spark_rl);
    Ok(json!({ "quotas": Value::Object(quotas) }))
}

async fn send_claude_ping(
    state: &AppState,
    creds: &Credentials,
    cfg: &ProviderAutoPingConfig,
) -> Result<bool, String> {
    let Some(token) = creds.access_token_str() else {
        return Err("missing Claude access token".into());
    };
    let client = state.http.client_for(CLAUDE_PING_URL, Some(creds))?;
    let body = json!({
        "model": cfg.ping_model,
        "max_tokens": cfg.ping_max_tokens,
        "messages": [{ "role": "user", "content": cfg.ping_text }],
    });
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(CLAUDE_PING_URL)
            .header("Anthropic-Version", ANTHROPIC_API_VERSION)
            .header("Anthropic-Beta", CLAUDE_CLI_BETA)
            .header("Anthropic-Dangerous-Direct-Browser-Access", "true")
            .header(
                "User-Agent",
                format!("claude-cli/{CLAUDE_CLI_VERSION} (external, sdk-cli)"),
            )
            .header("X-App", "cli")
            .header("X-Stainless-Helper-Method", "stream")
            .header("X-Stainless-Retry-Count", "0")
            .header("X-Stainless-Runtime-Version", "v24.14.0")
            .header("X-Stainless-Package-Version", "0.80.0")
            .header("X-Stainless-Runtime", "node")
            .header("X-Stainless-Lang", "js")
            .header("X-Stainless-Arch", map_stainless_arch())
            .header("X-Stainless-Os", map_stainless_os())
            .header("X-Stainless-Timeout", "600")
            .header("Authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .json(&body)
            .send(),
    )
    .await
    .map_err(|_| "Claude ping timed out".to_string())?
    .map_err(|e| e.to_string())?;
    let ok = resp.status().is_success();
    let _ = resp.bytes().await;
    Ok(ok)
}

async fn send_codex_ping(
    state: &AppState,
    creds: &Credentials,
    cfg: &ProviderAutoPingConfig,
) -> Result<bool, String> {
    let mut body = Map::new();
    body.insert("model".into(), json!(cfg.ping_model));
    body.insert(
        "input".into(),
        json!([{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": cfg.ping_text }],
        }]),
    );
    if let Some(instr) = cfg.ping_instructions {
        body.insert("instructions".into(), json!(instr));
    }
    if let Some(effort) = cfg.ping_reasoning_effort {
        body.insert(
            "reasoning".into(),
            json!({ "effort": effort, "summary": "auto" }),
        );
    }
    body.insert("store".into(), json!(false));
    body.insert("stream".into(), json!(true));

    let executor = DefaultExecutor::new("codex");
    let exec_res = executor
        .execute(
            &state.http,
            &state.config,
            ExecuteRequest {
                model: cfg.ping_model,
                body: Value::Object(body),
                stream: true,
                credentials: creds,
                provider_overrides: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    if !exec_res.response.status().is_success() {
        return Ok(false);
    }
    // Codex only starts the 5h window after the streaming SSE response completes.
    let _ = tokio::time::timeout(Duration::from_secs(30), exec_res.response.bytes()).await;
    Ok(true)
}

async fn force_refresh_oauth_once(
    state: &AppState,
    provider: &str,
    creds: &mut Credentials,
) -> bool {
    let Some(cid) = creds.connection_id.clone() else {
        return false;
    };
    let lock = crate::executor::refresh_lock::connection_refresh_lock(&cid);
    let _guard = lock.lock().await;
    let exec = DefaultExecutor::new(provider);
    let Some(refreshed) = exec.refresh_credentials(&state.http, creds).await else {
        return false;
    };
    if !refreshed.has_credential_update() {
        return false;
    }
    if let Some(at) = &refreshed.access_token {
        creds.access_token = Some(at.clone());
    }
    if let Some(rt) = &refreshed.refresh_token {
        creds.refresh_token = Some(rt.clone());
    }
    if let Some(secs) = refreshed.expires_in {
        let exp = Utc::now() + chrono::Duration::seconds(secs);
        creds.expires_at = Some(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
    }
    let _ = persist_refreshed_credentials_to_db(&state.db, &cid, &refreshed).await;
    true
}

fn record_ping_failure(key: &str) {
    if let Ok(mut g) = AUTO_PING_CACHE.lock() {
        g.failure_cache
            .insert(key.to_string(), Utc::now().timestamp_millis());
    }
}

async fn ping_connection(
    state: &AppState,
    conn: Connection,
    cfg: &ProviderAutoPingConfig,
    schedule: Option<PingSchedule>,
    reactive: bool,
) {
    let key = format!("{}:{}", cfg.provider, conn.id);
    let now_before = Utc::now().timestamp_millis();

    let (cached_reset, in_failure_cooldown) = AUTO_PING_CACHE
        .lock()
        .map(|g| {
            let cr = g.reset_cache.get(&key).cloned();
            let cool = g.failure_cache.get(&key).is_some_and(|&failed_at| {
                now_before - failed_at < QUOTA_AUTOPING_FAILURE_COOLDOWN_MS
            });
            (cr, cool)
        })
        .unwrap_or((None, false));

    if schedule.is_none() && !cfg.ping_when_reset_at_slides {
        if let Some(cr_ms) = cached_reset.as_deref().and_then(parse_iso_ms) {
            if now_before < cr_ms - QUOTA_AUTOPING_REFRESH_AHEAD_MS {
                return;
            }
        }
    }
    if in_failure_cooldown {
        return;
    }

    let mut creds = Credentials::from_connection(&conn);
    hydrate_autoping_proxy(&state.db, &mut creds.provider_specific_data).await;

    let _ = check_and_refresh_token(&state.db, &state.http, cfg.provider, &mut creds).await;
    if creds.access_token_str().is_none() {
        record_ping_failure(&key);
        tracing::warn!(
            provider = cfg.provider,
            connection_id = %conn.id,
            "[AutoPing] missing access token after refresh"
        );
        return;
    }

    let usage_res = match cfg.provider {
        "claude" => fetch_claude_quota_usage(state, &creds).await,
        "codex" => fetch_codex_quota_usage(state, &creds).await,
        _ => return,
    };
    let usage = match usage_res {
        Ok(u) => u,
        Err(err) => {
            if err.contains("401")
                && creds.refresh_token.is_some()
                && force_refresh_oauth_once(state, cfg.provider, &mut creds).await
            {
                let retry = match cfg.provider {
                    "claude" => fetch_claude_quota_usage(state, &creds).await,
                    "codex" => fetch_codex_quota_usage(state, &creds).await,
                    _ => return,
                };
                match retry {
                    Ok(u) => u,
                    Err(e2) => {
                        record_ping_failure(&key);
                        tracing::warn!(
                            provider = cfg.provider,
                            connection_id = %conn.id,
                            error = %e2,
                            "[AutoPing] usage fetch failed after refresh"
                        );
                        return;
                    }
                }
            } else {
                record_ping_failure(&key);
                tracing::warn!(
                    provider = cfg.provider,
                    connection_id = %conn.id,
                    error = %err,
                    "[AutoPing] usage fetch failed"
                );
                return;
            }
        }
    };

    let empty_quotas = Map::new();
    let quotas = usage
        .get("quotas")
        .and_then(Value::as_object)
        .unwrap_or(&empty_quotas);
    let quota = quotas.get(cfg.quota_key);
    let orig_reset_at = quota
        .and_then(|q| q.get("resetAt"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut reset_at = orig_reset_at.clone();

    if let Some(ref ra) = reset_at {
        if let Ok(mut g) = AUTO_PING_CACHE.lock() {
            g.reset_cache.insert(key.clone(), ra.clone());
        }
    }

    if cfg.skip_when_blocking_quota_exhausted && has_exhausted_blocking_quota(quotas, cfg.quota_key)
    {
        return;
    }
    if is_quota_exhausted(quota) {
        return;
    }

    let now = Utc::now().timestamp_millis();
    let mut reset_key = reset_at.as_deref().map(normalize_reset_key);
    let due_slot = schedule
        .as_ref()
        .and_then(|s| get_due_ping_slot(s, now, SLOT_GRACE_MS));
    let slot_pending = due_slot
        .as_ref()
        .is_some_and(|s| conn.str_field("lastPingedSlotKey") != Some(s.key.as_str()));

    if slot_pending {
        if was_pinged_recently(&conn, cfg.min_ping_interval_ms, now) {
            return;
        }
    } else {
        if !reactive || reset_at.is_none() {
            return;
        }
        let last_pinged_reset_key = conn
            .str_field("lastPingedResetKey")
            .map(str::to_string)
            .or_else(|| conn.str_field("lastPingedResetAt").map(normalize_reset_key));

        if !cfg.ping_when_reset_at_slides {
            if let Some(ref cr) = cached_reset {
                let cr_key = normalize_reset_key(cr);
                if last_pinged_reset_key.as_deref() != Some(cr_key.as_str())
                    && should_ping_for_reset(cfg, Some(cr), cr, now)
                {
                    reset_at = Some(cr.clone());
                    reset_key = Some(cr_key);
                }
            }
        }

        let Some(ref ra) = reset_at else {
            return;
        };
        if !should_ping_for_reset(cfg, cached_reset.as_deref(), ra, now) {
            return;
        }
        if was_pinged_recently(&conn, cfg.min_ping_interval_ms, now) {
            return;
        }
        if last_pinged_reset_key.is_some() && last_pinged_reset_key == reset_key {
            return;
        }
    }

    let catching_up_reset = reset_at != orig_reset_at;
    if catching_up_reset {
        if let Some(ref ra) = reset_at {
            if let Ok(mut g) = AUTO_PING_CACHE.lock() {
                g.reset_cache.insert(key.clone(), ra.clone());
            }
        }
    }

    let ping_res = match cfg.provider {
        "claude" => send_claude_ping(state, &creds, cfg).await,
        "codex" => send_codex_ping(state, &creds, cfg).await,
        _ => return,
    };

    let reason_label = if slot_pending {
        format!(
            "slot {}",
            due_slot.as_ref().map(|s| s.key.as_str()).unwrap_or("")
        )
    } else {
        format!("reset {}", reset_at.as_deref().unwrap_or(""))
    };

    match ping_res {
        Ok(true) => {}
        Ok(false) => {
            record_ping_failure(&key);
            tracing::warn!(
                provider = cfg.provider,
                connection_id = %conn.id,
                reason = %reason_label,
                "[AutoPing] ping returned non-2xx"
            );
            return;
        }
        Err(err) => {
            record_ping_failure(&key);
            tracing::warn!(
                provider = cfg.provider,
                connection_id = %conn.id,
                reason = %reason_label,
                error = %err,
                "[AutoPing] ping request failed"
            );
            return;
        }
    }

    if let Ok(mut g) = AUTO_PING_CACHE.lock() {
        if catching_up_reset {
            if let Some(orig) = orig_reset_at {
                g.reset_cache.insert(key.clone(), orig);
            }
        }
        g.failure_cache.remove(&key);
    }

    let pinged_at = now_iso();
    let mut patch = Map::new();
    if let Some(ref ra) = reset_at {
        patch.insert("lastPingedResetAt".into(), json!(ra));
        if let Some(ref rk) = reset_key {
            patch.insert("lastPingedResetKey".into(), json!(rk));
        }
    }
    if slot_pending {
        if let Some(ref slot) = due_slot {
            patch.insert("lastPingedSlotKey".into(), json!(slot.key));
        }
    }
    patch.insert("lastPingAt".into(), json!(pinged_at));
    patch.insert("updatedAt".into(), json!(pinged_at));
    let _ = state.db.update_provider_connection(&conn.id, patch).await;
    tracing::info!(
        provider = cfg.provider,
        connection_id = %conn.id,
        reason = %reason_label,
        "[AutoPing] ping sent"
    );
}

struct TickRunningGuard;

impl Drop for TickRunningGuard {
    fn drop(&mut self) {
        AUTO_PING_TICK_RUNNING.store(false, Ordering::Release);
    }
}

/// Run a single tick of the quota auto-ping scheduler (`runQuotaAutoPingTick`).
pub async fn run_quota_auto_ping_tick(state: &AppState) {
    if AUTO_PING_TICK_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _guard = TickRunningGuard;

    let settings = match state.db.get_settings().await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(error = %err, "[AutoPing] failed to read settings");
            return;
        }
    };

    for cfg in AUTOPING_PROVIDERS {
        let section = settings.get(cfg.settings_key).and_then(Value::as_object);
        let enabled_map = section
            .and_then(|s| s.get("connections"))
            .and_then(Value::as_object);
        let schedule_map = section
            .and_then(|s| s.get("schedules"))
            .and_then(Value::as_object);
        let has_enabled = enabled_map.is_some_and(|m| !m.is_empty());
        let has_schedules = schedule_map.is_some_and(|m| !m.is_empty());
        if !has_enabled && !has_schedules {
            continue;
        }

        let conns = match state
            .db
            .get_provider_connections(ConnectionFilter {
                provider: Some(cfg.provider.to_string()),
                is_active: Some(true),
            })
            .await
        {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(
                    provider = cfg.provider,
                    error = %err,
                    "[AutoPing] failed to list connections"
                );
                continue;
            }
        };

        for conn in conns {
            if conn.auth_type != "oauth" {
                continue;
            }
            let reactive = enabled_map
                .and_then(|m| m.get(&conn.id))
                .is_some_and(|v| *v == Value::Bool(true));
            let schedule = schedule_map
                .and_then(|m| m.get(&conn.id))
                .and_then(|v| normalize_ping_schedule(Some(v)));
            if !reactive && schedule.is_none() {
                continue;
            }
            ping_connection(state, conn, cfg, schedule, reactive).await;
        }
    }
}

/// Start the quota auto-ping background scheduler if not already running.
pub fn start_quota_auto_ping(state: AppState) {
    if AUTO_PING_SCHEDULER_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    tracing::info!("[AutoPing] scheduler started");
    let stop = Arc::clone(&AUTO_PING_STOP_NOTIFY);
    let handle = tokio::spawn(async move {
        loop {
            run_quota_auto_ping_tick(&state).await;
            tokio::select! {
                _ = state.shutdown_notify.notified() => break,
                _ = stop.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(QUOTA_AUTOPING_TICK_INTERVAL_MS)) => {}
            }
        }
        AUTO_PING_SCHEDULER_ACTIVE.store(false, Ordering::Release);
        tracing::info!("[AutoPing] scheduler stopped");
    });
    if let Ok(mut guard) = AUTO_PING_HANDLE.lock() {
        *guard = Some(handle);
    }
}

/// Stop the quota auto-ping scheduler if active.
pub async fn stop_quota_auto_ping() {
    AUTO_PING_STOP_NOTIFY.notify_waiters();
    let handle = AUTO_PING_HANDLE.lock().ok().and_then(|mut g| g.take());
    if let Some(h) = handle {
        if tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .is_err()
        {
            tracing::debug!("[AutoPing] timed out waiting for scheduler shutdown");
        }
    }
    AUTO_PING_SCHEDULER_ACTIVE.store(false, Ordering::Release);
}

/// Re-read settings and start or stop the quota auto-ping scheduler accordingly.
/// Called whenever `claudeAutoPing` or `codexAutoPing` changes in `/api/settings`.
pub async fn reconfigure_quota_auto_ping(state: AppState) {
    match state.db.get_settings().await {
        Ok(settings) => {
            if has_quota_auto_ping_enabled(&settings) {
                start_quota_auto_ping(state);
            } else {
                stop_quota_auto_ping().await;
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "[AutoPing] failed to reconfigure from settings");
        }
    }
}

// ── Startup & Shutdown Orchestration (`instrumentation.js` + `initializeApp.js`) ─

/// Initialize runtime catalog/custom-caps caches immediately, schedule daily catalog sync,
/// and spawn deferred heavy startup (DB cleanup, tunnels, MITM, quota auto-ping) after 3s.
pub async fn start_background_lifecycle(state: AppState) {
    // 1. Load model-catalog.json and custom model capabilities synchronously before first request
    crate::catalog::init_catalog(&state.config.data_dir);
    crate::catalog::refresh_custom_caps_from_db(&state.db).await;

    // 2. Schedule daily models.dev catalog sync (60s startup delay -> 24h interval / 30m retry)
    crate::catalog::start_model_catalog_sync(state.clone());

    // 2b. Per-provider live catalog sync (6h cache, reference `startProviderModelSync`)
    crate::catalog_providers::start_provider_catalog_sync(state.clone());

    // 3. Deferred heavy startup (3s delay matching STARTUP_DEFER_MS = 3000)
    let stop = Arc::clone(&LIFECYCLE_STOP_NOTIFY);
    let handle = tokio::spawn(async move {
        tokio::select! {
            _ = state.shutdown_notify.notified() => return,
            _ = stop.notified() => return,
            _ = tokio::time::sleep(Duration::from_millis(STARTUP_DEFER_MS)) => {}
        }

        // 3a. Clean up legacy null optional fields / empty providerSpecificData on connections
        match state.db.cleanup_provider_connections().await {
            Ok(cleaned) if cleaned > 0 => {
                tracing::info!(cleaned, "[InitApp] pruned stale connection fields");
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "[InitApp] connection cleanup failed");
            }
        }

        // 3b. Read settings & auto-resume tunnels + watchdog
        let settings = state.db.get_settings().await.unwrap_or_default();
        crate::server::api::aux_services::auto_resume_tunnels_and_start_watchdog(state.clone())
            .await;

        // 3c. Auto-start MITM proxy & restore saved DNS entries if enabled
        crate::server::api::cli_tools::mitm::auto_start_mitm_if_enabled(&state).await;
        // 3d. Start quota auto-ping scheduler if any account or schedule opted in
        if has_quota_auto_ping_enabled(&settings) {
            start_quota_auto_ping(state.clone());
        }
    });
    if let Ok(mut guard) = DEFERRED_STARTUP_HANDLE.lock() {
        *guard = Some(handle);
    }
}

/// Gracefully cancel and await all background lifecycle tasks before child teardown.
pub async fn stop_background_lifecycle() {
    LIFECYCLE_STOP_NOTIFY.notify_waiters();
    stop_quota_auto_ping().await;
    crate::catalog::stop_model_catalog_sync().await;
    let handle = DEFERRED_STARTUP_HANDLE
        .lock()
        .ok()
        .and_then(|mut g| g.take());
    if let Some(h) = handle {
        if tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .is_err()
        {
            tracing::debug!("[InitApp] timed out waiting for deferred startup task");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::settings::merge_with_defaults;
    use serde_json::json;

    #[test]
    fn normalize_ping_schedule_defaults_clamps_and_validates() {
        assert!(normalize_ping_schedule(None).is_none());
        assert!(normalize_ping_schedule(Some(&json!({ "enabled": false }))).is_none());
        assert!(normalize_ping_schedule(Some(&json!({}))).is_none());

        // Minimal enabled schedule gets all defaults
        let def = normalize_ping_schedule(Some(&json!({ "enabled": true }))).unwrap();
        assert_eq!(def.anchor, "09:30");
        assert_eq!(def.window_hours, 5.0);
        assert_eq!(def.slots_per_day, 3);
        assert!(is_valid_timezone(&def.timezone));

        // Anchor normalization + clamping + invalid timezone fallback
        let custom = normalize_ping_schedule(Some(&json!({
            "enabled": true,
            "anchor": "7:05",
            "timezone": "Asia/Ho_Chi_Minh",
            "windowHours": 5,
            "slotsPerDay": 99
        })))
        .unwrap();
        assert_eq!(custom.anchor, "07:05");
        assert_eq!(custom.timezone, "Asia/Ho_Chi_Minh");
        assert_eq!(custom.window_hours, 5.0);
        assert_eq!(custom.slots_per_day, 4); // floor(24 / 5) = 4

        let clamped = normalize_ping_schedule(Some(&json!({
            "enabled": true,
            "anchor": "25:99",
            "timezone": "Not/A_Real_Zone",
            "windowHours": 0.1,
            "slotsPerDay": 0
        })))
        .unwrap();
        assert_eq!(clamped.anchor, "09:30");
        assert_ne!(clamped.timezone, "Not/A_Real_Zone");
        assert_eq!(clamped.window_hours, 0.5);
        assert_eq!(clamped.slots_per_day, 1);

        assert_eq!(
            get_schedule_slot_labels(&PingSchedule {
                enabled: true,
                anchor: "09:30".into(),
                timezone: "UTC".into(),
                window_hours: 5.0,
                slots_per_day: 3,
            }),
            vec!["09:30", "14:30", "19:30"]
        );
    }

    #[test]
    fn get_due_ping_slot_handles_grace_window_timezone_and_dst() {
        // UTC+7 (Asia/Ho_Chi_Minh): 09:30 local == 02:30 UTC
        let sched = normalize_ping_schedule(Some(&json!({
            "enabled": true,
            "anchor": "09:30",
            "timezone": "Asia/Ho_Chi_Minh",
            "windowHours": 5,
            "slotsPerDay": 3
        })))
        .unwrap();

        // 02:29 UTC (09:29 local) -> not yet due
        let before = utc_epoch_ms(2026, 6, 15, 2, 29).unwrap();
        assert!(get_due_ping_slot(&sched, before, SLOT_GRACE_MS).is_none());

        // 02:30 UTC (09:30 local) -> slot #0 due
        let exact = utc_epoch_ms(2026, 6, 15, 2, 30).unwrap();
        let due0 = get_due_ping_slot(&sched, exact, SLOT_GRACE_MS).unwrap();
        assert_eq!(due0.key, "2026-06-15#0");
        assert_eq!(due0.index, 0);
        assert_eq!(due0.at, exact);

        // 02:59 UTC (29m past slot #0) -> still within 30m grace window
        let inside_grace = utc_epoch_ms(2026, 6, 15, 2, 59).unwrap();
        assert_eq!(
            get_due_ping_slot(&sched, inside_grace, SLOT_GRACE_MS)
                .unwrap()
                .key,
            "2026-06-15#0"
        );

        // 03:01 UTC (31m past slot #0) -> stale, ignored
        let stale = utc_epoch_ms(2026, 6, 15, 3, 1).unwrap();
        assert!(get_due_ping_slot(&sched, stale, SLOT_GRACE_MS).is_none());

        // 07:35 UTC (14:35 local) -> slot #1 due
        let slot1 = utc_epoch_ms(2026, 6, 15, 7, 35).unwrap();
        assert_eq!(
            get_due_ping_slot(&sched, slot1, SLOT_GRACE_MS).unwrap().key,
            "2026-06-15#1"
        );

        // Overnight crossing in UTC+7: 23:00 anchor (16:00 UTC) + 5h = 21:00 UTC (04:00 next day local)
        let overnight = normalize_ping_schedule(Some(&json!({
            "enabled": true,
            "anchor": "23:00",
            "timezone": "Asia/Ho_Chi_Minh",
            "windowHours": 5,
            "slotsPerDay": 2
        })))
        .unwrap();
        let next_day_early = utc_epoch_ms(2026, 6, 15, 21, 5).unwrap();
        let due_overnight = get_due_ping_slot(&overnight, next_day_early, SLOT_GRACE_MS).unwrap();
        assert_eq!(due_overnight.key, "2026-06-15#1");

        // DST awareness: America/New_York winter (EST = UTC-5) vs summer (EDT = UTC-4)
        let ny = normalize_ping_schedule(Some(&json!({
            "enabled": true,
            "anchor": "09:30",
            "timezone": "America/New_York",
            "windowHours": 5,
            "slotsPerDay": 2
        })))
        .unwrap();
        // Winter: 2026-01-15 09:30 EST == 14:30 UTC
        let ny_winter = utc_epoch_ms(2026, 1, 15, 14, 35).unwrap();
        assert_eq!(
            get_due_ping_slot(&ny, ny_winter, SLOT_GRACE_MS)
                .unwrap()
                .key,
            "2026-01-15#0"
        );
        // Summer: 2026-07-15 09:30 EDT == 13:30 UTC
        let ny_summer = utc_epoch_ms(2026, 7, 15, 13, 35).unwrap();
        assert_eq!(
            get_due_ping_slot(&ny, ny_summer, SLOT_GRACE_MS)
                .unwrap()
                .key,
            "2026-07-15#0"
        );
    }

    #[test]
    fn has_quota_auto_ping_enabled_checks_connections_and_schedules() {
        let empty = Settings::default();
        assert!(!has_quota_auto_ping_enabled(&empty));

        // Disabled entries stay false
        let disabled = merge_with_defaults(
            json!({
                "claudeAutoPing": {
                    "connections": { "c1": false },
                    "schedules": { "c1": { "enabled": false, "anchor": "09:30" } }
                },
                "codexAutoPing": {
                    "connections": {},
                    "schedules": {}
                }
            })
            .as_object()
            .unwrap(),
        );
        assert!(!has_quota_auto_ping_enabled(&disabled));

        // Reactive opt-in on claude enables scheduler
        let claude_reactive = merge_with_defaults(
            json!({
                "claudeAutoPing": { "connections": { "c1": true } }
            })
            .as_object()
            .unwrap(),
        );
        assert!(has_quota_auto_ping_enabled(&claude_reactive));

        // Schedule-only opt-in on codex enables scheduler even without reactive connection
        let codex_sched = merge_with_defaults(
            json!({
                "codexAutoPing": {
                    "connections": { "cx1": false },
                    "schedules": { "cx1": { "enabled": true, "anchor": "08:00" } }
                }
            })
            .as_object()
            .unwrap(),
        );
        assert!(has_quota_auto_ping_enabled(&codex_sched));
    }

    #[test]
    fn quota_exhaustion_and_reset_helpers_match_reference() {
        assert!(!is_quota_exhausted(None));
        assert!(!is_quota_exhausted(Some(
            &json!({ "unlimited": true, "remaining": 0 })
        )));
        assert!(is_quota_exhausted(Some(&json!({ "remaining": 0 }))));
        assert!(!is_quota_exhausted(Some(&json!({ "remaining": 15 }))));
        assert!(is_quota_exhausted(Some(
            &json!({ "used": 100, "total": 100 })
        )));

        let quotas = json!({
            "session": { "remaining": 80 },
            "weekly": { "remaining": 0 }
        });
        assert!(has_exhausted_blocking_quota(
            quotas.as_object().unwrap(),
            "session"
        ));

        let non_blocking = json!({
            "session": { "remaining": 0 },
            "spark_session": { "remaining": 0 },
            "weekly": { "remaining": 50 }
        });
        assert!(!has_exhausted_blocking_quota(
            non_blocking.as_object().unwrap(),
            "session"
        ));

        assert_eq!(
            normalize_reset_key("2026-06-15T12:34:56.789Z"),
            "2026-06-15T12:34:00.000Z"
        );

        // Claude reactive reset trigger (within 5s lead window)
        let claude_cfg = &AUTOPING_PROVIDERS[0];
        let reset_ts = "2026-06-15T12:00:00.000Z";
        let reset_ms = parse_iso_ms(reset_ts).unwrap();
        assert!(!should_ping_for_reset(
            claude_cfg,
            None,
            reset_ts,
            reset_ms - 10_000
        ));
        assert!(should_ping_for_reset(
            claude_cfg,
            None,
            reset_ts,
            reset_ms - 5_000
        ));
        assert!(should_ping_for_reset(
            claude_cfg,
            None,
            reset_ts,
            reset_ms + 1_000
        ));

        // Codex sliding resetAt trigger (drift >= 30s)
        let codex_cfg = &AUTOPING_PROVIDERS[1];
        let prev = "2026-06-15T12:00:00.000Z";
        let small_drift = "2026-06-15T12:00:15.000Z";
        let big_drift = "2026-06-15T12:00:45.000Z";
        assert!(!should_ping_for_reset(codex_cfg, None, big_drift, reset_ms));
        assert!(!should_ping_for_reset(
            codex_cfg,
            Some(prev),
            small_drift,
            reset_ms
        ));
        assert!(should_ping_for_reset(
            codex_cfg,
            Some(prev),
            big_drift,
            reset_ms
        ));
    }
}

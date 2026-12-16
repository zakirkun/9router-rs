//! In-memory progressive login rate limiter
//! (reference: `src/lib/auth/loginLimiter.js`).

use std::collections::HashMap;
use std::sync::Mutex;

const MAX_FAILS_BEFORE_LOCK: u32 = 5;
const LOCK_STEPS_MS: &[i64] = &[30_000, 120_000, 600_000, 1_800_000]; // 30s, 2m, 10m, 30m
const FAIL_WINDOW_MS: i64 = 60 * 60 * 1000; // 1h since last fail -> auto reset

#[derive(Debug, Clone, Default)]
struct Entry {
    fails: u32,
    lock_until_ms: i64,
    lock_level: usize,
    last_fail_ms: i64,
}

/// Progressive lockout per client IP (`attempts` map).
#[derive(Debug, Default)]
pub struct LoginLimiter {
    attempts: Mutex<HashMap<String, Entry>>,
}

/// Lockout status (`checkLock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockStatus {
    pub locked: bool,
    pub retry_after_secs: i64,
}

impl LoginLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    /// `checkLock(ip)`.
    pub fn check_lock(&self, ip: &str) -> LockStatus {
        self.check_lock_at(ip, Self::now_ms())
    }

    pub fn check_lock_at(&self, ip: &str, now: i64) -> LockStatus {
        let Ok(mut map) = self.attempts.lock() else {
            return LockStatus {
                locked: false,
                retry_after_secs: 0,
            };
        };
        if let Some(e) = map.get(ip) {
            if e.last_fail_ms > 0
                && now - e.last_fail_ms > FAIL_WINDOW_MS
                && (e.lock_until_ms == 0 || now >= e.lock_until_ms)
            {
                map.remove(ip);
                return LockStatus {
                    locked: false,
                    retry_after_secs: 0,
                };
            }
            if e.lock_until_ms > now {
                let remaining = e.lock_until_ms - now;
                return LockStatus {
                    locked: true,
                    retry_after_secs: (remaining + 999) / 1000,
                };
            }
        }
        LockStatus {
            locked: false,
            retry_after_secs: 0,
        }
    }

    /// `recordFail(ip)` → `remainingBeforeLock`.
    pub fn record_fail(&self, ip: &str) -> u32 {
        self.record_fail_at(ip, Self::now_ms())
    }

    pub fn record_fail_at(&self, ip: &str, now: i64) -> u32 {
        let Ok(mut map) = self.attempts.lock() else {
            return MAX_FAILS_BEFORE_LOCK;
        };
        if let Some(e) = map.get(ip) {
            if e.last_fail_ms > 0
                && now - e.last_fail_ms > FAIL_WINDOW_MS
                && (e.lock_until_ms == 0 || now >= e.lock_until_ms)
            {
                map.remove(ip);
            }
        }
        let e = map.entry(ip.to_string()).or_default();
        e.fails += 1;
        e.last_fail_ms = now;
        if e.fails >= MAX_FAILS_BEFORE_LOCK {
            let step = LOCK_STEPS_MS[e.lock_level.min(LOCK_STEPS_MS.len() - 1)];
            e.lock_until_ms = now + step;
            e.lock_level += 1;
            e.fails = 0;
        }
        MAX_FAILS_BEFORE_LOCK.saturating_sub(e.fails)
    }

    /// `recordSuccess(ip)`.
    pub fn record_success(&self, ip: &str) {
        if let Ok(mut map) = self.attempts.lock() {
            map.remove(ip);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progressive_lockout() {
        let lim = LoginLimiter::new();
        let t0 = 1_000_000;
        for i in 1..5 {
            assert_eq!(lim.record_fail_at("1.2.3.4", t0), 5 - i);
            assert!(!lim.check_lock_at("1.2.3.4", t0).locked);
        }
        // 5th fail locks for 30s.
        lim.record_fail_at("1.2.3.4", t0);
        let st = lim.check_lock_at("1.2.3.4", t0 + 1_000);
        assert!(st.locked);
        assert_eq!(st.retry_after_secs, 29);

        // Unlocked after 30s; next 5 fails lock for 2m.
        let t1 = t0 + 31_000;
        assert!(!lim.check_lock_at("1.2.3.4", t1).locked);
        for _ in 0..5 {
            lim.record_fail_at("1.2.3.4", t1);
        }
        assert_eq!(lim.check_lock_at("1.2.3.4", t1).retry_after_secs, 120);

        lim.record_success("1.2.3.4");
        assert!(!lim.check_lock_at("1.2.3.4", t1).locked);
    }
}

//! Authentication, API keys, machine identity, JWT dashboard sessions and login rate limiting
//! (reference: `src/shared/utils/{apiKey,machineId,keyAccess,keyLimits}.js`,
//! `src/lib/auth/{dashboardSession,loginLimiter,trustedPeer}.js`).

pub mod api_key;
pub mod background_refresh;
pub mod limiter;
pub mod machine_id;
pub mod session;

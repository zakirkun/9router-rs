//! Model resolution, error classification/backoff, credential selection, combo routing and per-key access control
//! (reference: `open-sse/services/{model,accountFallback,combo}.js`, `src/sse/services/{model,auth,keyAccess}.js`).

pub mod capacity_adapter;
pub mod combo;
pub mod credentials;
pub mod fallback;
pub mod key_access;
pub mod model;
pub mod quota_guard;

//! Shared application state passed to all Axum handlers and middleware.

use crate::auth::limiter::LoginLimiter;
use crate::auth::machine_id::MachineIdentity;
use crate::config::RuntimeConfig;
use crate::db::Db;
use crate::executor::HttpClients;
use crate::routing::combo::ComboRotationState;
use crate::routing::credentials::CredentialSelector;
use crate::telemetry::LiveEventHub;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};

/// Shared, cheaply-cloneable server state.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RuntimeConfig>,
    pub db: Db,
    pub http: HttpClients,
    pub machine: Arc<MachineIdentity>,
    pub login_limiter: Arc<LoginLimiter>,
    pub credentials: Arc<CredentialSelector>,
    pub combo_rotation: Arc<ComboRotationState>,
    pub live_events: Arc<LiveEventHub>,
    pub shutdown_notify: Arc<Notify>,
    pub restart_after_update: Arc<Mutex<Option<PathBuf>>>,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

impl AppState {
    /// Construct production application state from loaded components.
    pub fn new(config: RuntimeConfig, db: Db, http: HttpClients, machine: MachineIdentity) -> Self {
        Self {
            config: Arc::new(config),
            db,
            http,
            machine: Arc::new(machine),
            login_limiter: Arc::new(LoginLimiter::new()),
            credentials: Arc::new(CredentialSelector::new()),
            combo_rotation: Arc::new(ComboRotationState::new()),
            live_events: Arc::new(LiveEventHub::new()),
            shutdown_notify: Arc::new(Notify::new()),
            restart_after_update: Arc::default(),
            started_at: chrono::Utc::now(),
        }
    }
}

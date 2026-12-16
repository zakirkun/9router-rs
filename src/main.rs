//! Thin binary entrypoint: CLI → RuntimeConfig → Telemetry → SQLite → Axum server
//! with graceful shutdown on SIGINT / SIGTERM (Ctrl-C on Windows).

use anyhow::Context;
use clap::Parser;
use ninerouter::auth::machine_id::MachineIdentity;
use ninerouter::cli::Cli;
use ninerouter::config::RuntimeConfig;
use ninerouter::db::Db;
use ninerouter::executor::HttpClients;
use ninerouter::server::build_router;
use ninerouter::state::AppState;
use ninerouter::telemetry;
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cfg = RuntimeConfig::from_cli(&cli).context("failed to load runtime configuration")?;
    telemetry::init_tracing(&cfg.log_level, cfg.log_json);

    let db = Db::open(&cfg.data_dir)
        .with_context(|| format!("failed to open SQLite database in {:?}", cfg.data_dir))?;
    let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt)
        .context("failed to initialize machine identity")?;
    let http = HttpClients::from_config(&cfg).context("failed to initialize HTTP clients")?;

    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("failed to bind TCP listener on {bind_addr}"))?;
    let local_addr = listener.local_addr()?;

    let state = AppState::new(cfg, db, http, machine);
    let app = build_router(state);

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        address = %local_addr,
        "9Router gateway listening"
    );

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("HTTP server exited with error")?;

    tracing::info!("9Router gateway shut down cleanly");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received, draining connections");
}

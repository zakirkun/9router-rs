//! Thin binary entrypoint: CLI subcommands OR RuntimeConfig → Telemetry → SQLite → Axum server
//! with `<dataDir>/launcher.pid` lifecycle file, LAN exposure warning, and graceful shutdown
//! on SIGINT / SIGTERM (Ctrl-C on Windows).

use anyhow::Context;
use clap::Parser;
use ninerouter::auth::machine_id::MachineIdentity;
use ninerouter::cli::{Cli, Command, XaiCommand};
use ninerouter::config::RuntimeConfig;
use ninerouter::db::Db;
use ninerouter::executor::HttpClients;
use ninerouter::server::api::cli_tools::{apply_cli_tool_config, inspect_cli_tool, ALL_CLI_TOOLS};
use ninerouter::server::build_router;
use ninerouter::state::AppState;
use ninerouter::telemetry;
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if let Some(cmd) = cli.command {
        return run_subcommand(cmd).await;
    }

    let cfg = RuntimeConfig::from_cli(&cli).context("failed to load runtime configuration")?;
    telemetry::init_tracing(&cfg.log_level, cfg.log_json);

    let pid_file = cfg.data_dir.join("launcher.pid");
    let _ = std::fs::write(&pid_file, std::process::id().to_string());

    if cfg.host == "0.0.0.0" || cfg.host == "::" {
        tracing::warn!(
            host = %cfg.host,
            port = cfg.port,
            "binding on all network interfaces (LAN exposed); set -H 127.0.0.1 for local-only access"
        );
    }

    let db = Db::open(&cfg.data_dir)
        .with_context(|| format!("failed to open SQLite database in {:?}", cfg.data_dir))?;
    let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt)
        .context("failed to initialize machine identity")?;
    let http = HttpClients::from_config(&cfg).context("failed to initialize HTTP clients")?;
    if let Ok(settings) = db.get_settings().await {
        http.apply_settings_proxy(&settings);
    }

    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("failed to bind TCP listener on {bind_addr}"))?;
    let local_addr = listener.local_addr()?;

    let state = AppState::new(cfg, db, http, machine);
    let shutdown_notify = std::sync::Arc::clone(&state.shutdown_notify);
    let _bg_refresh =
        ninerouter::auth::background_refresh::spawn_background_token_refresh(state.clone());
    let app = build_router(state);

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        address = %local_addr,
        "9Router gateway listening"
    );

    let serve_res = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_notify))
    .await
    .context("HTTP server exited with error");

    let _ = std::fs::remove_file(&pid_file);
    serve_res?;
    tracing::info!("9Router gateway shut down cleanly");
    Ok(())
}

async fn run_subcommand(cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Connect {
            url,
            tools,
            api_key,
            model,
        } => {
            let targets: Vec<String> = if tools.is_empty() {
                vec!["claude".into(), "codex".into(), "opencode".into()]
            } else {
                tools
            };
            let mut results = Vec::new();
            for t in &targets {
                match apply_cli_tool_config(t, &url, api_key.as_deref(), model.as_deref()).await {
                    Ok(status) => results.push(status),
                    Err(e) => eprintln!("Failed to configure {t}: {e}"),
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "connected": results }))?
            );
            Ok(())
        }
        Command::Show { tools, json } => {
            let targets: Vec<&str> = if tools.is_empty() {
                ALL_CLI_TOOLS.to_vec()
            } else {
                tools.iter().map(String::as_str).collect()
            };
            let mut statuses = Vec::with_capacity(targets.len());
            for t in &targets {
                statuses.push(inspect_cli_tool(t).await);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else {
                for s in statuses {
                    let name = s.get("tool").and_then(|v| v.as_str()).unwrap_or("-");
                    let cfg = s
                        .get("configured")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let path = s.get("configPath").and_then(|v| v.as_str()).unwrap_or("");
                    println!(
                        "{:<14} {:<12} {}",
                        name,
                        if cfg { "configured" } else { "unconfigured" },
                        path
                    );
                }
            }
            Ok(())
        }
        Command::Xai {
            action:
                XaiCommand::Video {
                    prompt,
                    model,
                    url,
                    api_key,
                },
        } => {
            let endpoint = format!("{}/v1/videos/generations", url.trim_end_matches('/'));
            let client = reqwest::Client::new();
            let mut req = client
                .post(&endpoint)
                .json(&serde_json::json!({ "model": model, "prompt": prompt }));
            if let Some(k) = api_key.filter(|s| !s.is_empty()) {
                req = req.header("Authorization", format!("Bearer {k}"));
            }
            let resp = req
                .send()
                .await
                .with_context(|| format!("failed to contact {endpoint}"))?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            println!("{text}");
            if !status.is_success() {
                anyhow::bail!("video generation failed with HTTP {}", status.as_u16());
            }
            Ok(())
        }
    }
}

async fn shutdown_signal(api_notify: std::sync::Arc<tokio::sync::Notify>) {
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
        _ = api_notify.notified() => {},
    }
    tracing::info!("shutdown signal received, draining connections");
}

//! Thin binary entrypoint: CLI subcommands OR RuntimeConfig → Telemetry → previous-instance
//! takeover (`<dataDir>/launcher.pid`) → SQLite → Axum server with optional browser launch,
//! LAN exposure warning, and graceful shutdown on SIGINT / SIGTERM (Ctrl-C on Windows).

use anyhow::Context;
use clap::Parser;
use ninerouter::auth::machine_id::MachineIdentity;
use ninerouter::cli::{
    effective_log_level, open_browser_detached, remove_pid_record_if_owner, resolve_video_base_url,
    run_connect, run_show, run_xai_video, should_open_browser, stop_previous_instance,
    write_pid_record, Cli, Command, ConnectArgs, XaiCommand, XaiVideoArgs,
};
use ninerouter::config::RuntimeConfig;
use ninerouter::db::Db;
use ninerouter::executor::HttpClients;
use ninerouter::server::build_router;
use ninerouter::state::AppState;
use ninerouter::telemetry;
use std::net::SocketAddr;
use std::path::Path;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if let Some(cmd) = cli.command {
        return run_subcommand(cmd, cli.data_dir.as_deref()).await;
    }

    let cfg = RuntimeConfig::from_cli(&cli).context("failed to load runtime configuration")?;
    let effective_level = effective_log_level(&cli, &cfg.log_level);
    let log_file = cli.log.then(|| cfg.data_dir.join("server.log"));
    telemetry::init_tracing_with_log_file(&effective_level, cfg.log_json, log_file.as_deref());
    if let Some(ref path) = log_file {
        tracing::info!(log_file = %path.display(), "mirroring server logs to file");
    }

    let pid_file = cfg.data_dir.join("launcher.pid");
    let stopped_pids = stop_previous_instance(&pid_file, cfg.port).await;
    if !stopped_pids.is_empty() {
        tracing::info!(
            pids = ?stopped_pids,
            port = cfg.port,
            "stopped previous 9Router instance"
        );
    }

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
    let _ = write_pid_record(&pid_file, local_addr.port());

    let display_host = if cfg.host == "0.0.0.0" || cfg.host == "::" {
        "localhost".to_string()
    } else {
        cfg.host.clone()
    };
    let dashboard_url = format!("http://{display_host}:{}/dashboard", local_addr.port());

    let data_dir = cfg.data_dir.clone();
    let state = AppState::new(cfg, db, http, machine);
    let shutdown_notify = std::sync::Arc::clone(&state.shutdown_notify);
    let restart_after_update = std::sync::Arc::clone(&state.restart_after_update);
    let _bg_refresh =
        ninerouter::auth::background_refresh::spawn_background_token_refresh(state.clone());
    ninerouter::lifecycle::start_background_lifecycle(state.clone()).await;
    let app = build_router(state);

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        address = %local_addr,
        dashboard = %dashboard_url,
        "9Router gateway listening"
    );

    // Reference runs `checkForUpdate()` in parallel with the server boot and only surfaces
    // the result in the CLI menu; here it just logs, without blocking the listener.
    if !cli.skip_update && !ninerouter::update::checks_disabled() {
        tokio::spawn(async {
            if let Ok(client) = ninerouter::update::build_client() {
                if let Some(tag) =
                    ninerouter::update::check(&client, env!("CARGO_PKG_VERSION")).await
                {
                    tracing::warn!(
                        latest = %tag,
                        "a newer 9router.rs release is available; run `9router.rs update`"
                    );
                }
            }
        });
    }

    if should_open_browser(cli.no_browser, cli.tray) {
        open_browser_detached(&dashboard_url);
    }

    let serve_res = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_notify))
    .await
    .context("HTTP server exited with error");

    ninerouter::lifecycle::stop_background_lifecycle().await;
    ninerouter::server::api::mcp::kill_all_bridges().await;
    ninerouter::server::api::aux_services::shutdown_aux_children(&data_dir).await;
    ninerouter::server::api::cli_tools::mitm::stop_mitm_and_cleanup_dns(&data_dir).await;
    remove_pid_record_if_owner(&pid_file, std::process::id());
    serve_res?;
    if let Some(exe) = restart_after_update.lock().await.take() {
        ninerouter::update::relaunch(&exe).map_err(anyhow::Error::msg)?;
    }
    tracing::info!("9Router gateway shut down cleanly");
    Ok(())
}

async fn run_subcommand(cmd: Command, data_dir: Option<&Path>) -> anyhow::Result<()> {
    match cmd {
        Command::Connect {
            url_flag,
            positionals,
            tools,
            api_key,
            password,
            save,
            key_name,
            model,
            fable,
            opus,
            sonnet,
            haiku,
            print_env,
            reset,
            json,
        } => {
            run_connect(
                ConnectArgs {
                    url_flag,
                    positionals,
                    tools,
                    api_key,
                    password,
                    save,
                    key_name,
                    model,
                    fable,
                    opus,
                    sonnet,
                    haiku,
                    print_env,
                    reset,
                    json,
                },
                data_dir,
            )
            .await
        }
        Command::Show {
            tools,
            tools_flag,
            json,
        } => run_show(tools, tools_flag, json).await,
        Command::Xai {
            action:
                XaiCommand::Video {
                    prompt_flag,
                    prompt_pos,
                    output,
                    model,
                    duration,
                    aspect_ratio,
                    resolution,
                    image,
                    timeout,
                    poll_interval_ms,
                    url,
                    port,
                    host,
                    api_key,
                    json,
                },
        } => {
            let prompt = prompt_flag
                .or(prompt_pos)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("--prompt is required"))?;
            let base_url = resolve_video_base_url(url.as_deref(), &host, port);
            run_xai_video(XaiVideoArgs {
                prompt,
                output,
                model,
                duration,
                aspect_ratio,
                resolution,
                image,
                timeout_sec: timeout,
                poll_interval_ms,
                base_url,
                api_key,
                json,
            })
            .await
        }
        Command::Tui { url, host, port } => {
            ninerouter::cli_tui::run_tui(ninerouter::cli_tui::TuiArgs {
                url,
                host,
                port,
                data_dir: data_dir.map(Path::to_path_buf),
            })
            .await
        }
        Command::Update { force, json } => {
            let (installed, from, to) = ninerouter::update::run(force)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            let updated = installed.is_some();
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "updated": updated,
                        "from": from,
                        "to": to,
                    })
                );
            } else if updated {
                println!("Installed {} (was {})", to, from);
            } else {
                println!("Already up to date ({}), latest is {}", from, to);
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

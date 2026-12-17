//! Command-line argument & subcommand definition (reference: `cli/cli.js`).

use clap::{Parser, Subcommand};
use std::path::PathBuf;

/// ninerouter — local AI routing gateway with format translation, combo & account fallback.
#[derive(Debug, Clone, Parser)]
#[command(name = "ninerouter", version, about, disable_version_flag = true)]
pub struct Cli {
    /// Print version information (`-v` / `-V` / `--version`).
    #[arg(short = 'v', short_alias = 'V', long = "version", action = clap::ArgAction::Version)]
    pub version: Option<bool>,

    /// Port to listen on (default: 20128, env: PORT).
    #[arg(short = 'p', long, env = "PORT", default_value_t = 20128)]
    pub port: u16,

    /// Host/interface to bind (default: 0.0.0.0, env: HOSTNAME).
    #[arg(short = 'H', long, env = "HOSTNAME", default_value = "0.0.0.0")]
    pub host: String,

    /// Persistent data directory (env: DATA_DIR, default: ~/.9router or %APPDATA%\9router).
    #[arg(long, env = "DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Optional directory of static web UI assets to serve with SPA fallback.
    #[arg(long, env = "NINEROUTER_STATIC_DIR")]
    pub static_dir: Option<PathBuf>,

    /// Log level filter (env: LOG_LEVEL / RUST_LOG, default: info).
    #[arg(long, env = "LOG_LEVEL")]
    pub log_level: Option<String>,

    /// Emit structured JSON logs (env: LOG_JSON).
    #[arg(long, env = "LOG_JSON", default_value_t = false)]
    pub log_json: bool,

    /// Accepted for parity with `9router` CLI (no browser is opened automatically).
    #[arg(short = 'n', long, default_value_t = false)]
    pub no_browser: bool,

    /// Accepted for parity with `9router` CLI (logs are always printed to stderr).
    #[arg(short = 'l', long, default_value_t = false)]
    pub log: bool,

    /// Accepted for parity with `9router` CLI (auto-update is disabled in the Rust binary).
    #[arg(long, default_value_t = false)]
    pub skip_update: bool,

    /// Accepted for parity with `9router` CLI (tray UI is not embedded in headless mode).
    #[arg(short = 't', long, default_value_t = false)]
    pub tray: bool,

    /// Optional CLI utility subcommand (`connect`, `show`, `xai`).
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Configure local CLI tools (claude, codex, opencode, ...) to point at a 9Router URL.
    Connect {
        /// Target 9Router base URL (e.g. `http://localhost:20128/v1`).
        url: String,
        /// Tool(s) to configure (defaults to claude, codex, opencode).
        #[arg(long, value_delimiter = ',')]
        tools: Vec<String>,
        /// Optional API key to write into the tool configuration.
        #[arg(long)]
        api_key: Option<String>,
        /// Optional default model to write into the tool configuration.
        #[arg(long)]
        model: Option<String>,
    },
    /// Inspect local CLI tool configurations and whether they point to 9Router.
    Show {
        /// Specific tool name(s) to inspect (defaults to all supported CLI tools).
        tools: Vec<String>,
        /// Output machine-readable JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// xAI utilities (`ninerouter xai video ...`).
    Xai {
        #[command(subcommand)]
        action: XaiCommand,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum XaiCommand {
    /// Submit a video generation request to `/v1/videos/generations`.
    Video {
        /// Video generation prompt.
        prompt: String,
        /// Target video model (default: `xai/grok-imagine-video`).
        #[arg(long, default_value = "xai/grok-imagine-video")]
        model: String,
        /// Target 9Router gateway URL (default: `http://127.0.0.1:20128`).
        #[arg(long, default_value = "http://127.0.0.1:20128")]
        url: String,
        /// Optional 9Router API key.
        #[arg(long)]
        api_key: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_flags_and_subcommands() {
        let cli = Cli::try_parse_from(["ninerouter"]).unwrap();
        assert_eq!(cli.port, 20128);
        assert_eq!(cli.host, "0.0.0.0");
        assert!(cli.command.is_none());

        let cli = Cli::try_parse_from([
            "ninerouter",
            "-p",
            "8080",
            "-H",
            "127.0.0.1",
            "--no-browser",
            "--skip-update",
            "--log-json",
        ])
        .unwrap();
        assert_eq!(cli.port, 8080);
        assert_eq!(cli.host, "127.0.0.1");

        let show = Cli::try_parse_from(["ninerouter", "show", "--json", "claude"]).unwrap();
        assert!(matches!(
            show.command,
            Some(Command::Show { json: true, .. })
        ));

        let conn =
            Cli::try_parse_from(["ninerouter", "connect", "http://127.0.0.1:20128/v1"]).unwrap();
        assert!(matches!(conn.command, Some(Command::Connect { .. })));

        let vid =
            Cli::try_parse_from(["ninerouter", "xai", "video", "a sunset over ocean"]).unwrap();
        assert!(matches!(
            vid.command,
            Some(Command::Xai {
                action: XaiCommand::Video { .. }
            })
        ));
    }
}

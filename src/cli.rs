//! Command-line argument definition (reference: `cli/cli.js` + gateway flags).

use clap::Parser;
use std::path::PathBuf;

/// ninerouter — local AI routing gateway with format translation, combo & account fallback.
#[derive(Debug, Clone, Parser)]
#[command(name = "ninerouter", version, about)]
pub struct Cli {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_flags() {
        let cli = Cli::try_parse_from(["ninerouter"]).unwrap();
        assert_eq!(cli.port, 20128);
        assert_eq!(cli.host, "0.0.0.0");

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
        assert!(cli.no_browser);
        assert!(cli.skip_update);
        assert!(cli.log_json);
    }
}

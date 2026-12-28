//! ninerouter — Rust rewrite of the 9router AI routing gateway.
//!
//! The crate is organised as a library (all logic, testable in-process) plus a
//! thin binary (`src/main.rs`). See `MIGRATION_AUDIT.md` for the mapping from the
//! reference JavaScript implementation to these modules.
#![recursion_limit = "512"]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod auth;
pub mod catalog;
pub mod catalog_providers;
pub mod cli;
pub mod cli_tui;
pub mod config;
pub mod db;
pub mod error;
pub mod executor;
pub mod formats;
pub mod handlers;
pub mod lifecycle;
pub mod mitm;
pub mod pricing;
pub mod registry;
pub mod routing;
pub mod rtk;
pub mod secret;
pub mod server;
pub mod state;
pub mod stream;
pub mod telemetry;
pub mod translator;
pub mod types;
pub mod update;
pub mod usage;
pub mod util;

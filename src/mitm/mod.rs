//! Native Rust MITM HTTPS/HTTP2 TLS SNI proxy server, certificate manager,
//! `8.8.8.8` bypass DNS resolver, model alias configuration, and IDE handlers
//! (reference: `src/mitm/**`, `src/lib/mitmAliasCache.js`).

pub mod cert;
pub mod config;
pub mod dns;
pub mod handlers;
pub mod server;

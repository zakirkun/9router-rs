# AGENTS.md — Rust engineering standards for ninerouter

These rules apply to every change in this repository (human or agent).

## Workflow

* Reference first: before writing or changing a module, re-read the matching file(s) in
  `./_reference_9router` (see the mapping table in `MIGRATION_AUDIT.md` §4). Never guess
  field names, defaults, header rules, status codes or error payload shapes.
* Windows builds: run `. .\scripts\msvc-env.ps1` once per shell before `cargo` so the MSVC
  linker and Windows SDK are found (required inside sandboxes).
* Every milestone must pass, in order:
  1. `cargo fmt --all -- --check`
  2. `cargo check --all-targets`
  3. `cargo clippy --all-targets --all-features -- -D warnings`
  4. `cargo test --all-targets`
* Never suppress a lint to get green (`#[allow]` only with a written justification on the
  same line, and never for `unwrap_used`/`expect_used`/`panic` outside tests).
* Record design decisions and parity gaps in `MIGRATION_AUDIT.md` §8; tick milestones in
  `IMPLEMENTATION_PLAN.md`.

## Parity testing

* Translation behaviour is verified against the **unmodified reference JavaScript** via
  golden fixtures: add a case to `tests/golden/cases/<name>.json`, regenerate expectations with
  `node --no-warnings --import ./scripts/parity/register.mjs scripts/parity/gen_golden.mjs [filter]`,
  then `cargo test --test golden` (`GOLDEN_FILTER=<substring>` to narrow).
* Expected files are generated, never hand-edited.
* Name cases `req_<source>_to_<target>_<what>`, `resp_<upstream>_to_<client>_<what>`,
  `nonstream_<what>`.

## Code standards

### Strong domain typing
* `enum`/`struct`/newtypes for formats (`formats::Format`), provider transports
  (`registry::Transport`), credentials (`types::Credentials`), settings, DB rows.
* Match the JS wire contracts exactly with serde attributes (`rename_all = "camelCase"`,
  `rename`, `flatten` for pass-through keys). `serde_json` uses `preserve_order`, so key order
  of emitted JSON follows insertion order exactly like JavaScript objects — build objects in
  the same key order as the reference.
* Protocol payloads that are pass-through by nature (request/response bodies being
  translated) are `serde_json::Value`; everything the gateway *interprets* is typed.

### Errors
* Domain errors use `thiserror` enums and are propagated with `Result<T, E>`.
* `anyhow` only in top-level startup wiring (`main.rs`, server bootstrap).
* No `.unwrap()`, `.expect()`, `todo!()`, `unimplemented!()`, `panic!()` or slice indexing
  that can panic in runtime request, networking or parsing paths. Tests may use them.
* Client-facing error bodies go through `error::build_error_body` so status → `type`/`code`
  mapping matches `open-sse/config/errorConfig.js`.

### Async & concurrency
* Never hold a `std::sync::Mutex`/`RwLock` guard across `.await`. Blocking SQLite work runs
  inside `tokio::task::spawn_blocking`; async coordination uses `tokio::sync` primitives.
* Prefer atomics, `ArcSwap`, `DashMap`-free sharded `std::sync::Mutex` used only for short
  synchronous critical sections, or bounded `tokio::sync::mpsc`/`watch` channels.
* Every upstream call has a connect/header timeout (`FETCH_CONNECT_TIMEOUT_MS`), streams have
  a stall watchdog (`STREAM_STALL_TIMEOUT_MS`), client disconnects cancel upstream work, and
  the server shuts down gracefully on SIGINT/SIGTERM (Ctrl-C on Windows).

### Streaming & efficiency
* Stream bodies end-to-end (`reqwest` byte stream → SSE line splitter → translator →
  `axum::body::Body::from_stream`). Buffer only when translation needs whole events/lines.
* Avoid needless `.clone()` on hot paths; move `Value`s through the pipeline.

### Security & observability
* Secrets are `secret::Secret` (redacted `Debug`/`Display`); never log raw API keys, tokens,
  cookies or `Authorization` headers — use `Secret::masked()`.
* Structured `tracing` spans carry `request_id`, `provider`, `model`, `connection`, latency and
  error cause. Log levels via `RUST_LOG` / `--log-level`.
* Preserve the reference's security behaviour: socket-derived client IP, forwarding headers
  trusted only from a loopback proxy, deny-by-default `/api/*`, local-only routes, login lockout,
  default-password remote lockout, SSRF-safe handling of user-supplied URLs.

## Layout

```
src/
  main.rs            thin binary: CLI → config → server
  lib.rs             module tree
  cli.rs config.rs   flags/env/defaults → RuntimeConfig
  error.rs           AppError + OpenAI-compatible error envelopes
  secret.rs types.rs formats.rs
  registry/          embedded provider registry, model tables, capabilities
  translator/        pipeline, schema, concerns, formats, request/*, response/*
  executor/          upstream HTTP execution (default executor, auth, retries, refresh)
  stream/            SSE parsing/transform, usage extraction, stall watchdog
  routing/           model resolution, fallback rules, credential selection, combos
  handlers/          chat entry, chat core, non-stream, models, count_tokens, embeddings
  db/                SQLite (reference-compatible schema) + repositories
  auth/              API keys, machine id, dashboard JWT sessions, login limiter
  server/            axum router, rewrites, guard middleware, management API, static UI
  usage.rs telemetry.rs state.rs util.rs
```

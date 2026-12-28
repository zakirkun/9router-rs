# AGENTS.md — Rust engineering standards for ninerouter

Single-binary Rust rewrite of `decolua/9router` (JavaScript): AI routing gateway with
cross-format translation, combos and account fallback. Behavioral parity with the reference is
the whole point of the project.

## Workflow

* Reference first: before writing or changing a module, re-read the matching file(s) in
  `./_reference_9router` (mapping table: `MIGRATION_AUDIT.md` §4). Never guess field names,
  defaults, header rules, status codes, JSON key order or error payload shapes.
  **The reference checkout is gitignored and absent from a fresh clone** — clone
  `decolua/9router` to `./_reference_9router` (the only path `scripts/export_registry.mjs`
  accepts; `gen_golden.mjs` also honors `NINEROUTER_REFERENCE_DIR`). Without it, `cargo test
  --all-targets` still passes: `tests/golden/expected/` is committed, and `tests/assets.rs`
  only diffs the reference `public/` tree when it exists.
* Windows builds: `. .\scripts\msvc-env.ps1` once per shell before `cargo` (the MSVC linker and
  Windows SDK are not auto-discovered inside sandboxes). PowerShell treats cargo's stderr as
  failure — use `cmd /c "cargo test --test golden 2>&1"`. Transient `EPERM`/"failed to remove
  file" in sandboxes: just re-run.
* Every milestone must pass, in order (CI uses `--locked`):
  1. `cargo fmt --all -- --check`
  2. `cargo check --all-targets`
  3. `cargo clippy --all-targets --all-features -- -D warnings`
  4. `cargo test --all-targets`
* Record design decisions and parity gaps in `MIGRATION_AUDIT.md` §8; tick milestones in
  `IMPLEMENTATION_PLAN.md`. Bump the version in **both** `Cargo.toml` and `web/package.json`.

## Parity testing

* Translation behaviour is verified against the **unmodified reference JavaScript** via golden
  fixtures: add a case to `tests/golden/cases/<name>.json`, regenerate expectations with
  `node --no-warnings --import ./scripts/parity/register.mjs scripts/parity/gen_golden.mjs [filter]`,
  then `$env:GOLDEN_FILTER="<substr>"; cmd /c "cargo test --test golden 2>&1"`.
* Expected files (`tests/golden/expected/*.json`) are generated, never hand-edited, and are
  **committed** — so `cargo test --all-targets` works without the reference checkout.
* Case schema is documented at the top of `scripts/parity/gen_golden.mjs`; ids/timestamps are
  normalised by `tests/golden.rs`. Name cases `req_<source>_to_<target>_<what>`,
  `resp_<upstream>_to_<client>_<what>`, `nonstream_<what>`.
* Other suites: `assets` (embedded public assets; diffs `_reference_9router/public` only when
  that checkout exists), `compat_existing_db`, `deep_parity`, `integration` (local mock axum
  upstreams, no network), `remaining_parity`.

## Generated artifacts — regenerate, never hand-edit

| Artifact | Regenerate with |
|---|---|
| `assets/registry.json` + `assets/pricing.json` | `node --no-warnings --import ./scripts/parity/register.mjs scripts/export_registry.mjs` |
| `ui/` (dashboard bundle) | `npm --prefix web ci && npm --prefix web run build` |
| `tests/golden/expected/*.json` | `scripts/parity/gen_golden.mjs` |

* `ui/` is embedded at **compile time** by `rust-embed` (`src/server/static_ui.rs`,
  `#[folder = "ui/"]`), so dashboard edits need `npm --prefix web run build` before cargo sees
  them. `.gitignore` has `/ui/` while a few stub files are already tracked — a rebuild will
  **not** appear in `git status`; use `git add -f ui` (or `git add -u ui` for tracked ones)
  when committing the bundle. Never hand-edit `ui/`.

## Web dashboard (`web/`)

* SvelteKit 2 + Svelte 5 + Tailwind v4, a strict 1:1 port of the reference Next.js UI.
  **Read `web/PORTING.md` before touching it**: reference→Svelte path mapping, mechanical
  React→Svelte 5 rules, `@/shared|store|i18n` → `$lib/...` import rewrites, `zustand`/`os`/`uuid`
  shims in `web/src/lib/shims/`, `open-sse/*` alias in `vite.config.js`. Rule zero: never invent
  UI or copy text that is not in the reference file.
* Commands: `npm --prefix web run check` (svelte-check, must stay 0 errors), `run build`
  (→ `ui/`), `run dev` (proxies `/api`, `/v1`, `/v1beta` to `127.0.0.1:20128`).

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
* `Cargo.toml` sets `[lints.clippy] unwrap_used/expect_used/panic/todo = "warn"` and CI runs
  `-D warnings`, so `.unwrap()`/`.expect()`/`panic!()`/`todo!()`/`unimplemented!()` and
  panicking slice indexing are hard errors in non-test code. Test files that need them start
  with `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]` (see `tests/golden.rs`);
  unit-test modules may `#[allow]` locally.
* Client-facing error bodies go through `error::build_error_body` so status → `type`/`code`
  mapping matches `open-sse/config/errorConfig.js`.

### Async & concurrency
* Never hold a `std::sync::Mutex`/`RwLock` guard across `.await`. Blocking SQLite work runs
  inside `tokio::task::spawn_blocking`; async coordination uses `tokio::sync` primitives.
* Prefer atomics, `ArcSwap`, sharded `std::sync::Mutex` used only for short synchronous critical
  sections, or bounded `tokio::sync::mpsc`/`watch` channels.
* Every upstream call has a connect/header timeout (`FETCH_CONNECT_TIMEOUT_MS`), streams have
  a stall watchdog (`STREAM_STALL_TIMEOUT_MS`), client disconnects cancel upstream work, and
  the server shuts down gracefully on SIGINT/SIGTERM (Ctrl-C on Windows).
* Config precedence is CLI flag > process env > `DATA_DIR/.env` > `./.env` > defaults
  (`src/config.rs`); default data dir is `~/.9router` / `%APPDATA%\9router`.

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
  main.rs              thin binary: CLI → config → telemetry → SQLite → refresh → axum
  lib.rs               module tree (shared by binary and every test suite)
  cli.rs config.rs     flags/env/.env/defaults → RuntimeConfig
  error.rs             AppError + OpenAI-compatible error envelopes
  secret.rs types.rs formats.rs util.rs state.rs telemetry.rs usage.rs lifecycle.rs
  catalog.rs pricing.rs  models.dev catalog sync; embedded pricing + USD cost calc
  registry/            embedded provider registry, model tables, capabilities
  translator/          pipeline, schema, concerns, formats, request/*, response/*
  executor/            upstream HTTP execution, auth, retries, refresh, bedrock SigV4/EventStream
  stream/              SSE parsing/transform, usage extraction, stall watchdog
  routing/             model resolution, fallback rules, credential selection, combos, capacity
  handlers/            chat entry/core, non-stream, models, count_tokens, embeddings, media, video
  rtk/                 tool-result compression, prompt presets
  db/                  SQLite (reference-compatible schema v2) + v1 upgrade + repos
  auth/                API keys, machine id, dashboard JWT sessions, login limiter, token refresh
  mitm/                HTTPS MITM proxy
  server/              axum router, rewrites, guard middleware, management API, static UI
web/                   SvelteKit dashboard source (see web/PORTING.md); builds into ui/
ui/                    committed stub + build output embedded at compile time
```

## Docs to read first

* `docs/ARCHITECTURE.md` — request lifecycle, translation pipeline, concurrency/security model.
* `MIGRATION_AUDIT.md` — §4 JS→Rust mapping, §6 scope decisions, §8 decision log.
* `IMPLEMENTATION_PLAN.md` — milestone checklist.
* `README.md` — CLI flags, targeted test suites, dashboard dev, Docker.
* `scripts/AGENT_BRIEF.md` — historical brief for the parallel porting agents (old absolute
  paths, `work\<name>\` copies). Do not follow its workspace instructions; this file wins.

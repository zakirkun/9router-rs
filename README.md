# ninerouter (Rust)

A memory-safe, single-binary Rust rewrite of [decolua/9router](https://github.com/decolua/9router) — a local AI routing gateway with cross-format protocol translation, multi-account rotation/fallback, model combos, per-key access control, streaming SSE proxying, and a reference-compatible SQLite database & management API.

---

## Architecture Overview

`ninerouter` compiles to a single native binary with `#![forbid(unsafe_code)]`, an embedded snapshot of the upstream provider registry (`assets/registry.json`), a bundled SQLite engine (`rusqlite`), and an embedded **SvelteKit + Tailwind CSS** web dashboard (`web/` compiled statically to `ui/` and embedded via `rust-embed`).

```text
src/
├── main.rs               Thin CLI → RuntimeConfig → Telemetry → SQLite → Axum server + graceful shutdown
├── lib.rs                Library root (used by binary, golden parity tests, and integration tests)
├── cli.rs / config.rs    CLI flags + env vars + defaults + DATA_DIR resolution + JWT secret persistence
├── error.rs              OpenAI-compatible error envelopes, Retry-After formatting, header forwarding
├── secret.rs / types.rs  Redacted Secret newtype, Credentials, ModelInfo, RawHeaders
├── formats.rs            Wire Format enum & request format detection (OpenAI / Claude / Responses / Gemini / Ollama)
├── registry/             Embedded provider registry (151 entries, 108 transports, 131 model tables) & capabilities
├── translator/           Bidirectional request & SSE response translation pivoting through OpenAI:
│   ├── pipeline.rs       Direct-route & pivot orchestration, modality/strip hooks, tool-call repair
│   ├── concerns/         Thinking unification, tool-call IDs, client detection, param stripping, usage, finish reasons
│   ├── formats/          Claude cloaking/signing/cache anchoring, OpenAI filtering, Gemini, Responses, session store
│   ├── request/          openai ↔ claude, gemini / gemini-cli / antigravity / vertex, openai-responses, ollama
│   └── response/         Streaming SSE chunk translators for all supported wire formats
├── executor/             HTTP client pool (keepalive cap, per-connection & env proxies, NO_PROXY), DefaultExecutor
│                         (URL builder, auth descriptors & hooks, retry table, multi-URL fallback, connect timeout, OAuth refresh)
├── stream/               Incremental UTF-8 SSE parser/transformer (translate & passthrough) + bounded backpressure pipe,
│                         stall watchdog, and immediate upstream cancellation on client disconnect
├── usage.rs              Usage extraction, canonicalization, merging, +2000 context buffer, and token estimation
├── routing/              Model/alias/node/combo resolution, error classification & exponential backoff, per-model locks,
│                         CredentialSelector (fill-first & sticky round-robin), ComboRotationState, per-key access & limits
├── handlers/             chat, chat_core, bypass, non_stream, sse_to_json, count_tokens, models, embeddings, gemini_native
├── db/                   SQLite v2 schema (byte-compatible with 9router) behind spawn_blocking (WAL, repos, usage rollup)
├── auth/                 HMAC-SHA256 API keys, persistent machine ID & CLI token, HS256 JWT sessions, bcrypt, login limiter
├── server/               Axum router, next.config.mjs rewrites, peer-IP hygiene, dashboardGuard middleware,
│                         /api/* management CRUD, --static-dir SPA fallback & rust-embed SvelteKit dashboard
└── state.rs / util.rs    Shared AppState, telemetry initialization, loopback & context-marker utilities

web/                      SvelteKit 2 + Svelte 5 + Tailwind CSS v4 management dashboard
├── src/lib/              Typed /api/* client, domain types, theme/toast stores, SVG icon primitives
└── src/routes/           Login + Dashboard (Overview, Providers & Custom Nodes, Combos, API Keys, Models & Aliases, Usage, Settings)
ui/                       Static build output (@sveltejs/adapter-static) embedded into the Rust binary via rust-embed
```

### Core Crates

| Layer | Crates |
|---|---|
| Async runtime & HTTP | `tokio`, `axum`, `tower`, `tower-http`, `reqwest` (rustls-tls, HTTP/2, SOCKS, streaming), `futures-util`, `tokio-stream` |
| Serialization | `serde`, `serde_json` (`preserve_order` for JS key-order parity), `indexmap`, `regex`, `url`, `chrono`, `uuid` |
| Storage | `rusqlite` (`bundled` SQLite 3, WAL mode) |
| Auth & Crypto | `jsonwebtoken`, `bcrypt`, `hmac`, `sha2`, `hex`, `base64`, `rand` |
| CLI, Errors, Observability & Assets | `clap`, `thiserror`, `anyhow`, `tracing`, `tracing-subscriber`, `rust-embed`, `mime_guess`, `dirs` |

---

## Building & Running

### Local Build (Cargo)

Requires Rust 1.85+ (tested on Rust 1.90).

```bash
# Build optimized release binary
cargo build --release

# Run with defaults (binds 0.0.0.0:20128)
./target/release/ninerouter

# Custom host, port, data directory, and JSON logs
./target/release/ninerouter \
  --host 127.0.0.1 \
  --port 20128 \
  --data-dir ./data \
  --log-level info \
  --log-json
```

> **Windows MSVC note:** If building inside a shell without Visual Studio on `PATH`, source `. .\scripts\msvc-env.ps1` before running `cargo`.

### Running Tests

```bash
# Full verification gate (formatting, clippy, unit tests, golden parity, integration suite)
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets

# Run only golden translator parity tests (optionally filtered)
cargo test --test golden
GOLDEN_FILTER=claude cargo test --test golden

# Run only end-to-end mock-upstream integration tests
cargo test --test integration
```

### Web Dashboard Development (SvelteKit + Tailwind CSS)

The management dashboard lives in [`web/`](./web) (SvelteKit 2, Svelte 5 runes, Tailwind CSS v4, `@sveltejs/adapter-static`) and compiles into `ui/`, which `ninerouter` embeds directly at compile time via `rust-embed`.

```bash
# Install frontend dependencies
npm --prefix web install

# Type-check & validate Svelte components
npm --prefix web run check

# Build static dashboard bundle into ui/ (run before cargo build --release)
npm --prefix web run build

# Live frontend dev server (proxies /api, /v1, /v1beta to http://127.0.0.1:20128)
npm --prefix web run dev
```

### Docker (Multi-Stage Production Image)

```bash
# Build image (Node SvelteKit build → dependency-cached Rust builder → non-root debian:bookworm-slim runtime)
docker build -t ninerouter:latest .

# Run container with persistent SQLite volume
docker run -d \
  --name ninerouter \
  -p 20128:20128 \
  -v ninerouter-data:/app/data \
  -e INITIAL_PASSWORD="change-me-strong-password" \
  ninerouter:latest
```

---

## CLI, Environment & Configuration Reference

Precedence: **CLI flag → Environment variable → Built-in default**. Runtime settings stored in SQLite (`settings` table) are hot-read per request.

### CLI Flags

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `-p, --port <PORT>` | `PORT` | `20128` | TCP listen port |
| `--host <HOST>` | `HOSTNAME` / `HOST` | `0.0.0.0` | TCP bind address |
| `--data-dir <PATH>` | `DATA_DIR` | `%APPDATA%\9router` (Windows) / `~/.9router` (Unix) | Persistent directory (`db/data.sqlite`, `jwt-secret`, `machine-id`, `auth/cli-secret`) |
| `--static-dir <PATH>` | `NINEROUTER_STATIC_DIR` | *(none — uses embedded status UI)* | Optional static web dashboard directory served with SPA fallback (`index.html`) |
| `--log-level <LEVEL>` | `RUST_LOG` / `LOG_LEVEL` | `info` | Tracing filter (`error`, `warn`, `info`, `debug`, `trace`, or module filter) |
| `--log-json` | `LOG_JSON` | `false` | Emit structured JSON logs instead of human-readable format |

### Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `JWT_SECRET` | Auto-generated in `DATA_DIR/jwt-secret` | HS256 signing secret for `auth_token` dashboard cookies |
| `INITIAL_PASSWORD` | `123456` | Initial dashboard password when no bcrypt hash is set in SQLite. Remote login refuses the untouched default (`403 mustChangePassword`) unless rotated locally or explicitly set via `INITIAL_PASSWORD`. |
| `API_KEY_SECRET` | `endpoint-proxy-api-key-secret` | HMAC-SHA256 secret for `sk-{machineId}-{keyId}-{crc8}` API keys |
| `MACHINE_ID_SALT` | `endpoint-proxy-salt` | Salt for deterministic 16-hex-char machine ID |
| `AUTH_COOKIE_SECURE` | `false` | Force `Secure` attribute on `auth_token` cookie (also auto-enabled on `X-Forwarded-Proto: https`) |
| `NINEROUTER_PROXY_CLIENT_MAX_BODY_SIZE` | `128mb` | Maximum incoming HTTP request body size |
| `FETCH_CONNECT_TIMEOUT_MS` | `60000` | Upstream connect + response-headers timeout (ms) |
| `MINIMAX_CODE_RESPONSE_HEADERS_TIMEOUT_MS` | `FETCH_CONNECT_TIMEOUT_MS` | Override connect/headers timeout for `minimax-code*` providers |
| `STREAM_STALL_TIMEOUT_MS` | `360000` | Max idle duration between upstream SSE chunks before emitting terminal error frame |
| `FETCH_KEEPALIVE_TIMEOUT_MS` | `4000` | Idle HTTP pool keepalive timeout (ms) |
| `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` | *(unset)* | Outbound proxy configuration (also supports per-connection proxy settings in SQLite) |
| `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_ID` / `_CLIENT_SECRET` | *(unset)* | Optional runtime OAuth client credentials for token refresh (no third-party OAuth secrets are committed in `assets/registry.json`) |

---

## Feature Parity Matrix (`decolua/9router` vs `ninerouter`)

| Feature Area | `decolua/9router` (JS/Next.js) | `ninerouter` (Rust) | Notes |
|---|---|---|---|
| **OpenAI Chat Completions** (`/v1/chat/completions`, `/v1/v1/*`, `/api/v1/*`) | Full | **Full** | Streaming SSE + non-streaming JSON, Azure filter stripping, invalid ID repair, usage buffering |
| **Anthropic Claude Messages** (`/v1/messages`, `/v1/messages/count_tokens`) | Full | **Full** | Bidirectional OpenAI ↔ Claude translation, OAuth cloaking/CCH signing, cache anchoring, thinking signatures |
| **OpenAI Responses API** (`/v1/responses`, `/v1/responses/compact`, `/responses`, `/codex/*`) | Full | **Full** | Bidirectional OpenAI ↔ Responses translation, custom freeform tools, reasoning continuity, Codex normalization, SSE→JSON folding |
| **Gemini / Gemini CLI / Antigravity / Vertex / Ollama** (`/v1beta/models/*`, `/api/tags`, `/api/chat`) | Full | **Full** | Native `/v1beta/models/{model}:generateContent` & `:streamGenerateContent`, Vertex & Gemini CLI envelopes, Ollama `/api/tags` & `/api/chat`, full translators |
| **Embeddings & Media** (`/v1/embeddings`, `/v1/images/generations`, `/v1/audio/speech`) | Full | **Core parity** | Embeddings (OpenAI, Gemini, GitHub, custom nodes, Ollama) + OpenAI-compatible image generation & TTS speech forwarding |
| **Models Listing & Management** (`/v1/models`, `/api/models/{alias,custom,disabled}`) | Full + live vendor catalogs | **Full local parity** | Embedded 151-provider registry + active connections + combos + custom models + aliases + disabled filter + per-key filtering |
| **Routing, Multi-Account Fallback & Combos** | Full | **Core parity** | Model/alias/node/combo resolution (including aliased node prefixes), `ERROR_RULES`, exponential backoff, per-model locks (`modelLock_*`), Azure pool & Codex `enabledModels` filters, fill-first & sticky round-robin, combo fallback/round-robin & zero-content failover (`smart`/`fusion` LLM-judge combos deferred) |
| **HTTP Executor, Proxies & Retries** | DefaultExecutor + vendor executors | **High parity** | Registry URLs, multi-transport selection, auth descriptors & hooks, retry table, URL fallback, connect timeout, generic OAuth + GitHub Copilot token refresh, native `azure`/`vertex`/`gemini-cli`/`github`/`codex`/`ollama-local` handling, `proxyPools` (HTTP/SOCKS/Vercel/Cloudflare/Deno/Netlify relays) + dynamic SQLite global outbound proxy |
| **Pricing & Usage Analytics** (`/api/pricing`, `/api/usage/{history,stats,chart,providers,request-details}`) | Full | **Full** | Embedded 143-model + 53-pattern pricing table + SQLite `kv` overrides, live USD cost calculation (cache, cache creation, reasoning, long-context tiers), daily rollups, lifetime counter, redacted request details |
| **Streaming Pipeline** | Web Streams TransformStream | **Full** | End-to-end bounded `mpsc` streaming, stall timeout terminal frames, immediate upstream cancellation on disconnect, HTML error page blocking |
| **Existing 9router Config & SQLite Compatibility** | `DATA_DIR` + `.env` + SQLite v2 + legacy `db.json` | **Drop-in compatible** | Reads existing `DATA_DIR` (`%APPDATA%\9router` / `~/.9router`), `.env`, `jwt-secret`, `machine-id`, `auth/cli-secret`, bcrypt passwords, existing API keys, v1/v2 `db/data.sqlite` (additive sync + pre-schema backups), legacy `db.json`/`usage.json`/`disabledModels.json`/`request-details.json` auto-migration, and full JSON `exportDb`/`importDb` |
| **Auth & Security Guard** | `custom-server.js` + `dashboardGuard.js` | **Full** | Socket-derived peer IP, loopback-only proxy trust, `via_proxy` & cross-origin checks, deny-by-default `/api/*`, local-only routes (including `/api/auth/reset-password`), API key HMAC/CRC/access/limits, JWT cookies, bcrypt, 5-fail progressive lockout, remote default-password block |
| **Management API (`/api/*`)** | Next.js route handlers | **Full core parity** | `/api/health`, `/api/init`, `/api/version`, `/api/shutdown`, `/api/auth/{login,logout,status,reset-password}`, `/api/settings(+/require-login,/database,/proxy-test)`, `/api/keys(+/{id})`, `/api/combos(+/{id})`, `/api/models/{alias,custom,disabled}`, `/api/providers(+/{id},/{id}/test,/{id}/overrides)`, `/api/provider-nodes(+/{id})`, `/api/proxy-pools(+/{id},/{id}/test)`, `/api/pricing`, `/api/usage/{history,stats,chart,providers,request-details}` |
| **Dashboard Web UI** | Next.js React Server Components | **SvelteKit + Tailwind CSS (embedded)** | Full SPA (`web/` → `ui/`, embedded via `rust-embed` or override via `--static-dir`): Login, Overview, Providers (with Test Connection, Custom Nodes & Proxy Pools), Combos, API Keys (access & quotas), Models & Aliases, Usage History & Stats, Settings (Outbound Proxy, Custom Prompt, Password Rotation, DB Backup/Restore) |
| **Deferred Optional Subsystems** | MITM proxy, tunnels/Tailscale, tray app, cloud sync, OIDC/SAML SSO, token savers (RTK/Headroom/Caveman/Pxpipe), Playwright web providers, TTS/STT/image/video/search | **Deferred** | Documented in [MIGRATION_AUDIT.md](./MIGRATION_AUDIT.md) §6; fail-open/not bundled to keep core gateway lean and memory-safe |

---

## Cleaning Up `./_reference_9router`

The reference checkout in `./_reference_9router` is excluded from Git via `.gitignore` and is only needed if you want to re-run `scripts/export_registry.mjs` or regenerate golden expectations with `scripts/parity/gen_golden.mjs`.

Once you no longer need the reference source locally, remove it cleanly:

```bash
# Linux / macOS
rm -rf ./_reference_9router

# Windows PowerShell
Remove-Item -Recurse -Force .\_reference_9router
```

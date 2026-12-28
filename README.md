# ninerouter (Rust)

A memory-safe, single-binary Rust rewrite of [decolua/9router](https://github.com/decolua/9router) — a high-performance AI routing gateway with cross-format protocol translation, multi-account rotation/failover, model combos (`fallback`, `round-robin`, `smart`, `fusion`), multimodal capacity adaptation, AWS Bedrock SigV4 & EventStream support, proactive background OAuth token refresh, live USD cost tracking, a **SvelteKit 2 + Tailwind CSS v4** dashboard, and **100% drop-in compatibility** with existing `9router` `.env` configs and SQLite databases.

---

## Documentation

| Document | Contents |
|---|---|
| **[Architecture Guide](docs/ARCHITECTURE.md)** | End-to-end request lifecycle, Mermaid flow & sequence diagrams, OpenAI pivot translation, Bedrock SigV4/EventStream pipeline, concurrency model, and security boundaries. |
| **[Migration Guide](docs/MIGRATION_GUIDE.md)** | Zero-data-loss drop-in upgrade from Node.js `decolua/9router` — `DATA_DIR`, SQLite v1→v2 upgrades, legacy `db.json` auto-migration, database export/import, OAuth env vars, and rollback. |
| **[API Reference](docs/API_REFERENCE.md)** | Complete catalog of every LLM, media, web, Ollama, and `/api/*` management endpoint with schemas, auth rules, error envelopes, and `curl` examples. |
| **[Deployment & Operations Guide](docs/DEPLOYMENT.md)** | Cargo release build, Docker / Docker Compose, Nginx & Caddy SSE reverse-proxy configs, systemd service, complete env var table, backups, and security hardening. |
| **[Migration Audit](MIGRATION_AUDIT.md)** | Reference audit, file-to-module mapping, golden differential verification log, smoke benchmarks, and engineering decision log. |

---

## Architecture Overview

`ninerouter` compiles to a single native binary with `#![forbid(unsafe_code)]`, an embedded provider registry (`assets/registry.json`), embedded model pricing catalog (`assets/pricing.json`), bundled SQLite 3 (`rusqlite`), and an embedded **SvelteKit 2 + Svelte 5 + Tailwind CSS v4** management dashboard (`web/` → `ui/` via `rust-embed`).

```text
src/
├── main.rs               CLI → RuntimeConfig → Telemetry → SQLite → Background Refresh → Axum server
├── lib.rs                Library root (used by binary, golden tests, compat & integration suites)
├── cli.rs / config.rs    CLI flags + process env + DATA_DIR/.env + ./.env precedence + JWT secret
├── error.rs              OpenAI-compatible error envelopes, Retry-After formatting, header forwarding
├── secret.rs / types.rs  Redacted Secret newtype, Credentials, ModelInfo, RawHeaders
├── formats.rs            Wire Format enum & precedence-accurate format sniffing
├── registry/             Embedded provider registry (151 entries, 108 transports, 131 model tables) & capabilities
├── pricing.rs            Embedded pricing catalog (143 models + 53 globs) & live USD cost calculation
├── translator/           Bidirectional request & SSE response translation pivoting through OpenAI:
│   ├── pipeline.rs       Direct-route & pivot orchestration, modality/strip hooks, tool-call repair
│   ├── concerns/         Thinking unification, tool-call IDs, client detection, param stripping, usage
│   ├── formats/          Claude cloaking/CCH signing/cache anchoring/thinking store, OpenAI, Gemini, Responses
│   ├── request/          openai ↔ claude, gemini / gemini-cli / antigravity / vertex, openai-responses, ollama
│   └── response/         Streaming SSE chunk translators for all supported wire formats
├── executor/             HttpClients (per-conn proxy, proxyPools, relays, dynamic SQLite proxy, NO_PROXY),
│                         DefaultExecutor (Azure, Vertex, Gemini-CLI, GitHub Copilot, Codex, Ollama-Local),
│                         bedrock.rs (AWS SigV4 signer, region SSRF guard, EventStream CRC32 decoder)
├── stream/               Incremental UTF-8 SSE parser/transformer, AWS EventStream→SSE unwrap, bounded
│                         backpressure pipe (cap 32), stall watchdog, immediate client-disconnect cancellation
├── usage.rs              Usage extraction, canonicalization, merging, +2000 buffer, token estimation
├── routing/              Model/alias/node/combo resolution, ERROR_RULES backoff, per-model locks,
│                         CredentialSelector, ComboRotationState (fallback/round-robin/smart/fusion),
│                         capacity_adapter (multimodal routing & context trimming), per-key quotas
├── handlers/             chat, chat_core (401/403 refresh, Claude thinking recovery, Antigravity 429 recovery,
│                         requestDetails observability), bypass, non_stream, sse_to_json, count_tokens,
│                         models (+info), embeddings, gemini_native, systemone, video (OpenRouter/Vertex Veo),
│                         media & media_adapters (15 search, 6 fetch, image, TTS/voices, multipart STT, Ollama)
├── rtk/                  9-filter RTK tool-result compression, Caveman/Ponytail prompts, custom prompt presets
├── db/                   SQLite v2 schema (byte-compatible with 9router) + v1→v2 upgrade + WAL-safe lite backup + legacy JSON auto-migration
├── auth/                 HMAC-SHA256 API keys, machine-id/CLI token, HS256 JWT + bcrypt, login limiter, background_refresh
└── server/               Axum router (176/176 reference /api/* routes, 0 method gaps), next.config.mjs rewrites,
                          peer-IP hygiene, dashboardGuard, api/{auth,sso,settings,keys,combos,providers,providers_ext,
                          nodes,models_mgmt,availability,usage_live,translator,oauth_engine,oauth_import,mcp,
                          proxy_deploy,aux_services,cli_tools/*,misc,status}, rust-embed SvelteKit UI

web/                      Strict 1:1 SvelteKit 2 + Svelte 5 + Tailwind CSS v4 port of all 26 reference pages
├── src/lib/              Shared components, modals, stores, 35-locale i18n, provider icons & domain constants
└── src/routes/           Landing, Login, Status, Docs & all Dashboard pages (Endpoint, Providers/New/Detail,
                          Combos, Usage, Quota, CLI Tools, Profile, Proxy Pools, Token Saver, Translator,
                          Console Log, MITM, PXPIPE, Media Providers)
ui/                       Static build output (@sveltejs/adapter-static) embedded into the Rust binary
```

### Core Crates

| Layer | Crates |
|---|---|
| Async runtime & HTTP | `tokio`, `axum`, `tower`, `tower-http`, `reqwest` (rustls-tls, HTTP/2, SOCKS, streaming), `futures-util`, `tokio-stream` |
| Serialization | `serde`, `serde_json` (`preserve_order`), `indexmap`, `regex`, `url`, `chrono`, `uuid` |
| Storage | `rusqlite` (`bundled` SQLite 3, WAL mode) |
| Auth & Crypto | `jsonwebtoken`, `bcrypt`, `hmac`, `sha2`, `hex`, `base64`, `rand` |
| CLI, Observability & Assets | `clap`, `thiserror`, `anyhow`, `tracing`, `tracing-subscriber`, `rust-embed`, `mime_guess`, `dirs` |

---

## Quick Start

### One-Line Cross-Platform Install (Prebuilt Binaries)

The installer scripts install the **`9router.rs`** entrypoint (`9router.rs.exe` on Windows), auto-detect your OS, CPU architecture, macOS Rosetta 2, and Linux `glibc` vs static `musl` (Alpine / older distros / Raspberry Pi), verify SHA-256 checksums against `SHA256SUMS.txt`, and update `PATH`:

**Linux / macOS / Raspberry Pi / WSL:**
```sh
curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh | sh
```

With options (pin version, custom dir, macOS universal, or systemd/launchd service):
```sh
curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh \
  | sh -s -- --version v0.6.6 --dir /usr/local/bin --service
```

**Windows (PowerShell 5.1 & 7+ — x64 & ARM64):**
```powershell
irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.ps1 | iex
```

With options (pin version, custom dir, or logon Scheduled Task):
```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.ps1))) -Version v0.6.6 -RegisterTask
```

**Uninstall** (preserves `~/.9router` / `%APPDATA%\9router` unless `--purge-data` / `-PurgeData` is passed):
```sh
# Linux / macOS
curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/uninstall.sh | sh
```
```powershell
# Windows
irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/uninstall.ps1 | iex
```

### Supported Cross-Platform CI/CD Release Targets

Every `v*` tag push (or manual `workflow_dispatch` on `.github/workflows/release.yml`) builds and publishes signed, SHA-256-verified archives for **11 native/cross targets** plus a **multi-arch GHCR Docker image**:

| Platform / Device | Target Triple | Format |
|---|---|---|
| Linux x86_64 (glibc ≥ 2.35) | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| Linux x86_64 (static musl — Alpine / legacy glibc) | `x86_64-unknown-linux-musl` | `.tar.gz` |
| Linux ARM64 (RPi 4/5 64-bit, Graviton, Oracle ARM) | `aarch64-unknown-linux-gnu` | `.tar.gz` |
| Linux ARM64 (static musl — Alpine ARM64, NAS/routers) | `aarch64-unknown-linux-musl` | `.tar.gz` |
| Linux ARMv7 32-bit (RPi 2/3/Zero 2W — glibc) | `armv7-unknown-linux-gnueabihf` | `.tar.gz` |
| Linux ARMv7 32-bit (static musl — Alpine armhf / embedded) | `armv7-unknown-linux-musleabihf` | `.tar.gz` |
| macOS Apple Silicon (M1–M4) | `aarch64-apple-darwin` | `.tar.gz` |
| macOS Intel (x86_64) | `x86_64-apple-darwin` | `.tar.gz` |
| macOS Universal (Apple Silicon + Intel via `lipo`) | `universal-apple-darwin` | `.tar.gz` |
| Windows x86_64 (MSVC) | `x86_64-pc-windows-msvc` | `.zip` |
| Windows ARM64 (Snapdragon X / Surface ARM — MSVC) | `aarch64-pc-windows-msvc` | `.zip` |
| Docker OCI Container (`ghcr.io/zakirkun/9router-rs`) | `linux/amd64`, `linux/arm64` | Multi-arch image |

### Local Build (Cargo)

Requires Rust 1.85+ (tested on Rust 1.90).

```bash
# Build optimized release binary (uses committed ui/ assets automatically)
cargo build --release

# Run with defaults (binds 0.0.0.0:20128, uses ~/.9router or %APPDATA%\9router)
./target/release/ninerouter

# Custom host, port, data directory, and JSON logs
./target/release/ninerouter \
  --host 127.0.0.1 \
  --port 20128 \
  --data-dir ./data \
  --log-level info \
  --log-json
```

> **Windows MSVC:** Run `. .\scripts\msvc-env.ps1` once per shell before `cargo`.

### Running Tests

```bash
# Full verification gate (formatting, clippy, unit, golden parity, compat, integration)
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets

# Targeted suites
cargo test --test golden              # 92 differential JS-vs-Rust translator cases
cargo test --test assets              # All 218 embedded public assets, MIME types, cache & 404 checks
cargo test --test compat_existing_db  # Existing JS 9router DATA_DIR, legacy JSON & executor parity
cargo test --test deep_parity         # Kiro/Cursor/CommandCode, Ollama NDJSON, SSO, TTS, CLI-tools & aux APIs
cargo test --test integration         # End-to-end gateway, guard, failover, streaming & Responses API
cargo test --test remaining_parity    # Bedrock SigV4/EventStream, Fusion/Smart combos, SSRF, OAuth import
```

### Web Dashboard Development (`web/`)

```bash
npm --prefix web install
npm --prefix web run check   # SvelteKit + TypeScript validation (0 errors, 0 warnings)
npm --prefix web run build   # Compiles static bundle into ui/ for rust-embed
npm --prefix web run dev     # Live dev server proxying /api, /v1, /v1beta → http://127.0.0.1:20128
```

### Docker

```bash
docker build -t ninerouter:latest .
docker run -d --name ninerouter -p 127.0.0.1:20128:20128 -v ninerouter-data:/app/data \
  -e INITIAL_PASSWORD=change-me -e RUST_LOG=info ninerouter:latest
```

---

## CLI Flags

```text
9router.rs [OPTIONS] [COMMAND]

Commands:
  tui [-H HOST] [-p PORT]        Manage a running local server using its DATA_DIR
  update [--force] [--json]      Verify and install the latest GitHub release
  connect, show, xai             Run 9router.rs <command> --help for options

Options:
  -H, --host <HOST>              Listen address [env: HOST] [default: 0.0.0.0]
  -p, --port <PORT>              Listen port [env: PORT] [default: 20128]
      --data-dir <DIR>           Persistent data directory [env: DATA_DIR]
  -n, --no-browser               Skip opening the dashboard on startup
      --skip-update              Skip the startup update check
      --static-dir <DIR>         Optional filesystem override for embedded UI [env: NINEROUTER_STATIC_DIR]
      --log-level <LEVEL>        Log filter [env: RUST_LOG, LOG_LEVEL] [default: info]
      --log-json                 Emit structured JSON logs
  -h, --help                     Print help
  -V, --version                  Print version
```

Startup and dashboard checks only announce new versions. Set `NINEROUTER_DISABLE_UPDATE_CHECK=1` to disable both. For standalone installs, stop the server, run `9router.rs update`, then restart it. The updater needs `tar`, write access to the installation directory, and a matching entry in `SHA256SUMS.txt`. `--force` can install an older release. For Docker, pull the new image and recreate the container with the same data volume.

See [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md#5-complete-environment-variable-reference) for the complete environment variable table.

---

## Feature Parity Matrix (`decolua/9router` → `ninerouter`)

| Subsystem | Status | Notes |
|---|---|---|
| OpenAI Chat / Claude Messages / OpenAI Responses / Gemini Native / Ollama | **Full Parity** | `/v1/chat/completions`, `/v1/messages`, `/v1/responses`, `/v1/responses/compact`, `/codex/*`, `/responses`, `/v1beta/models/*`, `/api/tags`, `/api/chat`, `/v1/v1/*`, `/api/v1/*` rewrites. |
| Cross-format Request & SSE Translation | **Full Parity** | 92/92 golden fixtures generated from unmodified JS reference passing; exact JSON key order via `preserve_order`. |
| Claude Cloaking, Cache Anchoring & Thinking Recovery | **Full Parity** | OAuth cloaking, CCH signing, 4-breakpoint cache anchoring, signed-thinking store + automatic HTTP 400 recovery retry. |
| Provider Registry & Specialized Executors | **Full Parity** | 151 embedded providers, 108 transports, 131 model tables; native support for Azure, Vertex/Partner, Gemini-CLI, Antigravity (incl. bare 429 recovery), GitHub Copilot, Codex, Ollama-Local, and **AWS Bedrock (`bedrock` & `bedrock-xai` SigV4 + binary EventStream)**. |
| Multi-Account Rotation, Backoff & Model Cooldowns | **Full Parity** | `fill-first` & sticky `round-robin`, `ERROR_RULES` exponential backoff, per-model `modelLock_*` locks, `GET/POST /api/models/availability` + `clearCooldown`. |
| Combos (`fallback`, `round-robin`, `smart`, `fusion`) | **Full Parity** | Zero-content failover, sticky round-robin, System One / router-model `smart` routing with 2h session stickiness, parallel `fusion` panel fan-out + judge synthesis, `cursor`/`claude` presets. |
| Multimodal Capacity Adapter & Compaction Routing | **Full Parity** | Trailing-turn modality detection (`vision`, `pdf`, `audioInput`, `videoInput`), capability reordering, fallback pool injection + context trimming, `x-claude-code-compaction` routing. |
| Media, Web Fetch & Search Endpoints | **Full Parity** | `/v1/embeddings`, `/v1/images/generations`, `/v1/audio/speech`, multipart `/v1/audio/transcriptions`, SSRF-hardened `/v1/web/fetch`, `/v1/search`, `/v1/models/info`, `/v1/messages/count_tokens`. |
| Proactive Background OAuth Refresh & Token Import | **Full Parity** | 5-min staggered refresh sweep tied to graceful shutdown; reactive 401/403 retry; `/api/oauth/{import,codex/import-token,codex/bulk-import,kiro/api-key,...}`. |
| Drop-In SQLite v2, Legacy JSON Migration & Pricing | **Full Parity** | Byte-compatible SQLite v2, v1→v2 auto-upgrade with pre-schema backups, legacy `db.json` auto-import, `GET/POST /api/settings/database`, live USD cost math (`assets/pricing.json` + overrides). |
| Proxy Pools, Relays & Outbound Proxy | **Full Parity** | Per-connection proxy, named HTTP/SOCKS5 & Vercel/Cloudflare/Deno/Netlify relay pools (`strictProxy`), dynamic SQLite `outboundProxy*`, `NO_PROXY`. |
| Security Guard & Observability | **Full Parity** | Socket-derived peer IP, `TRUST_PROXY`, deny-by-default `/api/*`, 5-fail login lockout, remote default-password `403`, per-key allowlists/USD+token quotas, `requestDetails` capture, SSE `/api/usage/stream`. |
| Web Management Dashboard | **Full Parity (1:1 SvelteKit)** | All **26 / 26** reference pages ported 1:1 into SvelteKit 2 + Svelte 5 + Tailwind CSS v4 and embedded via `rust-embed` (Landing, Login, Status, Docs, Endpoint, Providers/New/Detail, Combos, Usage, Quota, CLI Tools, Profile, Proxy Pools, Token Saver, Translator, Console Log, MITM, PXPIPE, Media Providers). |
| Enterprise SSO, CLI Tools, MCP & Aux APIs | **Full Parity (176/176 routes)** | OIDC (PKCE + JWKS) & SAML 2.0 SSO, all 27 `/api/cli-tools/*` writers/profiles/MITM routes, local MCP stdio→SSE bridge, 4 serverless proxy-pool deployers, Tunnel/Tailscale, Headroom & pxpipe managers, RTK/Caveman/Ponytail prompt modifiers. |
| Static Assets, Provider & Model Icons | **Full Parity** | All 218 reference `public/` files (172 provider/model logos, favicon, PWA icons, backgrounds, 34 i18n literals, `sw.js`) + `favicon.ico` + `/manifest.webmanifest` embedded byte-for-byte; `src/server/icons.rs` + `ProviderIcon.svelte`. |
| Environment-Gated External Drivers | **Scoped by Design** | Playwright headless-browser `*-web` automation, `wreq-js` TLS JA3 impersonation, local binary subprocess executors (`devin-cli` ACP, `trae` SOLO), OS tray app, and cloud sync remain outside the standalone Rust binary while keeping SQLite schemas 100% compatible. |

---

## Cleaning Up the Reference Checkout

If `./_reference_9router` is still present locally (gitignored), remove it once no longer needed for golden fixture regeneration:

```bash
# Linux / macOS
rm -rf ./_reference_9router

# Windows PowerShell
Remove-Item -Recurse -Force .\_reference_9router
```

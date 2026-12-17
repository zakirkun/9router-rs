# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

1. **Solo developers** running the gateway locally on a workstation alongside Claude Code, Codex CLI, Cursor, and other AI coding tools or IDE agents, managing multiple provider accounts, OAuth tokens, model aliases, and fallback combos from localhost.
2. **Small engineering teams** self-hosting a shared internal AI gateway behind Docker and TLS (Nginx/Caddy/Traefik), provisioning scoped API keys with model allowlists and USD/token spending limits, monitoring team usage, and managing outbound proxy/relay pools.
3. **Existing `decolua/9router` operators** migrating an active `DATA_DIR` (`db/data.sqlite`, `.env`, `jwt-secret`, `machine-id`, API keys, connections, combos, usage history) to a faster, low-memory single native binary with zero Node.js runtime dependency.

## Product Purpose

**9Router** (`ninerouter`) is a local and self-hosted AI routing gateway with an embedded web management dashboard. It unifies OpenAI Chat, Anthropic Messages, OpenAI Responses/Codex, Gemini native, Ollama, AWS Bedrock, media, and web/search endpoints behind one gateway with cross-format protocol translation, multi-account failover, model combos, and spend tracking.

Success means operators can drop `ninerouter` onto a fresh or existing `9router` data directory, inspect and control providers, credentials, cooldowns, combos, API keys, translation behavior, and USD spend reliably from the embedded dashboard without running Node.js or risking raw credential leaks.

## Positioning

A **drop-in, memory-safe Rust engine for 9Router** (`#![forbid(unsafe_code)]`, ~12.1 MB single binary, ~3–7 MB idle private memory, ~650 ms cold start) with byte-compatible SQLite v2 persistence, `.env` and legacy JSON auto-migration, bidirectional rollback safety with `decolua/9router`, and zero runtime Node.js dependencies.

## Operating Context

- **Local workstation mode:** Bound to `127.0.0.1` or `0.0.0.0:20128` against `~/.9router` (Linux/macOS) or `%APPDATA%\9router` (Windows); engineers frequently switch between terminal/IDE agents and the browser dashboard to add keys, import OAuth/Codex tokens, clear model cooldowns, debug request translation, or inspect usage.
- **Self-hosted team mode:** Deployed via Docker, Docker Compose, or `systemd` behind a TLS reverse proxy (`TRUST_PROXY=true`, `AUTH_COOKIE_SECURE=true`) with login authentication enabled (`requireLogin`), remote default-password protection, and scoped per-user/per-project `sk-*` API keys.
- **Core dashboard workflows:**
  - `/`: Public Landing Page Model Status Board backed by secret-redacted `GET /api/public/status` (live gateway posture, provider health rail, searchable/filterable model & combo table, slide-over Model Inspector with copyable OpenAI/Anthropic/cURL snippets, and Quick-Connect endpoints strip).
  - `/login`: Password and OIDC/SAML SSO sign-in backed by HS256 JWT HttpOnly cookies and progressive lockout.
  - `/dashboard`: Gateway health, active counts, and quick overview.
  - `/dashboard/providers`: Provider connections, live connection tests & batch tests, OAuth/JWT token import, custom OpenAI/Anthropic/embedding nodes, and HTTP/SOCKS5/relay proxy pools.
  - `/dashboard/combos`: Model combos supporting `fallback`, sticky `round-robin`, `smart` (router-model + session stickiness), and `fusion` (parallel panel + judge synthesis), plus `cursor`/`claude` presets.
  - `/dashboard/keys`: HMAC-signed API keys with per-key model allowlists, expiration, and USD/token quota limits.
  - `/dashboard/models`: Active `/v1/models` catalog, aliases, active cooldowns with one-click cooldown clearing, and live model pings.
  - `/dashboard/translator`: 3-step live request translation pipeline debugger (format detection, OpenAI pivot, target wire payload/URL/redacted headers).
  - `/dashboard/usage`: Request history, period cost/token stats, lifetime request counters, and redacted `requestDetails` observability.
  - `/dashboard/settings`: Auth toggles, routing defaults, global outbound proxy + test, observability toggle, global custom prompt, password rotation, and full JSON database export/import.

## Capabilities and Constraints

- **Single-binary embedded static UI:** The dashboard (`web/` built with SvelteKit 2, Svelte 5, Tailwind CSS v4, `@sveltejs/adapter-static` → `ui/`) must remain a static SPA embedded at compile time via `rust-embed` (with `--static-dir` filesystem override) and zero runtime Node.js requirements.
- **Strict 9router compatibility:** Preserve byte-compatible SQLite v2 schemas (`DATA_DIR/db/data.sqlite`), existing `/api/*` and `/v1/*` JSON contracts, `.env` loading, and bidirectional JS/Rust `DATA_DIR` interoperability.
- **Multi-locale / i18n readiness:** Future UI copy and layout work must stay ready for localization wired to `GET/POST /api/locale` (supported locales: `en`, `vi`, `zh`, `zh-CN`, `zh-TW`, `ja`, `ko`, `es`, `fr`, `de`, `pt`, `ru`, `id`; `NEXT_LOCALE` cookie).
- **Security and secret redaction:** Raw API keys, OAuth access/refresh tokens, cookies, and `Authorization` headers are redacted by the backend (`Secret` newtype and `/api/providers` stripping) and must never be exposed in UI listings or observability logs; remote access stays deny-by-default.
- **Runtime OAuth credentials:** Third-party OAuth client secrets are never committed to source control; refresh flows read `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_{ID,SECRET}` at runtime.
- **Deliberately deferred outside core scope:** Playwright/browser-automated DOM web-scraping providers (`chatgpt-web` browser fallback, `gemini-web`, `muse-web`), native OS tray GUI app, and external cloud-sync service hosting.
- **Open product decisions:**
  - Exact set of locales translated first in the SvelteKit UI (endpoint supports 13 locales; UI currently ships in English and Vietnamese/locale scaffolding).

## Brand Commitments

- **UI Product Name:** `9Router` (with `ninerouter` as the binary/crate name).
- **Positioning identity:** Present as the native Rust engine for 9Router—emphasizing drop-in compatibility, low footprint, and reliability rather than inventing an unrelated brand.
- **No binding visual/aesthetic constraints were recorded during init** (visual world and design system documentation remain separate from `PRODUCT.md`).

## Evidence on Hand

- **Working codebase & verified test suites:**
  - Gateway & translators: `src/` (180 unit tests, 92 golden JS-vs-Rust differential fixtures in `tests/golden/`, 3 existing-DB compatibility tests in `tests/compat_existing_db.rs`, 11 core integration tests in `tests/integration.rs`, 3 extended parity tests in `tests/remaining_parity.rs`).
  - Embedded registry & pricing snapshots: `assets/registry.json` (151 provider entries, 108 transports, 131 model tables), `assets/pricing.json` (143 model rates, 53 glob rules).
  - Measured release build (`x86_64-pc-windows-msvc`): `target/release/ninerouter.exe` = 12.10 MB (`12,684,800 bytes`), ~654 ms cold start, ~3.05–7.14 MB private memory (`MIGRATION_AUDIT.md` §7.3).
  - Documentation suite: `README.md`, `docs/ARCHITECTURE.md`, `docs/MIGRATION_GUIDE.md`, `docs/API_REFERENCE.md`, `docs/DEPLOYMENT.md`, `MIGRATION_AUDIT.md`.
- **Absences future work must not fabricate:** No customer testimonials, company logos, third-party case studies, press quotes, SLA guarantees, or commercial pricing tiers exist.

## Product Principles

1. **Drop-in continuity over breaking novelty:** Every workflow and data model preserves seamless compatibility with existing `decolua/9router` databases, keys, and API contracts.
2. **Operational truth on screen:** Surface real health states, cooldown timers, translated wire payloads, token counts, and USD spend directly from SQLite and live gateway endpoints—never fabricated metrics.
3. **Zero-overhead single binary:** Keep the embedded static UI lean, self-contained, and free of runtime Node.js or external CDN dependencies so the binary runs anywhere, including air-gapped or local-only workstations.
4. **Safe by default for local and shared hosts:** Keep credentials redacted, enforce deny-by-default remote guards, and make recovery actions (cooldown reset, key revocation, DB export/import, password rotation) clear and low-risk.
5. **Localization-ready structure:** Keep UI copy clean, concise, and decoupled from hard-coded widths so wiring translations to `/api/locale` requires no layout rework.

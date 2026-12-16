# Architecture Guide

This document describes the internal design, request lifecycle, translation architecture, concurrency guarantees, and security boundaries of **`ninerouter`** — the native Rust rewrite of `decolua/9router`.

---

## 1. High-Level Overview

`ninerouter` is a single self-contained native binary compiled with `#![forbid(unsafe_code)]`, bundling:

- **HTTP Gateway & Router (`axum` + `tower-http`)** serving OpenAI, Anthropic Claude, OpenAI Responses/Codex, Gemini native, Ollama, media/web endpoints, and the `/api/*` management API.
- **Bidirectional Protocol Translator** pivoting across wire formats through a canonical OpenAI representation while preserving exact JSON key insertion order (`serde_json/preserve_order`) for prompt-cache stability.
- **Provider Registry & Pricing Snapshots (`assets/registry.json`, `assets/pricing.json`)** embedded at compile time via `include_str!` (151 provider entries, 108 HTTP transports, 131 model tables, 143 pricing entries + 53 glob rules).
- **Drop-In Compatible SQLite Engine (`rusqlite` bundled)** using WAL mode and schema version 2 — byte-compatible with `decolua/9router`'s `DATA_DIR/db/data.sqlite`.
- **Embedded SvelteKit 2 + Tailwind CSS v4 Dashboard (`web/` → `ui/`)** compiled statically and embedded via `rust-embed` (with `--static-dir` override support).

```mermaid
flowchart TD
    Client["Client (OpenAI / Claude Code / Codex / Gemini / Ollama / Browser)"] --> Peer["Peer-IP Hygiene & CORS & Request-ID"]
    Peer --> Guard["dashboardGuard Middleware\n(Loopback / CLI Token / API Key / JWT Cookie)"]
    Guard -->|/api/*| Mgmt["Management & Observability APIs"]
    Guard -->|/| UI["Embedded SvelteKit Dashboard\n(rust-embed / --static-dir)"]
    Guard -->|/v1/*, /v1beta/*, /codex/*| Entry["Chat / Media / Models Entry Handler"]

    Entry --> AuthKey["API Key & Per-Key Quota/Allowlist Check"]
    AuthKey --> Bypass["Warmup/Naming Bypass & Compaction Override"]
    Bypass --> CustomPrompt["Global Custom Prompt & Capacity Adapter"]
    CustomPrompt --> Strategy{"Model or Combo?"}

    Strategy -->|Combo| Combo["Combo Engine\n(fallback / round-robin / smart / fusion)"]
    Strategy -->|Single Model| AccountLoop["Multi-Account Selector\n(fill-first / sticky round-robin)"]
    Combo --> AccountLoop

    AccountLoop --> Core["handle_chat_core\n(Format Detect → Translate/Passthrough → Tool Dedupe)"]
    Core --> Exec["DefaultExecutor / Bedrock SigV4 Executor\n(Proxy Pool / Relay / Retries / OAuth Refresh)"]
    Exec --> Upstream["Upstream AI Provider"]

    Upstream -->|SSE / NDJSON / AWS EventStream| Pipe["Bounded Streaming Pipe (cap 32)\nEventStream Unwrap → SseTransformer → Stall Watchdog"]
    Upstream -->|JSON| NonStream["Non-Stream Translator & Decloak"]

    Pipe --> Usage["Async Usage, USD Cost & Request Details Persistence"]
    NonStream --> Usage
    Usage --> SQLite[("SQLite v2 (WAL)\nspawn_blocking")]
```

---

## 2. Module Layout

| Module | Responsibilities |
|---|---|
| `src/main.rs` | Thin binary bootstrap: CLI parse → `RuntimeConfig` → `tracing` → `Db::open` → `MachineIdentity` → `HttpClients` → spawn `background_refresh` → `axum::serve` with graceful `SIGINT`/`SIGTERM`/API shutdown. |
| `src/cli.rs`, `src/config.rs` | Precedence-ordered configuration (`CLI flag > process env > DATA_DIR/.env > ./.env > built-in defaults`), cross-platform `DATA_DIR`, persistent `jwt-secret`, timeout & byte-size parsers. |
| `src/registry/` | Embedded provider entries, HTTP transport definitions, model tables, upstream ID/thinking-suffix resolution, and model capabilities (`vision`, `pdf`, `audioInput`, `videoInput`, `tools`, `reasoning`, `contextLength`, `maxOutputTokens`). |
| `src/pricing.rs` | Embedded pricing snapshot (`assets/pricing.json`) + SQLite user overrides; live USD cost math covering input, output, cached read, 5m/1h cache creation, reasoning tokens, and long-context tiers. |
| `src/formats.rs` | `Format` enum (`OpenAi`, `Claude`, `OpenAiResponses`, `Gemini`, `GeminiCli`, `Antigravity`, `Ollama`) and precedence-accurate format sniffing. |
| `src/translator/` | Pivot pipeline (`pipeline.rs`), shared concerns (`thinking`, `tool_call`, `params`, `client`, `usage`, `finish_reason`), format modules (`claude` cloaking/CCH signing/cache anchoring/thinking store, `openai`, `gemini`, `responses`, `session`), and all request + streaming response translators. |
| `src/executor/` | `HttpClients` (per-connection proxy, `proxyPools`, Vercel/Cloudflare/Deno/Netlify relays, dynamic SQLite global proxy, env proxy, `NO_PROXY`), `DefaultExecutor` (URL builder, auth descriptors, specialized Azure/Vertex/Gemini-CLI/GitHub Copilot/Codex/Ollama-Local handling, per-status retries, OAuth refresh), and `bedrock.rs` (AWS SigV4 signer, region SSRF validator, EventStream binary CRC32 frame decoder). |
| `src/stream/` | Incremental UTF-8 SSE line splitter (`sse.rs`), `SseTransformer` (translate & passthrough modes with usage extraction/buffering), and `pipe.rs` (bounded channel backpressure, AWS EventStream unwrapping, stall watchdog, client-disconnect cancellation). |
| `src/routing/` | Model/alias/node/combo resolution (`model.rs`), error classification & exponential backoff (`fallback.rs`), `CredentialSelector` & per-model `modelLock_*` locks (`credentials.rs`), `ComboRotationState` + Smart/Fusion orchestration (`combo.rs`), multimodal `capacity_adapter.rs`, and per-key access/quota enforcement (`key_access.rs`). |
| `src/handlers/` | `chat.rs`, `chat_core.rs`, `bypass.rs`, `non_stream.rs`, `sse_to_json.rs`, `count_tokens.rs`, `models.rs`, `embeddings.rs`, `gemini_native.rs`, `media.rs` (images, TTS, multipart STT, SSRF-hardened web fetch, web search, Ollama `/api/tags`). |
| `src/db/` | SQLite v2 initialization (`mod.rs`), v1→v2 additive upgrades & legacy JSON auto-migration (`migrate.rs`), and repositories (`settings`, `connections`, `nodes`, `combos`, `api_keys`, `kv`, `pricing`, `proxy_pools`, `usage`, `request_details`). |
| `src/auth/` | HMAC-SHA256 API keys (`api_key.rs`), persistent `machine-id` & CLI secret (`machine_id.rs`), HS256 JWT + bcrypt dashboard sessions (`session.rs`), progressive login lockout (`limiter.rs`), and proactive OAuth token refresh loop (`background_refresh.rs`). |
| `src/server/` | Axum router & path rewrites (`mod.rs`), peer-IP hygiene (`peer.rs`), `dashboardGuard` (`guard.rs`), `/api/*` handlers (`api/*`), and static SPA / `rust-embed` asset serving (`static_ui.rs`). |

---

## 3. Protocol Translation Pipeline

All cross-format translation uses **OpenAI Chat** as the canonical pivot unless a direct passthrough or specialized bridge applies:

```text
Source Request (Claude / Responses / Gemini / Ollama / OpenAI)
  │
  ├─ Native Passthrough? (e.g. Claude Code → Claude/Anthropic, Codex CLI → Codex)
  │     └─ Preserve wire shape, apply cache anchoring / thinking suffix / tool dedupe
  │
  └─ Pivot Translation
        ├─ Stage 1: Source → OpenAI Canonical (captures thinking & tool schemas)
        ├─ Stage 2: OpenAI Canonical → Target Format (applies strip list, thinking, cloaking)
        └─ Stage 3: Executor Transform & Auth Headers (Azure / Vertex / Bedrock SigV4 / Codex / Copilot)
```

### Streaming Sequence (with EventStream & Stall Watchdog)

```mermaid
sequenceDiagram
    participant C as Client
    participant G as ninerouter
    participant U as Upstream Provider
    participant DB as SQLite (spawn_blocking)

    C->>G: POST /v1/chat/completions (stream: true)
    G->>G: Resolve model/combo + select active credential
    G->>G: Translate request + sign headers (Bearer / x-api-key / AWS SigV4)
    G->>U: POST upstream (connect timeout: 60s)
    U-->>G: 200 OK (text/event-stream or application/vnd.amazon.eventstream)
    G-->>C: 200 OK (text/event-stream, Cache-Control: no-cache)

    loop Chunked Stream (bounded mpsc cap = 32)
        U-->>G: Network byte chunk
        Note over G: Stall watchdog resets (360s default)
        opt AWS Bedrock EventStream
            G->>G: Verify CRC32 & unwrap binary frame to SSE
        end
        G->>G: SseTransformer translates chunk + tracks usage
        G-->>C: Translated SSE frame
    end

    Note over G: On client disconnect, Receiver drops → task exits immediately
    G->>DB: Spawn async usage + USD cost + optional requestDetails insert
```

### Executor Resilience Hooks

- **OAuth 401/403 Refresh**: On 401/403 from an OAuth provider, `chat_core` calls `refresh_with_retry` (up to 3 attempts), persists refreshed `accessToken`/`refreshToken`/`expiresAt` into SQLite, and retries the request once transparently.
- **Claude Thinking Signature Recovery**: If Anthropic returns HTTP 400 rejecting a restored thinking block signature, `build_thinking_recovery_body` forgets the stale cached turn from `claude_thinking_store` and retries once without restored blocks.
- **Antigravity Bare 429 Prompt Rejection Recovery**: If Antigravity returns a bare `429 RESOURCE_EXHAUSTED` with no `details` array, `chat_core` retries once with `systemInstruction.parts` moved into the first user turn; if still rejected, returns request-scoped HTTP `400` so the account is not wrongly locked and combos advance to the next model.
- **AWS Bedrock SigV4 & EventStream**: Validates regions against `^[a-z0-9][a-z0-9-]{0,30}$` (preventing hostname injection), double-encodes model paths per SigV4 spec, supports `bedrock` (Claude wire + `anthropic_version: bedrock-2023-05-31`) and `bedrock-xai` (OpenAI wire), and incrementally verifies IEEE CRC32 preludes/trailers on streaming EventStream frames.

---

## 4. Routing, Combos & Capacity Adapter

1. **Multi-Account Selection (`CredentialSelector`)**:
   - Supports `fill-first` (lowest priority number first) and sticky `round-robin` (`stickyRoundRobinLimit`, default 3).
   - Respects connection-level `rateLimitedUntil` and per-model locks (`modelLock_<model>`), Azure pool deployment filters, and Codex `enabledModels` allowlists.
   - Exponential backoff on quota/429 errors (`2s * 2^(level-1)` up to 5 min); request-scoped 4xx errors never evict healthy credentials.
2. **Combo Strategies (`src/routing/combo.rs`)**:
   - `fallback`: Tries seats sequentially, failing over on account errors, request-scoped rejections, or HTTP 200 zero-content JSON responses.
   - `round-robin`: Rotates seats across requests with configurable sticky count (`comboStickyRoundRobinLimit`).
   - `smart`: Invokes configured `routerModel` (default `oc/jev-1.13-free`) to select the optimal model for the prompt, with 2-hour session stickiness (`strict`, `smart`, `smart-switch-70/90`, `per-turn`) to preserve upstream prompt caches.
   - `fusion`: Fans out in parallel to all panel models (forcing `stream: false`, stripping `tools`/`tool_choice`, and flattening historical tool calls to prose), then invokes `judgeModel` with the client's original stream/tools settings to synthesize one authoritative response.
3. **Capacity Adapter (`src/routing/capacity_adapter.rs`)**:
   - Scans only the **trailing user turn** for required hard modalities (`vision`, `pdf`, `audioInput`, `videoInput`).
   - Reorders combo models so capable models run first (`autoSwitch: true`); when `settings.capacityAdapter.enabled` is true and no target model supports the required modality, prepends capable models from the adapter pool and trims middle history (`strip_history_for_context`) to fit 80% of the adapter model's context window.
4. **Proactive Background Token Refresh (`src/auth/background_refresh.rs`)**:
   - Starts 10 seconds after boot and sweeps active OAuth connections every 5 minutes (`BG_REFRESH_INTERVAL_MS`).
   - Refreshes tokens expiring within 30–45 minutes with sequential staggering (`BG_REFRESH_DELAY_MS` default 1.5s; `BG_REFRESH_GOOGLE_DELAY_MS` default 12s for `antigravity`/`gemini-cli`). Exits cleanly on `shutdown_notify`.

---

## 5. Concurrency, Memory Safety & Security Model

- **Zero Unsafe / Zero Runtime Panics**: `#![forbid(unsafe_code)]` and clippy denial of `unwrap_used`, `expect_used`, `panic`, `todo`, and `unimplemented` across all non-test code.
- **No Locks Held Across `.await`**: All `std::sync::Mutex` locks (credential selector, rotation maps, thinking store, login limiter, SQLite handle) cover short synchronous critical sections only. All SQLite queries run inside `tokio::task::spawn_blocking`.
- **Bounded Streaming & Graceful Shutdown**: Streaming uses bounded channels (capacity 32) for backpressure and cancels upstream reads immediately when clients disconnect. `SIGINT`, `SIGTERM`, and `POST /api/shutdown` drain active requests cleanly.
- **Security Boundaries (`src/server/guard.rs`, `src/server/peer.rs`)**:
  - Socket-derived peer IP; `X-Forwarded-For` / `X-Real-IP` / `Forwarded` are ignored unless the TCP peer is loopback **and** `TRUST_PROXY=true`.
  - Deny-by-default on `/api/*`: requires a valid HS256 `auth_token` cookie, `x-9r-cli-token`, or `requireLogin=false` (local loopback only).
  - Remote login with the untouched default password (`123456`) is rejected with HTTP `403 mustChangePassword`.
  - Progressive in-memory login lockout (`5` failures → `30s`, `2m`, `10m`, `30m`).
  - `/v1/web/fetch` enforces DNS + IP SSRF validation rejecting loopback, RFC 1918 private, CGNAT, ULA, and link-local/cloud metadata (`169.254.169.254`) addresses, with redirects disabled.
  - All secrets are wrapped in `secret::Secret` (redacted `Debug`/`Display`), stripped from `/api/providers` responses, and filtered out of `requestDetails` headers.

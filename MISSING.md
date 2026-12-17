# MISSING.md — Deep Parity Audit & Implementation Status: `decolua/9router` vs `9router-rs`

This document tracks the line-by-line gap audit comparing the unmodified reference repository (`./_reference_9router`) against the Rust rewrite (`src/`), along with the implementation status of every identified item.

## Executive Summary (Post-Implementation Status)

| Subsystem | Reference Total | Implemented in Rust | Environment-Gated / Deferred |
|---|---:|---:|---:|
| **Web Dashboard & Public Pages (`src/app/**/page.js`)** | 26 | 26 *(strict 1:1 SvelteKit 5 + Tailwind port embedded via `rust-embed`, zero invention)* | 0 |
| **API Routes (`src/app/api/**/route.js`)** | 176 | 176 *(0 missing routes, 0 HTTP method gaps verified by `route_diff.py`)* | 0 missing routes *(headed browser login & privileged port-443 MITM report clean structured guidance)* |
| **Translators & Transformers (`open-sse/translator`, `transformer`)** | 25 | 25 *(OpenAI, Claude, Gemini, GeminiCli, Antigravity, Vertex, OpenAI Responses, Ollama, Kiro, Cursor, CommandCode)* | 0 |
| **Translation Concerns & Utils** | 17 | 17 *(modality stripping, SSRF image prefetch, Codex schema cleaning, Ollama NDJSON + chunked tool calls, OpenCode fingerprint + passthrough restore, XML tag blocks / webTools, Cline envelope, REA allow, 9-filter RTK / Caveman / Ponytail / CustomPromptPairs, 8-file translator debug logger)* | 0 |
| **Provider Executors (`open-sse/executors/`)** | 41 | 38 *(all native HTTP, AWS SigV4/EventStream, RS256 Vertex SA/ADC, HMAC-SHA256 iFlow, OpenRouter/Vertex Veo video, ConnectRPC/gRPC-web/PoW primitives & OAuth refreshers)* | 3 *(Playwright headless-browser `*-web` automation, `wreq-js` TLS JA3 impersonation, local binary subprocess executors)* |
| **Core & Media Handlers (`open-sse/handlers/`)** | 10 | 10 *(Chat, Streaming, Non-Stream, Models, Count Tokens, Embeddings, System One, Video Generation, Multi-Provider Image/TTS/Voices/STT, Expanded 15-Provider Search & 6-Provider Fetch)* | 0 |
| **Provider Live Usage Fetchers & Reset Grants** | 36 | Native Rust fetcher + stale-429 release + Claude/Codex reset grants + event-driven SSE stream & live ring buffer | 0 |
| **Interactive OAuth & Enterprise SSO** | 33 OAuth + 7 SSO | Dynamic PKCE/device-code/8 loopback callback proxies/pure-Rust P-256 DPoP ES256 engine + all 20 static/auto-import routes + full OIDC & SAML 2.0 SSO | 0 |
| **Database Schema & KV Scopes** | 11 tables / 5 KV | 11 tables / 5 KV + column-before-index upgrade, WAL-safe `backup_db_lite` excluding `requestDetails`, transactional `add_custom_model` merge, `mitmAlias` KV, connection cleanup | 0 |
| **Host CLI Tools Config Writers, MCP Bridge & CLI Subcommands** | 29 routes + 3 subcommands | All 29 routes (refactored into 10 dedicated submodules) + `ninerouter connect`, `show`, `xai video`, `-v`, `launcher.pid`, `0.0.0.0` warning | 0 |

---

## P0 — Critical Bugs, Security Gaps & Active Protocol Failures (ALL FIXED)

- [x] **P0-1 · `reqwest` decompression enabled (`gzip`, `deflate`, `brotli`, `zstd`) + `flate2`** (`Cargo.toml`)
- [x] **P0-2 · GitHub Copilot refresh preserves durable GitHub OAuth `accessToken`** (`src/executor/default.rs`, `src/auth/background_refresh.rs`, `src/handlers/chat_core.rs`) — stores short-lived token under `providerSpecificData.copilotToken` + `copilotTokenExpiresAt` with full Copilot headers & 2-stage refresh.
- [x] **P0-3 · Capacity Adapter nested schema + `roundRobin` + `filter_adapter_models` + `200_000` default context window** (`src/routing/capacity_adapter.rs`, `src/routing/key_access.rs`, `src/handlers/chat.rs`).
- [x] **P0-4 · Antigravity `/v1internal:streamGenerateContent?alt=sse` URL, headers, envelope wrap & Google OAuth `client_secret` refresh** (`src/executor/default.rs`).
- [x] **P0-5 · Bedrock `transform_bedrock_request` unconditionally sets `"anthropic_version": "bedrock-2023-05-31"`** (`src/executor/bedrock.rs`).
- [x] **P0-6 · Masked `apiKey` → `apiKeyMasked` in `GET /api/usage/history`** (`src/db/usage.rs`).
- [x] **P0-7 · `POST /api/auth/login` SSO-only `403` lockout + `saml_state` logout clear + `oidcSub` in `SessionClaims`** (`src/server/api/auth.rs`, `src/auth/session.rs`).
- [x] **P0-8 · `TRUST_PROXY` env var wired into `PeerInfo::from_request_with_trust_proxy`** (`src/server/peer.rs`, `src/server/guard.rs`).
- [x] **P0-9 · Forced-SSE-to-JSON idle timeout (`504`), empty Content-Type tolerance for Responses upstreams, and verbatim native Responses JSON preservation** (`src/handlers/chat_core.rs`, `src/handlers/sse_to_json.rs`).
- [x] **P0-10 · Streaming Claude `thinking_delta` + `signature_delta` tee & capture** (`src/stream/transform.rs`).
- [x] **P0-11 · Native Ollama `/api/chat` NDJSON response transform** (`src/stream/ollama.rs`, `src/handlers/chat.rs`).
- [x] **P0-12 · Fusion Combo `FuturesUnordered` quorum + `stragglerGraceMs` early finish & nested `fusionTuning` parsing** (`src/routing/combo.rs`, `src/handlers/chat.rs`).
- [x] **P0-13 · Combo streaming SSE empty-content failover honoring `EMPTY_PEEK_DEADLINE_MS`** (`src/routing/combo.rs`).
- [x] **P0-14 · Concurrent OAuth refresh lock, 10s `dedupRefresh` cache, DB pre-refresh reload, fatal `invalid_grant` stop, stagger jitter & `DISABLE_BACKGROUND_TOKEN_REFRESH`** (`src/executor/refresh_lock.rs`, `src/executor/default.rs`, `src/auth/background_refresh.rs`).
- [x] **P0-15 · `GET /v1`, `GET /v1/v1`, `GET /api/v1` models list + Gemini-native `GET /v1beta/models` + `/v1/models/{kind}` slugs & `404 model_not_found`** (`src/server/mod.rs`, `src/handlers/models.rs`).

---

## P1 — Core Gateway, Translators, Routing, Streaming & Media Parity

### 1.1 Translators & Translation Concerns
- [x] **Kiro Translators & Conversation Reconciler** (`src/translator/request/openai_to_kiro.rs`, `src/translator/response/kiro_to_openai.rs`, Kiro EventStream in `src/executor/bedrock.rs`)
- [x] **Cursor Translators** (`src/translator/request/openai_to_cursor.rs`, `src/translator/response/cursor_to_openai.rs`)
- [x] **CommandCode Translators (AI SDK v5 NDJSON)** (`src/translator/request/openai_to_commandcode.rs`, `src/translator/response/commandcode_to_openai.rs`)
- [x] **Pre-Translation Concerns & Utilities**:
  - [x] `strip_unsupported_modalities` (`src/translator/concerns/modality.rs`)
  - [x] SSRF-safe `prefetch_remote_images` / `fetch_image_as_base64` (`src/translator/concerns/prefetch.rs`)
  - [x] `apply_rea_allow`, `find_tag_blocks`, `unwrap_cline_envelope`, `apply_opencode_fingerprint_tools`, `serialize_tools_to_prompt` / `parse_tool_calls_from_text` (`src/translator/concerns/web_tools.rs`)
  - [x] `clean_codex_schema` / `normalize_codex_tools` (`src/translator/concerns/codex_schema.rs`)
  - [x] `transform_response_to_ollama` (`src/stream/ollama.rs`)

### 1.2 Token Savers, Prompt Modifiers & Pipeline Middleware
- [x] **RTK Tool-Result Compression, Caveman, Ponytail, Custom Prompt Pairs & `X-9Router-Token-Saver: off`** (`src/rtk/mod.rs`, wired in `src/handlers/chat.rs`)
- [x] **7-Stage Request File Debug Logger** (`src/telemetry.rs::write_translator_stage_log` under `<dataDir>/logs/translator/` when `ENABLE_REQUEST_LOGS` is enabled)
- [x] **Live Pending Request Tracker, 200-Entry Ring Buffer & Event-Driven SSE** (`src/telemetry.rs::LiveEventHub`, `src/state.rs`, `src/handlers/chat_core.rs`)
- [x] **Observability Config & TTFT** (`OBSERVABILITY_MAX_RECORDS`, `OBSERVABILITY_MAX_JSON_SIZE`, `settings.observabilityMaxRecords`, `ttftMs`)

### 1.3 Specialized Provider Executors
- [x] **Tier 1 Native Wire Executors** (`src/executor/providers.rs`, `src/executor/default.rs`): GitHub Copilot (`/v1/messages` Claude routing + message sanitization), Vertex / Vertex Partner (RS256 SA JWT + ADC OAuth refresh), Codex / ChatGPT / Grok CLI (`normalize_codex_tools`, `ChatGPT-Account-ID`, `/compact`, `x-grok-turn-idx`), Kiro (AWS EventStream + identity headers + IDC/external_idp/social refresh), CommandCode (`/alpha/generate` + session header), CodeBuddy CN/Intl (WAF prompt neutralization + code `6004` → `429` + `X-Refresh-Token` refresh), iFlow (HMAC-SHA256 signing + `stream_options`), Kimi (platform API key transport switch), Mistral (`metadata.call_source = "vibe_code"`), MiniMax Code (`402/403` quota → `429` + single-use refresh), MiMo Free (bootstrap JWT + marker), OpenCode/Go/Zen (v2 UA + `ses_` session + fingerprint tools + refresh), Trae (`Cloud-IDE-JWT` + refresh), Nous (refresh + agent-key mint).
- [x] **Tier 2 Binary RPC / Interactions / PoW Wire Support** (`src/executor/providers.rs`): Cursor ConnectRPC gzip/protobuf framing + checksum, Windsurf gRPC-web framing, Google AI Plan Interactions body transform + billing fence, SHA-256 PoW solver for DeepSeek Web.
- [ ] **Tier 3 Optional External Browser Automation (Deferred by Design)** — `chatgpt-web` Playwright fallback, `gemini-web`, `muse-web` require an external headless Chromium/Playwright browser driver outside the standalone Rust binary; direct API/OAuth/cookie providers are fully native.

### 1.4 System One, Video, Search, Fetch, Image, TTS & STT Media Endpoints
- [x] **System One** — `POST /v1/systemone`, `/api/v1/systemone`, `/systemone` (`src/handlers/systemone.rs`) + native Smart Combo System One routing in `src/handlers/chat.rs`.
- [x] **Video Generation API** — `POST /v1/videos/{generations,edits,extensions}`, `GET /v1/videos/{id}` & `/api/v1/videos/*` (`src/handlers/video.rs`) with 401/403/429-only rotation & `x-9router-connection-id`.
- [x] **Embeddings Minor Parity** — NVIDIA `input_type`, Copilot headers, `OLLAMA_HOST`, custom `embeddingConfig.headers` (`src/handlers/embeddings.rs`).
- [x] **Multi-Provider Image Generation Adapters** (`src/handlers/media_adapters.rs`) — OpenAI/compat, Gemini (`:predict`/`:generateContent`), Stability AI, BFL, Fal AI, HuggingFace, Cloudflare AI, SD WebUI, ComfyUI, RunwayML + 401/403 refresh, failover & binary output.
- [x] **Multi-Provider TTS & Voices API** (`src/handlers/media_adapters.rs`) — OpenAI, ElevenLabs, Deepgram, Gemini (PCM→WAV), MiniMax (hex), Google TTS, Cartesia, Fish Audio, PlayHT, Inworld, HuggingFace, Self-Hosted + `GET /v1/audio/voices` + all 6 `/api/media-providers/tts/*` routes.
- [x] **Multi-Provider STT Adapters** (`src/handlers/media_adapters.rs`, `src/handlers/media.rs`) — OpenAI/Groq/compat multipart, Deepgram binary, AssemblyAI upload+poll, ElevenLabs `xi-api-key`, Gemini `inline_data`, HuggingFace ASR.
- [x] **Expanded 15-Provider Web Search & 6-Provider Web Fetch** (`src/handlers/media_adapters.rs`, `src/handlers/media.rs`) — Tavily Bearer auth, Brave, Exa, Serper, Perplexity, Jina AI, Google PSE, SearXNG (`SEARXNG_URL`), You.com, Linkup, SearchAPI, DeSearch, Xquik, TinyFish, Ollama Search, GLM + Firecrawl/Jina/Tavily/Exa/TinyFish/Ollama fetch dispatch with SSRF-safe HTTP fallback.
- [x] **Responses Compact & Gemini Native Audio Passthrough** (`src/handlers/media.rs`, `src/handlers/gemini_native.rs`).

---

## P2 — Management, Auth/SSO, OAuth, Live Usage & Translator APIs (ALL IMPLEMENTED)

### 2.1 Enterprise SSO (OIDC + SAML)
- [x] `GET /api/auth/oidc/start`, `GET /api/auth/oidc/callback` (Discovery + PKCE S256 + remote JWKS RS256/ES256 verification), `POST /api/auth/oidc/test` (auth-gated) (`src/server/api/sso.rs`)
- [x] `GET /api/auth/saml/start` (deflate+base64 AuthnRequest), `POST /api/auth/saml/acs` (rate-limited, `InResponseTo` + X.509 cert check), `GET /api/auth/saml/metadata`, `POST /api/auth/saml/test` (auth-gated) (`src/server/api/sso.rs`)
- [x] Clear `saml_state` on logout & `oidcSub` in `SessionClaims` (`src/server/api/auth.rs`, `src/auth/session.rs`)

### 2.2 OAuth Interactive Flows, Token Imports & Refresh
- [x] Dynamic `GET, POST /api/oauth/{provider}/{action}` engine (`authorize`, `exchange`, `device-code`, `poll`, `start-proxy`, `stop-proxy`, `poll-status`, `register-session`, `manual-code`, `ide-status`, `lease-status`, `reconnectConnectionId`) with ephemeral local loopback callback server (`src/server/api/oauth_engine.rs`)
- [x] All static & local-only auto-import OAuth routes (`grok-cli/bulk-import`, `kiro/import-cli-proxy`, `kiro/social-{authorize,exchange}`, `xiaomi-mimo/{api-key,login/start,login/status}`, `GET /api/oauth/{provider}/auto-import`, upgraded `codex/bulk-import` & `GET+POST cursor/import`) (`src/server/api/oauth_import.rs`)
- [x] All provider-specific OAuth refresh handlers (`vertex` SA/ADC, `codex` JSON, `chatgpt`, `codebuddy-cn`/`intl`, `trae`, `minimax-code`/`global`, `opencode-go`/`zen`, `nous`, `kiro` IDC/external_idp/social, `antigravity`, `gemini-cli`) (`src/executor/providers.rs`, `src/executor/default.rs`)

### 2.3 Live Provider Quota Fetchers & Usage Endpoints
- [x] `GET /api/usage/{connectionId}` (20+ upstream provider quota fetchers + `releaseRateLimitFromUsage`), `POST /api/usage/{connectionId}/claude-reset`, `GET, POST /api/usage/{connectionId}/codex-reset-credits` (`src/server/api/usage_live.rs`)
- [x] `GET /api/usage/logs`, `GET /api/usage/request-logs`, event-driven `GET /api/usage/stream`, `GET /api/usage/chart?period=...` (+ `?days=`), `GET /api/usage/providers` (`{ providers, items }`) (`src/server/api/usage_live.rs`, `src/server/api/misc.rs`)

### 2.4 Management, Models, Providers & Translator Endpoints
- [x] `GET, PUT /api/models`, `GET, POST /api/models/catalog-sync` (`src/server/api/models_mgmt.rs`)
- [x] `GET /api/providers/{id}/models`, `POST /api/providers/{id}/test-models`, `GET /api/providers/client`, `GET /api/providers/kilo/free-models`, `GET /api/providers/suggested-models`, kind-dispatched `POST /api/models/test` (`src/server/api/providers_ext.rs`)
- [x] Upgraded `GET, PUT /api/providers/{id}/overrides` (alias resolution + blocklist validation + `{ headers, builtinHeaders }`) & `proxyPoolId` / `cookie` support on `POST /api/providers` (`src/server/api/providers.rs`)
- [x] Upgraded `POST /api/translator/translate` + `GET, DELETE /api/translator/console-logs`, `GET /api/translator/console-logs/stream`, `GET /api/translator/load`, `POST /api/translator/save`, `POST /api/translator/send` (`src/server/api/translator.rs`)
- [x] Cached `GET /api/version` + DB repo parity (`backup_db_lite`, transactional `add_custom_model` merge, `mitmAlias` KV helpers, `delete_provider_connections_by_provider`, `cleanup_provider_connections`) (`src/server/api/misc.rs`, `src/db/`)

---

## P3 — Host CLI-Tools, MCP Bridge, CLI Subcommands & Auxiliary Integrations (IMPLEMENTED)

- [x] **Host CLI Tool Config Writers (all 27 routes)** — `GET /api/cli-tools/all-statuses`, all 19 `*-settings` routes (`GET`/`POST`/`PATCH`/`DELETE`), `codex-profiles`, `hermes-profiles`, `cowork-mcp-registry`, `cowork-mcp-tools`, `antigravity-mitm` & `antigravity-mitm/alias` (`src/server/api/cli_tools.rs`)
- [x] **Local-Only MCP Stdio-to-SSE Bridge** — `GET /api/mcp/{plugin}/sse` & `POST /api/mcp/{plugin}/message` (`src/server/api/mcp.rs`)
- [x] **Serverless Proxy Pool Deployers** — `POST /api/proxy-pools/{cloudflare,deno,netlify,vercel}-deploy` (`src/server/api/proxy_deploy.rs`)
- [x] **Auxiliary Managers** — Tunnel & Tailscale (`/api/tunnel/*`), Headroom (`/api/headroom/*`), pxpipe (`/api/pxpipe/*`), `/api/providers/web-login`, `/api/version/update` (`src/server/api/aux_services.rs`)
- [x] **CLI Subcommands & Runtime Operations** — `ninerouter connect`, `ninerouter show [--json]`, `ninerouter xai video`, `-v` version alias, `<dataDir>/launcher.pid` lifecycle file, `0.0.0.0` LAN warning, and all env vars (`REQUIRE_API_KEY`, `OBSERVABILITY_*`, `SEARXNG_URL`, `DISABLE_BACKGROUND_TOKEN_REFRESH`, `STRICT_SSL`, `SHUTDOWN_SECRET`) (`src/cli.rs`, `src/config.rs`, `src/main.rs`)

---

## Static Assets, Images & Brand Icons (IMPLEMENTED)

- [x] **All reference `public/` assets embedded in the binary** — every one of the 218 files under `_reference_9router/public/` (172 provider/model logos in `/providers/*.png|svg`, `/favicon.svg`, `/icons/icon-{192,512}.svg`, `/backgrounds/wallpaper{,-dark}.svg`, 34 `/i18n/literals/*.json`, `/sw.js`, `file/globe/next/vercel/window.svg`) plus `src/app/favicon.ico` copied byte-for-byte into `web/static/` → `ui/` → `rust-embed`; `src/app/manifest.js` served as `/manifest.webmanifest` (`application/manifest+json`).
- [x] **Next.js `public/` & API 404 serving semantics** — missing file-like paths and unmatched `/api/*`, `/v1/*`, `/v1beta/*` paths return `404` (no SPA HTML masquerading as an image or JSON endpoint), 1-day `Cache-Control` on brand assets, `immutable` on `/_app/immutable/*` (`src/server/static_ui.rs`).
- [x] **Provider & model icon resolution** — `src/shared/utils/providerIcon.js` `ICON_ALIASES` plus compatible-node marks ported to both Rust (`src/server/icons.rs`, surfaced on the documented Rust-only `GET /api/public/status` endpoint) and the 1:1 SvelteKit UI (`web/src/lib/shared/utils/providerIcon.js`, `ProviderIcon.svelte`).
- [x] **Source-faithful 26-page SvelteKit dashboard** — All 26 pages from `_reference_9router/src/app/**` (Landing, Login, Status, Docs, Endpoint, Providers/New/Detail, Combos, Usage, Quota, CLI Tools, Profile, Proxy Pools, Token Saver, Translator, Console Log, MITM, PXPIPE, Media Providers) ported 1:1 into `web/src/routes/**` and compiled into `ui/`.
- [x] **Verified** — `267/267` Rust unit, golden, asset, compat, deep-parity, remaining-parity, and integration tests passing; `svelte-check` 0 errors; `route_diff.py` confirms 0 missing API routes and 0 method gaps.

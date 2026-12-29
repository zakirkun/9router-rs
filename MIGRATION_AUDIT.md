# MIGRATION_AUDIT.md — 9router (JS/Next.js) → ninerouter (Rust)

Reference: `https://github.com/decolua/9router` cloned (depth 1) into `./_reference_9router`
(package `9router-app` v0.6.3, CLI package `9router`). This document is the Phase‑1 audit and
the running log of every design decision, trade‑off and parity gap for the Rust rewrite.

---

## 1. What the reference is

9Router is a **local AI routing gateway + Next.js dashboard**. It exposes OpenAI/Anthropic/
Gemini/Responses‑compatible endpoints (`/v1/*`, `/v1beta/*`) and routes traffic across ~150
upstream provider definitions with request/response format translation, model‑combo fallback,
multi‑account fallback with per‑model cooldown locks, OAuth/API‑key credential management,
token refresh, usage tracking and an optional cloud sync.

### Size (non‑UI JavaScript, measured)

| Area | Files | Lines |
|---|---:|---:|
| `open-sse/executors` | 68 | 21 568 |
| `open-sse/services` | 70 | 13 049 |
| `open-sse/translator` | 55 | 10 838 |
| `open-sse/providers` (registry + caps + pricing) | 169 | 10 572 |
| `open-sse/handlers` | 67 | 8 016 |
| `open-sse/utils` | 41 | 7 795 |
| `open-sse/{config,rtk,shared,lib,transformer}` | 66 | 7 337 |
| `src/sse` (app glue) | 19 | 3 687 |
| `src/lib` (DB, auth, network, oauth…) | 140 | 17 089 |
| `src/app/api` (182 route handlers) | 182 | 17 501 |
| `src/app` incl. React dashboard | 304 | 51 190 |
| `src/shared`, `src/mitm`, `src/store` | 122 | 16 902 |
| `cli/src` (npm launcher/tray) | 23 | 5 987 |
| `tests/unit` (vitest) | 485 | 61 655 |

≈150 k lines of runtime JS excluding the React UI and tests.

### Runtime, entrypoints, build

* Node ≥ 20.18 (`.nvmrc`), Next.js 16 (App Router, `output: "standalone"`), React 19.
* `custom-server.js` wraps Next's HTTP server: derives the client IP from the TCP socket, strips
  attacker‑controlled `X-Forwarded-For`/`x-9r-*` headers, stamps `x-9r-real-ip` +
  per‑process `x-9r-peer-token`, sets `x-9r-via-proxy` when forwarding headers were present,
  downgrades `h2c` upgrades, starts the background token refresher.
* `next.config.mjs` rewrites: `/v1/v1/:p*→/api/v1/:p*`, `/v1/v1→/api/v1`, `/codex/:p*→/api/v1/responses`,
  `/responses→/api/v1/responses`, `/systemone→/api/v1/systemone`, `/v1beta/:p*→/api/v1beta/:p*`,
  `/v1beta→/api/v1beta`, `/v1/:p*→/api/v1/:p*`, `/v1→/api/v1`. Body limit
  `NINEROUTER_PROXY_CLIENT_MAX_BODY_SIZE` (default `128mb`).
* `src/proxy.js` + `src/dashboardGuard.js` = Next middleware (auth gate, see §5).
* Dockerfile: node:22‑alpine multi‑stage, `PORT=20128 HOSTNAME=0.0.0.0 DATA_DIR=/app/data`,
  `node custom-server.js`, `su-exec` to user `node`.
* CLI (`cli/cli.js`, npm `9router`): `-p/--port` (20128), `-H/--host` (0.0.0.0), `-n/--no-browser`,
  `-l/--log`, `-t/--tray`, `--skip-update`, `-h/--help`, `-v/--version`; subcommands
  `xai video`, `connect <url>`, `show`. Spawns the standalone server, manages PID file, tray,
  auto‑update, cloudflared tunnel.

---

## 2. End‑to‑end request lifecycle (`POST /v1/chat/completions`, `/v1/messages`, `/v1/responses`)

1. **Middleware** (`dashboardGuard.proxy`): `/v1*`, `/api/v1*`, `/v1beta*`, `/codex*`, `/responses`
   are “public LLM API”. Allowed if the request is local (loopback peer, no proxy hop, loopback
   `Origin` if present), or carries the CLI token header `x-9r-cli-token`, or a valid API key
   (`Authorization: Bearer`, `x-api-key`, `x-goog-api-key`, `?key=`). Otherwise
   `401 {"error":"API key required for remote API access"}`.
2. **Route** (`src/app/api/v1/{chat/completions,messages,responses}/route.js`): `OPTIONS` → CORS
   (`*`, `GET, POST, OPTIONS`, `*`); `POST` → `handleChat`.
3. **`src/sse/handlers/chat.js` `handleChat`**
   * parse JSON (`400 Invalid JSON body`), strip `[1m]` context marker from model,
     Claude‑Code compaction model override header, session identity.
   * `settings.requireApiKey` → `401 Missing API key` / `401 Invalid API key`
     (key must exist, be active and not expired).
   * missing model → `400 Missing model`; per‑key access allow list → `403`.
   * bypass handler (warm‑up / title‑generation short‑circuit, `ccFilterNaming`).
   * **combo** (`model` without `/` matching a combo name) → `handleComboChat`
     (`fallback` | `round-robin` sticky | `smart` | `fusion`), per‑combo strategy in
     `settings.comboStrategies[name]`.
   * capacity adapter (vision/pdf/audio auto‑switch) for single models.
   * `handleSingleModelChat`: `getModelInfo` → `{provider, model}`; account loop:
     `getProviderCredentials(provider, excluded, model)` → `checkAndRefreshToken` →
     `handleChatCore` → on failure `markAccountUnavailable` (+cooldown lock
     `modelLock_<model>` in the connection row) and retry next account; all locked →
     `503 {"error":{"message":"[p/m] … (reset after Xs)"}}` + `retry-after`; none →
     `404 No active credentials for provider: X`.
4. **`open-sse/handlers/chatCore.js` `handleChatCore`**
   * source format = endpoint (`/v1/responses`→`openai-responses`, `/v1/messages`→`claude`,
     chat + `input[]`→`openai`) else body sniffing (`detectFormat`).
   * target format: per‑model `targetFormat`/`supportedFormats`, multi‑endpoint `transports[]`
     matching the source format, else provider `format`; `openai-compatible-*` nodes use
     `apiType` (`chat`|`responses`), `anthropic-compatible-*` → `claude`.
   * provider‑level thinking override, upstream model id resolution (tier suffix `(high)`),
     streaming decision (`body.stream !== false`, `forceStream`, `Accept: application/json`).
   * native passthrough (Claude Code → claude/anthropic family, Codex → codex …) or
     `translateRequest(source→openai→target)` + tool dedupe + token savers (RTK, headroom,
     caveman, ponytail, custom prompt, pxpipe – all fail‑open).
   * `executor.execute()` with connect timeout (`FETCH_CONNECT_TIMEOUT_MS`, 60 s) and status
     retry table (`502×3/3s, 503×3/2s, 504×2/3s, 429×0`, provider overrides), multi‑URL fallback.
   * 401/403 → `refreshCredentials` (×3) → retry once.
   * upstream error → `parseUpstreamError` → `createErrorResult(status, "[status]: msg")`.
   * forced SSE→JSON (provider forces streaming but client wants JSON), non‑streaming
     translation, or streaming transform (`utils/stream.js`) with stall watchdog
     (`STREAM_STALL_TIMEOUT_MS` 360 s) and terminal error frames.
5. **Usage**: `extractUsage`/`mergeUsage`/`estimateUsage` (+2000 token buffer on client‑visible
   usage), `usageHistory` row, request log line, request details (observability).

### Combo + account fallback decision table (`open-sse/config/errorConfig.js`)

Rules evaluated top→bottom; text rules match a lower‑cased substring of the error message:

| Rule | Effect |
|---|---|
| provider‑scoped text rules (codex/codebuddy‑intl/nvidia) | fixed cooldown / backoff / model‑scoped |
| `no credentials` | 2 min |
| `request not allowed` | 5 s |
| `improperly formed request` | 2 min |
| `rate limit`, `too many requests`, `rate_limit_exceeded`, `tokens per minute`, `requests per minute`, `exceeded your current quota`, `quota exceeded`, `insufficient credit`, `credit balance is too low`, `capacity`, `overloaded` | exponential backoff (2 s·2^(level‑1), max 5 min, level ≤ 15) |
| status 401/402/403/404 | 2 min |
| status 429 | backoff |
| other 4xx (not 401/402/403/429) | **request‑scoped**: no fallback, no cooldown (combo still advances) |
| anything else | transient 30 s |

Provider‑reported resets (`resetsAtMs`) override and are capped at 30 min except
`antigravity`/`claude`. GitHub “additional usage limit” 402 locks the whole account until the
next UTC month.

Account selection: `fill-first` (priority order) or `round-robin` with sticky limit
(`providerStrategies[id].stickyRoundRobinLimit` → `settings.stickyRoundRobinLimit` → 3),
guarded by a global selection mutex. Locks are flat fields `modelLock_<model>` /
`modelLock___all` holding ISO expiry timestamps inside the connection `data` JSON.

---

## 3. External compatibility contracts

### HTTP surface (LLM)

| Path | Method | Notes |
|---|---|---|
| `/v1/chat/completions` | POST, OPTIONS | OpenAI chat; also accepts Claude/Gemini/Responses bodies (auto‑detected) |
| `/v1/messages` | POST, OPTIONS | Anthropic Messages |
| `/v1/messages/count_tokens` | POST, OPTIONS | char/4 estimate `{"input_tokens":N}`; invalid JSON → `400 {"error":"Invalid JSON body"}` |
| `/v1/responses` (+`/codex/*`, `/responses`) | POST, OPTIONS | OpenAI Responses API |
| `/v1/models`, `/v1` | GET, OPTIONS | `{"object":"list","data":[…]}` |
| `/v1/embeddings` | POST, OPTIONS | OpenAI embeddings |
| `/v1beta/models`, `/v1beta/models/{model}:{generateContent|streamGenerateContent}` | GET/POST | Gemini native |
| `/v1/audio/*`, `/v1/images/*`, `/v1/videos/*`, `/v1/search`, `/v1/web/fetch`, `/v1/systemone` | various | media/search modalities |

Error envelope (`buildErrorBody`): `{"error":{"message","type","code"}}` with
`400 invalid_request_error/bad_request`, `401 authentication_error/invalid_api_key`,
`402 billing_error/payment_required`, `403 permission_error/insufficient_quota`,
`404 invalid_request_error/model_not_found`, `406 …/model_not_supported`,
`429 rate_limit_error/rate_limit_exceeded`, `500/502/503/504 server_error/…`; other ≥500 →
`server_error/internal_server_error`, other 4xx → `invalid_request_error/""`.
All error responses carry `Access-Control-Allow-Origin: *`. Streaming responses use
`Content-Type: text/event-stream`, `Cache-Control: no-cache`, `Connection: keep-alive`,
`Access-Control-Allow-Origin: *`. Upstream headers `retry-after`, `x-should-retry` and
`anthropic-ratelimit-*` are forwarded.

### Management API (dashboard)

`/api/health` (`{"ok":true}`), `/api/version`, `/api/init`, `/api/auth/{login,logout,status}`,
`/api/settings` (GET/PATCH), `/api/settings/require-login`, `/api/keys` + `/api/keys/[id]`,
`/api/providers` + `/api/providers/[id]` (+test/models), `/api/provider-nodes(+/[id])`,
`/api/combos(+/[id])`, `/api/models/alias`, `/api/models/custom`, `/api/models/disabled`,
`/api/pricing`, `/api/usage/*`, `/api/oauth/[provider]/[action]`, `/api/cli-tools/*`,
`/api/tunnel/*`, `/api/translator/*`, `/api/proxy-pools/*`, … (182 handlers).

### Environment variables

`PORT` (20128), `HOSTNAME` (0.0.0.0), `DATA_DIR` (Windows `%APPDATA%\9router`, else `~/.9router`),
`JWT_SECRET` (else persisted `DATA_DIR/jwt-secret`), `INITIAL_PASSWORD` (`123456`),
`API_KEY_SECRET` (`endpoint-proxy-api-key-secret`), `MACHINE_ID_SALT` (`endpoint-proxy-salt`),
`AUTH_COOKIE_SECURE`, `TRUST_PROXY`, `ENABLE_REQUEST_LOGS`, `BASE_URL`/`NEXT_PUBLIC_BASE_URL`,
`CLOUD_URL`/`NEXT_PUBLIC_CLOUD_URL`, `HTTP(S)_PROXY`/`ALL_PROXY`/`NO_PROXY` (+lowercase),
`FETCH_CONNECT_TIMEOUT_MS` (60000), `STREAM_STALL_TIMEOUT_MS` (360000),
`STREAM_FIRST_CHUNK_TIMEOUT_MS` (200000), `RESPONSES_JSON_IDLE_TIMEOUT_MS` (120000),
`EMPTY_PEEK_DEADLINE_MS` (45000), `FETCH_KEEPALIVE_TIMEOUT_MS` (4000), `SEARXNG_URL`,
`HEADROOM_URL`, `NINEROUTER_PROXY_CLIENT_MAX_BODY_SIZE` (128mb), `NODE_ENV`.

### Persistence (SQLite, `DATA_DIR/db/data.sqlite`, schema version 2)

Tables: `_meta(key,value)`, `settings(id=1,data JSON)`, `providerConnections(id, provider,
authType, name, email, priority, isActive, data JSON, createdAt, updatedAt)`,
`providerNodes(id,type,name,data,createdAt,updatedAt)`, `proxyPools`, `apiKeys(id, key UNIQUE,
name, machineId, isActive, createdAt, accessRestricted, accessAllow, note, limitType,
limitValue, limitReset, expiresAt)`, `combos(id, name UNIQUE, kind, models JSON, createdAt,
updatedAt)`, `kv(scope,key,value)` (scopes `modelAliases`, `customModels`, `mitmAlias`,
`pricing`, `disabledModels`…), `usageHistory`, `usageDaily`, `requestDetails`.
PRAGMAs: WAL, synchronous NORMAL, foreign_keys ON, busy_timeout 5000.
Connection rows are `{...data, id, provider, …}` (flat JSON merge; lock keys live in `data`).
Settings = `{...DEFAULT_SETTINGS, ...stored}`; defaults include `requireLogin:true`,
`requireApiKey:true`, `fallbackStrategy` (implicit `fill-first`), `stickyRoundRobinLimit:3`,
`comboStrategy:"fallback"`, `comboStickyRoundRobinLimit:1`, `rtkEnabled:true`, …

API keys: `sk-{machineId16}-{keyId6}-{hmac_sha256(API_KEY_SECRET, machineId+keyId)[0..8]}`;
machine id = `sha256(rawMachineId + salt [+ cliSecret])[0..16]`, raw id persisted in
`DATA_DIR/machine-id`.

Dashboard auth: bcrypt `settings.password` (else `INITIAL_PASSWORD`/`123456`), HS256 JWT cookie
`auth_token` (24 h, HttpOnly, SameSite=Lax, Secure if `AUTH_COOKIE_SECURE=true` or
`x-forwarded-proto: https`), in‑memory progressive login lockout (5 fails → 30 s, 2 m, 10 m, 30 m;
1 h window). Remote login with the untouched default password is refused (`403`,
`mustChangePassword`).

---

## 4. File → feature mapping (reference → Rust target)

| Reference file(s) | Feature | Rust module |
|---|---|---|
| `cli/cli.js` (flags), `custom-server.js` | CLI flags, server bootstrap, peer‑IP hygiene | `src/cli.rs`, `src/main.rs`, `src/server/peer.rs` |
| `next.config.mjs` rewrites | path aliases `/v1/v1`, `/codex/*`, `/responses`, `/v1beta` | `src/server/mod.rs` |
| `src/dashboardGuard.js`, `src/proxy.js` | auth gate (public LLM API, protected API, local‑only) | `src/server/guard.rs` |
| `src/lib/dataDir.js`, `src/lib/db/*` | data dir, SQLite schema, repos | `src/config.rs`, `src/db/*` |
| `src/lib/auth/*`, `api/auth/*` | JWT cookie session, login limiter, bcrypt | `src/auth/*`, `src/server/api/auth.rs` |
| `src/shared/utils/apiKey.js`, `machineId.js`, `keyLimits.js`, `keyAccess.js` | API key format/validation, machine id | `src/auth/api_key.rs`, `src/auth/machine_id.rs` |
| `open-sse/providers/registry/*`, `providers/index.js`, `config/providerModels.js` | provider registry/transport/model tables | `assets/registry.json` + `src/registry/*` |
| `open-sse/services/model.js`, `src/sse/services/model.js` | model parsing/alias/combo/node resolution | `src/routing/model.rs` |
| `open-sse/services/accountFallback.js`, `config/errorConfig.js` | error classification, backoff, locks | `src/routing/fallback.rs` |
| `src/sse/services/auth.js` | credential selection, mark/clear unavailable | `src/routing/credentials.rs` |
| `open-sse/services/combo.js` | combo fallback/round‑robin | `src/routing/combo.rs` |
| `open-sse/services/provider.js`, `translator/formats.js` | format detection, target format | `src/formats.rs` |
| `open-sse/translator/**` | request/response translation | `src/translator/**` |
| `open-sse/executors/base.js`, `default.js` | upstream HTTP call, auth headers, retries, refresh | `src/executor/*` |
| `open-sse/utils/stream*.js`, `sse*.js`, `usageTracking.js`, `streamHandler.js` | SSE transform, usage, stall watchdog | `src/stream/*`, `src/usage.rs` |
| `open-sse/handlers/chatCore*.js` | core orchestration, non‑stream, sse→json | `src/handlers/chat_core.rs`, `src/handlers/non_stream.rs` |
| `src/sse/handlers/chat.js` | request entry, auth, combo, account loop | `src/handlers/chat.rs` |
| `api/v1/messages/count_tokens` | token estimate | `src/handlers/count_tokens.rs` |
| `api/v1/models` | model listing | `src/handlers/models.rs` |
| `src/sse/handlers/embeddings.js`, `handlers/embeddingsCore.js` | embeddings | `src/handlers/embeddings.rs` |
| `api/keys`, `api/combos`, `api/providers`, `api/provider-nodes`, `api/models/alias`, `api/settings` | management CRUD | `src/server/api/*` |
| `open-sse/utils/error.js` | error envelopes | `src/error.rs` |
| React dashboard `src/app/(dashboard)` | UI | static asset fallback (`--static-dir`) + embedded minimal status page |

---

## 5. Edge cases captured for parity

* `detectFormat` precedence: Responses (`input` w/o `messages`) → Antigravity envelope →
  Gemini `contents[]` → OpenAI‑only fields (`stream_options`, `response_format`, `logprobs`,
  `n`, penalties, `logit_bias`, `user`) → Claude heuristics → OpenAI default.
* `/v1/chat/completions` with `input[]` is treated as **openai** (Cursor CLI quirk).
* Combo lookup only for model strings without `/`; provider‑node prefixes never shadow built‑in
  provider ids/aliases; bare `claude-*` falls back to the `claude` OAuth provider when no
  `anthropic` connection is active.
* Model prefix inference: `codex-auto-review`, `gpt-5.x/6.x/daybreak/reserve`→codex,
  `claude-`→anthropic, Bedrock profile ids → bedrock, `gemini-`, `gpt-`, `o1/o3/o4`→openai,
  `deepseek-`→openrouter, else openai.
* Passthrough SSE: invalid ids (`chat`, `completion`, `<8 chars`) are rewritten to
  `chatcmpl-…`; missing `object`/`created` injected; Azure `prompt_filter_results`/
  `content_filter_results` stripped; empty `tool_calls: []` deltas stripped; non‑JSON data
  lines dropped; tool‑call ids minted per index; finish chunk gets usage (estimated or
  buffered +2000); `[DONE]` appended unless upstream sent it (not for Gemini family).
* Non‑SSE upstream content type on a streaming request (HTML error page) → JSON error with
  sanitized `<title>` (≤160 chars).
* Streaming abort after headers → terminal frame: OpenAI `data: {"error":…}` + `[DONE]`,
  Claude `event: error`, Responses `response.failed` + `[DONE]`.
* `unavailableResponse` uses lower‑case `retry-after` seconds (≥1) and message suffix
  `(reset after 1m 5s)`.
* `formatRetryAfter`: `reset after 1h 2m 3s`, `reset after 0s` when past.

---

## 6. Scope decisions & trade‑offs (Rust rewrite)

The reference is ~150 k lines of runtime JS spanning 150 providers, ~60 bespoke executors,
browser automation (Playwright for “web” providers), an HTTPS MITM proxy, tunnels, tray UI and
cloud sync. A literal line‑for‑line port in one run is not feasible; the rewrite therefore
targets **behavioral parity of the gateway core** with every deferral documented here and in
the README parity matrix. Decisions:

1. **Provider registry is data, not code.** `scripts/export_registry.mjs` evaluates the JS
   registry (through a small ESM loader that resolves the `@/` alias) and snapshots the
   *computed* `PROVIDERS`, `PROVIDER_MODELS`, `PROVIDER_OAUTH` tables into
   `assets/registry.json`, which is embedded with `include_str!`. This yields exact parity of
   base URLs, formats, headers, auth descriptors, retry overrides and model tables for all
   providers without hand‑porting 151 files.
2. **Golden‑fixture differential testing.** `scripts/parity/gen_golden.mjs` runs the
   reference translators (unmodified JS) over a fixture corpus and writes expected outputs
   into `tests/golden/`. Rust tests replay the same inputs and compare JSON (volatile ids and
   timestamps normalized). This is the primary parity mechanism for translation.
3. **SQLite schema is byte‑compatible** with the reference (same tables/columns/JSON
   encodings) so an existing `DATA_DIR/db/data.sqlite` can be opened by either
   implementation. `rusqlite` (bundled) behind `spawn_blocking`.
4. **Executors.** The generic `DefaultExecutor` (OpenAI‑compatible, Claude‑format,
   Gemini‑format, multi‑transport, `openai-compatible-*`/`anthropic-compatible-*` nodes,
   registry auth descriptors and header hooks, retry table, multi‑URL fallback, connect
   timeout, generic OAuth refresh grants) is ported. Bespoke binary/browser executors
   (cursor protobuf, kiro EventStream, *‑web Playwright providers, windsurf, qoder,
   antigravity cloaking, bedrock SigV4, …) are **deferred**; those providers fall back to the
   default executor, matching how the reference treats unknown providers.
5. **Token savers** (RTK, headroom, caveman, ponytail, pxpipe, custom prompt) are fail‑open
   optimizations; deferred (requests are forwarded unmodified, which is the reference
   behavior when the savers are disabled).
6. **Dashboard UI.** The Next.js dashboard depends on React Server Components and Next route
   handlers; it is not statically exportable. The Rust binary keeps the management API
   contracts and serves static assets from `--static-dir` / `NINEROUTER_STATIC_DIR` with SPA
   fallback, plus a small embedded status page (rust‑embed) at `/` when no static dir is set.
7. **Out of scope** (documented as deferred): MITM proxy (`src/mitm`), tunnels/tailscale,
   tray, auto‑update, cloud sync, OIDC/SAML SSO, media modalities (TTS/STT/image/video/
   search/fetch/systemone), smart/fusion combo strategies, capacity adapter, quota
   recovery probes, Playwright runtime, MCP plugins, translator console.

Further decisions are appended in §8 as implementation proceeds.

---

## 7. Differential / parity verification log

### 7.1 Golden translator differential harness (unmodified JS vs Rust)
Every golden expectation file in `tests/golden/expected/*.json` is generated directly by executing the unmodified reference JavaScript translators under `./_reference_9router` via Node.js (`node --no-warnings --import ./scripts/parity/register.mjs scripts/parity/gen_golden.mjs`) and compared structurally (including JSON key insertion order via `serde_json` `preserve_order`) by `cargo test --test golden`:

| Suite / Area | Golden Cases | Result | Coverage |
|---|---|---|---|
| Pipeline & shared concerns (M2) | 20 | **PASS** | `thinkingUnified` capture/apply/extract, tool-call repair, `filterToOpenAIFormat`, session IDs, capability overrides |
| Claude bidirectional + cloaking (M3) | 26 | **PASS** | `openai ↔ claude` request & streaming SSE response, OAuth cloaking & CCH signing, cache anchoring, thinking signatures, non-stream body conversion |
| Gemini / Gemini CLI / Antigravity / Vertex / Ollama (M4) | 26 | **PASS** | `openai ↔ gemini`, `gemini-cli` envelope, `antigravity`, `vertex`, `ollama` request & streaming SSE response |
| OpenAI Responses API & SSE→JSON folding (M5) | 25 | **PASS** | `openai ↔ openai-responses` request & streaming SSE response, custom freeform tools, reasoning continuity, SSE-to-JSON response folding |
| **Total golden fixtures** | **92** *(overlapping cross-format cases)* | **92 / 92 PASS** (`0.48s`) | Verified against unmodified `./_reference_9router` JS outputs (`2` intentional invalid-input throw assertions also verified) |

### 7.2 End-to-end integration, existing-9router compatibility & unit suites
- **Route table differential (`route_diff.py` vs `_reference_9router/src/app/api/**/route.js`)**: **176 / 176** reference `/api/*` routes mounted with **0 missing routes** and **0 HTTP method gaps** (`3` documented extra routes: `/api/public/status` Rust-only backend extension, `/api/chat` Ollama convenience alias, and `/api/providers/reorder`).
- **Unit tests (`cargo test --lib`)**: **240 / 240 PASS** covering format detection, registry lookups, pricing/cost math, AWS Bedrock SigV4 & EventStream framing, background OAuth refresh selection, Capacity Adapter & history trimming, Fusion combos, error envelopes, SQLite schema/repos/lite backups/cleanup, auth/JWT/bcrypt/lockout, routing/fallback/credentials/combos, executor HTTP/proxy/retries & specialized provider transforms, SSE streaming/Ollama chunked tool calls/usage, RTK/Caveman/Ponytail/CustomPromptPairs, P-256 DPoP ES256, CLI tools TOML/YAML/JSON codecs, and all translator edge cases.
- **Asset parity tests (`cargo test --test assets`)**: **4 / 4 PASS** proving every reference `public/` asset (218 files) plus `favicon.ico` and `/manifest.webmanifest` is embedded byte-for-byte with proper MIME types, `Cache-Control`, and `404` on missing assets.
- **Existing-9router compatibility tests (`cargo test --test compat_existing_db`)**: **3 / 3 PASS** proving:
  1. Existing JS-created `9router` v2 `DATA_DIR` (`db/data.sqlite`, `jwt-secret`, `machine-id`, `auth/cli-secret`, bcrypt password hash, `sk-{machineId}-{keyId}-{crc8}` API keys, custom nodes, proxy pools, combos, aliases, custom/disabled models, pricing overrides, `mitmAlias`, `usageHistory`/`usageDaily`, `requestDetails`, `_meta.totalRequestsLifetime`) loads, authenticates, routes, computes USD cost, exports/imports JSON backups, and stays readable by JS 9router with zero data loss.
  2. Existing pre-SQLite legacy JSON files (`db.json`, `usage.json`, `disabledModels.json`, `request-details.json`) and `.env` files auto-migrate atomically into SQLite (creating `db/backups/migrate-from-json-*` + `.migrated-from-json`), and older v1 SQLite DBs auto-upgrade additively with `db/backups/schema-1-to-2-*` pre-schema backups.
  3. Specialized provider executors (`azure`, `vertex`, `vertex-partner`, `gemini-cli`, `github`, `codex`, `ollama-local`) match reference URLs, headers, envelopes, and payload normalizations.
- **Deep parity tests (`cargo test --test deep_parity`)**: **4 / 4 PASS** covering Kiro/Cursor/CommandCode translators, Ollama `/api/chat` NDJSON, `/v1` & `/v1beta/models` & SSO-only lockout, TTS voices, System One auth/validation, SAML metadata, OIDC test auth gate, `/api/models`, `/api/usage/{logs,chart}`, `/api/translator/{load,save,console-logs}`, provider header override blocklist, WAL-safe `backup_db_lite`, `/api/cli-tools/all-statuses`, MITM alias DNS-enabled 403 guard, `/api/pxpipe/status`, and `/api/tunnel/status`.
- **Remaining production parity tests (`cargo test --test remaining_parity`)**: **4 / 4 PASS** proving:
  1. AWS Bedrock SigV4 signing, `foundation-models` credential probe (`AccessDeniedException`), and binary AWS EventStream (`application/vnd.amazon.eventstream`) → Claude SSE → OpenAI SSE streaming.
  2. Model availability + `clearCooldown`, live `/api/models/test`, `/api/providers/{test-batch,reorder}`, `/api/provider-nodes/validate`, 3-step `/api/translator/translate` (`{ success, result }`), multipart `/v1/audio/transcriptions`, `/v1/models/info`, SSRF rejection on `/v1/web/fetch`, Codex JWT `/api/oauth/codex/import-token`, combo presets, and `/api/locale`.
  3. `fusion` parallel panel fan-out + judge synthesis, `smart` router-model selection with session stickiness, Claude Code compaction header routing, and async `requestDetails` observability capture.
  4. `/api/public/status` unauthenticated redacted status endpoint (documented Rust-only backend extension).
- **Integration tests (`cargo test --test integration`)**: **11 / 11 PASS** against local `axum` mock upstream servers covering CLI/config/static UI, `dashboardGuard` peer-IP hygiene/lockout/CRUD, OpenAI chat non-stream & streaming + `/api/usage/history`, bidirectional OpenAI ↔ Claude translation, multi-account fallback & model locks, combo fallback & zero-content failover, HTTP 200 HTML error blocking & stream stall watchdog, restricted API keys/count_tokens/embeddings/Gemini native, upstream 502 retry & connect timeout, sticky round-robin combos, and OpenAI Responses API + `/codex/*` rewrites + forced-stream SSE→JSON folding.
- **Total automated tests**: **267 / 267 PASS** (`0` failed, `0` ignored), `cargo fmt --all -- --check` clean, `cargo clippy --all-targets --all-features -- -D warnings` clean.
- **Frontend verification (`web/`)**: All **26 / 26** reference pages ported 1:1 into SvelteKit 2 + Svelte 5 + Tailwind CSS v4 (`npm --prefix web run check`: **0 errors**; `npm --prefix web run build` → `ui/` embedded via `rust-embed`).

### 7.3 Release build & smoke benchmark (`x86_64-pc-windows-msvc`)
Built with `[profile.release]` (`lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`, `opt-level = 3`), embedding `assets/registry.json`, `assets/pricing.json`, bundled SQLite 3, all 218 reference static assets, and the compiled 26-page SvelteKit + Tailwind CSS dashboard (`ui/`):

| Metric | Measured Value |
|---|---|
| Release binary size (`target/release/ninerouter.exe`) | **36.95 MB** (`38,746,624 bytes`, incl. all 26 SvelteKit pages & 218 static assets) |
| Cold startup (fresh `DATA_DIR`, SQLite v2 migration, JWT/machine-id init → `GET /api/health` 200) | **644.2 ms** |
| Idle memory footprint (post-start) | **13.92 MB** Working Set / **4.41 MB** Private Memory |
| Live smoke verification | **20/20** SPA routes `200 OK`, static assets `200 OK`, missing asset `404`, unauthenticated `/api/*` `401`, authenticated unknown `/api/*` `404`, **26/26** live JSON API endpoints `200 OK`, SQLite API key CRUD verified |
| Embedded asset caching (`/_app/immutable/*`) | `200 OK`, `Cache-Control: public, max-age=31536000, immutable` |

---

## 8. Implementation decision log

1. **Compile-time provider registry snapshot (`assets/registry.json`)**: Rather than executing 151 JS registry files at runtime, `scripts/export_registry.mjs` exports the exact computed `PROVIDERS`, `PROVIDER_MODELS`, `PROVIDER_OAUTH`, and `REGISTRY` metadata from `./_reference_9router` into `assets/registry.json`, embedded with `include_str!`. Re-running the script refreshes the snapshot deterministically.
2. **Exact JSON key insertion order (`serde_json/preserve_order`)**: Enabled `preserve_order` across the crate so translated OpenAI/Claude/Gemini/Responses JSON objects preserve exact JS property insertion order for byte-accurate golden parity and prompt-cache prefix stability.
3. **Zero-unsafe & panic-free runtime policy**: Enforced `#![forbid(unsafe_code)]` and clippy warnings-as-errors (`unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`) across all non-test runtime code.
4. **Blocking SQLite isolation (`spawn_blocking`)**: `rusqlite` runs behind a dedicated `std::sync::Mutex<Connection>` accessed solely inside `tokio::task::spawn_blocking`, ensuring no `std::sync::MutexGuard` is ever held across an `.await` point while keeping WAL schema v2 byte-compatible with `decolua/9router`'s `DATA_DIR/db/data.sqlite`.
5. **Streaming HTTP 200 HTML error page parity**: During M15 integration testing, verified `chat_core.rs` returns a sanitized JSON error body directly (matching `streamingHandler.js`) when an upstream returns HTTP 200 with `text/html` instead of treating it as a retryable account cooldown error.
6. **SvelteKit + Tailwind CSS management dashboard (`web/` → `ui/`)**: Added a full static SPA dashboard built with SvelteKit 2, Svelte 5 runes, Tailwind CSS v4, and `@sveltejs/adapter-static` covering Login, Overview, Providers & Custom Nodes, Model Combos, API Keys (with model allow-lists and USD/token quota progress), Models & Aliases, Usage History, and Settings & Password Rotation. Compiled assets live in `ui/` and are embedded directly into the Rust binary via `rust-embed` (with `--static-dir` override preserved and `immutable` caching on `/_app/immutable/*`). Multi-stage `Dockerfile` builds `web/` in a `node:22-alpine` stage before compiling the Rust binary.
7. **Deferred optional desktop/host sidecars**: Optional host/desktop sidecars (HTTPS MITM proxy, tunnels/Tailscale, OS tray app, cloud sync, OIDC/SAML SSO, Playwright browser-automated `*-web` providers, and external token-saver sidecars) remain cleanly excluded from the lean single-binary gateway while keeping all SQLite tables and schemas 100% forward-compatible.
8. **Zero third-party OAuth secrets in source control**: `scripts/export_registry.mjs` strips `clientSecret` fields and third-party Google OAuth client IDs/secrets (`*.apps.googleusercontent.com`, `GOCSPX-*`) from `assets/registry.json`. Operators enabling OAuth token refresh for providers like Gemini/iFlow/Kimi supply credentials at runtime via `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_ID` and `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_SECRET`.
9. **Drop-in existing 9router `DATA_DIR` & SQLite/legacy migration compatibility**: Added `.env` file loading (`./.env` + `DATA_DIR/.env`, never overriding explicit shell env), exact `_meta` keys (`schemaVersion`, `backupSchemaVersion`, `appVersion`, `migratedAt`, `totalRequestsLifetime`), pre-schema SQLite backups + additive column sync across all 10 tables, one-time legacy JSON (`db.json`, `usage.json`, `disabledModels.json`, `request-details.json`) auto-import, full `exportDb`/`importDb` (`GET/POST /api/settings/database`), embedded model pricing (`assets/pricing.json`) + SQLite overrides with live USD cost calculation, `proxyPools` + dynamic SQLite global outbound proxy + relay pools, `requestDetails` observability, `customPrompt` injection, specialized provider executors (`azure`, `vertex`, `gemini-cli`, `github`, `codex`, `ollama-local`), Ollama `/api/tags` + `/api/chat`, and media forwarding (`/v1/images/generations`, `/v1/audio/speech`, `/v1/responses/compact`).
10. **Remaining production parity wave completed**: Ported **AWS Bedrock** (`src/executor/bedrock.rs`: RFC 3986 URI escaping, SSRF-safe AWS region validation, SigV4 request signing with double-encoded path, credential probing via `foundation-models`, IEEE CRC32 AWS EventStream binary framing decoder piped directly into `SseTransformer`), **proactive background OAuth refresh** (`src/auth/background_refresh.rs`: staggered 5-min sweep wired to `shutdown_notify`), **Claude thinking signature HTTP 400 recovery** & **Antigravity bare 429 prompt-rejection recovery**, **multimodal Capacity Adapter** (`src/routing/capacity_adapter.rs`: trailing-turn modality detection, capability reordering, fallback pool injection + context trimming, Claude Code compaction header routing), **`smart` & `fusion` combo strategies** (`src/routing/combo.rs`: 2h sticky router-model selection and parallel panel fan-out + anonymized judge synthesis), **`requestDetails` live capture**, multipart **`/v1/audio/transcriptions`**, SSRF-hardened **`/v1/web/fetch`**, **`/v1/search`**, **`/v1/models/info`**, **`/api/models/{availability,test}`**, **`/api/translator/translate`** (plus SvelteKit `/dashboard/translator` inspector), **`/api/providers/{validate,test-batch,reorder}`**, **`/api/provider-nodes/validate`**, **`/api/combos/presets`**, **`/api/locale`**, **`/api/usage/stream`** SSE, **`/api/usage/{id}/{claude-reset,codex-reset-credits}`**, and **`/api/oauth/*`** token importers. Authored comprehensive documentation suite under `docs/{ARCHITECTURE,MIGRATION_GUIDE,API_REFERENCE,DEPLOYMENT}.md`.
11. **Reference static assets & brand icons**: Copied every file in `_reference_9router/public/` (provider/model logos, favicon, PWA icons, backgrounds, i18n literals, service worker) plus `src/app/favicon.ico` byte-for-byte into `web/static/`, so the SvelteKit build places them in `ui/` and `rust-embed` compiles them into the binary; `src/app/manifest.js` is emitted as a static `/manifest.webmanifest`. The embedded server mirrors Next.js `public/` semantics (missing file-like paths and unmatched `/api/*`, `/v1/*`, `/v1beta/*` paths return `404`, never the SPA shell).
12. **Strict 1:1 Source-Faithful Frontend & Backend Parity Audit**:
    - **Frontend (`web/` → `ui/`)**: Replaced the earlier invented redesign with a strict 1:1 SvelteKit 5 port of all **26** reference pages (`_reference_9router/src/app/**`), shared layout/sidebar/header/modals/primitives, CSS custom properties, 35-locale i18n, and 218 static assets — removing obsolete redesign docs (`DESIGN.md`, `PRODUCT.md`, `.impeccable/`).
    - **Backend (all 12 audit areas)**: Audited every Rust file under `src/` line-by-line against `_reference_9router`:
      - **CLI tools (27 routes)**: Refactored into `src/server/api/cli_tools/{claude,codex,cowork,grok_build,hermes,mitm,opencode,toml_codec,tools_misc,common}.rs` with exact methods and payloads, plus offline `9router connect` / `9router show` CLI delegation.
      - **OAuth (21 static + dynamic routes, 33 providers)**: Rewrote `oauth_engine.rs` & `oauth_import.rs` with 8 loopback callback proxies, pure-Rust `#![forbid(unsafe_code)]` P-256 DPoP ES256 / X25519 / AES-256-GCM, and explicit read-only `auto-import` routes (`commandcode`, `cursor`, `kiro`, `xiaomi-mimo`, `zed`).
      - **Providers / Nodes / Models / Availability / Auth / Settings / Locale / Usage / Translator / Aux Services**: Aligned every payload envelope and status code (`GET /api/providers/client`, `GET /api/usage/logs` → `string[]`, `GET /api/usage/chart` → `Array`, `GET /api/usage/history` → `getUsageStats("all")`, `POST /api/locale` → `locale` cookie across all 35 locales, `POST /api/shutdown` `NODE_ENV=production`/`SHUTDOWN_SECRET`, 3-step `POST /api/translator/translate` `{ success, result }`, 8 allowlisted translator stage files, Claude/Codex reset-credits endpoints, `headroom/status` Windows Store stub skip + 6s timeout).
      - **Core Handlers, Executors, Streaming, Routing, RTK & SQLite**: Completed provider-specific transforms/error parsers (`codex`, `chatgpt`, `antigravity`, `gemini-cli`, `github`, `kiro`, `grok-cli`, `opencode*`, `codebuddy-{cn,intl}`, `kimchi`, `xiaomi-tokenplan`, `mimo-free`, `vertex`, `google-ai-plan`, `commandcode`, `iflow`, `trae`, `bedrock`), OpenRouter & Vertex AI Veo video adapters, strict relay proxy pool handling, pending-completion 3000ms stream flush, Ollama chunked streaming tool-call accumulation, full 9-filter RTK + verbatim Caveman/Ponytail/CustomPromptPairs modifiers, and SQLite column-before-index upgrade + WAL-safe `backup_db_lite` excluding `requestDetails` + `cleanup_provider_connections`.
    - **Documented Rust-only extension & environment-limited boundaries**:
      - `GET /api/public/status` is mounted in the SvelteKit UI as the dedicated Public Model Status board (`/status`, with live KPIs, provider health rail, filterable model table, cooldown countdowns, slide-over model inspector with snippets + authenticated Live Ping, and drop-in endpoint strip) and as an embedded live status section on `/landing` (keeping `/` redirecting to `/dashboard`), with navigation entry points from `/landing`, `/login`, and the Dashboard sidebar.
      - Remaining environment-limited exclusions (outside a pure-Rust `#![forbid(unsafe_code)]` single-binary HTTP gateway): Playwright headless-browser `*-web` executors (`chatgpt-web` Playwright fallback, `gemini-web`, `grok-web`, `perplexity-web`, `deepseek-web` full browser flow, `muse-web`, `uc-web`, `veoaifree-web`), `wreq-js`/`got-scraping` browser TLS JA3 impersonation, local subprocess CLI executors (`devin-cli` ACP stdio, `trae` SOLO polling), full ConnectRPC HTTP/2 / gRPC-web binary executors for Cursor/Windsurf (framing primitives exist), AWS SDK profile/SSO credential chains for Bedrock, Xiaomi MiMo `9r_mimo_login` reverse-proxy middleware branch, online daily `models.dev` catalog sync, and external Headroom/pxpipe sidecar execution.
13. **Exhaustive `MISSING.md` Closure (Waves 1–5 — P0, P1, P2 & P3 Parity)**:
    - **Wave 1 (P0 Security, Runtime Bugs & Frontend P3.2)**: Implemented real XMLDSig cryptographic verification in `sso.rs` (hardware-accelerated via `ring::signature` RSA-PKCS1-SHA{1,256,384,512} + ECDSA P-256 + Exclusive/Inclusive C14N + XXE/XSW protection + `probe_oidc_client_secret`), closed SPA auth-guard bypass (`guard.rs` + SvelteKit layout/landing guards), fixed SSRF bypasses (`prefetch.rs` no-redirect + magic bytes only; `/v1/web/fetch` validation order; `peer.rs` header scrubbing; `h2c` downgrade), hardened MCP bridge (`LOCAL_STDIO_PLUGINS` allowlist, persistent child + `kill_all_bridges`), wired Xiaomi MiMo `9r_mimo_login` reverse-proxy, mounted `/v1/fetch` & `/v1/images/edits`, fixed `ConsoleCaptureLayer` live console streaming, wired public CLI OAuth credential fallbacks for all 5 Google/iFlow providers, fixed `xiaomi-tokenplan`/`kimi`/`google-ai-plan`/`opencode`/`grok-cli`/`kiro`/`commandcode`/`minimax-code`/`systemone` bugs, moved token-saver pipeline post-translation, fixed `/api/models/test` & `test-models`, fixed SvelteKit runtime i18n reactivity + Monaco Vite `?worker` + `useDialogBehavior` + `Toggle`.
    - **Wave 2 (P1 Native MITM, Tunnel/Tailscale/Headroom, Catalog Sync & Lifecycle)**: Built native Rust HTTPS/HTTP2 TLS SNI MITM proxy (`src/mitm/{cert,config,dns,handlers,server}.rs` using `tokio-rustls`/`rustls`/`hyper`/`hyper-util`/`ring` ECDSA P-256 X.509 v3 Root CA + dynamic SNI leaf certs + RFC 1035 `8.8.8.8` DNS bypass + all 4 IDE handlers + OS trust-store install + AES-256-GCM `mitmSudoEncrypted` + write-through `aliases.json`), real Cloudflare Quick Tunnel (`ensure_cloudflared` + stderr URL parsing + Worker registration + watchdog) & Tailscale Funnel (daemon/login/funnel/streaming SSE installer) & Headroom process supervisor (`proxy.pid`/`proxy.log`/8s crash check/SIGTERM), real `models.dev` catalog sync + `catalogOverride`/`customCapsOverride` in `capabilities.rs` & `pricing.rs`, and full startup/shutdown orchestration (`src/lifecycle.rs`, `quotaAutoPing`, `cleanup_provider_connections`, clean child/MITM/MCP teardown).
    - **Wave 3 (P1 Pure-HTTP/RPC Executors & Live Quota Guards)**: Implemented all 11 pure-HTTP/RPC executors (`qoder`/`qoder-cn` COSY RSA+AES+MD5 + WAF + queue + SSE, `zed` runtime `llm_tokens` + NDJSON, `xiaomi-mimo` cookie route, `deepseek-web` exact 23-round Keccak `DeepSeekHashV1` + tools, `perplexity-web`, `uc-web`, `veoaifree-web`, `chatgpt-web` pure-HTTP FNV-1a Sentinel + `deltaV1` + `picture_v2`, `cursor` HTTP/2 protobuf + DPoP refresh, `windsurf` gRPC-web + 77 aliases, `trae` 2-step SOLO), Gemini 4 multi-hop long decode (`CONTINUATION` up to 20 hops), Antigravity live quota cache + 3-strike circuit breaker + 429 content-fingerprinted replay guard, and Claude/Codex out-of-band quota recovery probes.
    - **Wave 4 (P2 Usage, Live Catalogs, Media, Gemini Native & Polish)**: Completed all 31+ live provider quota fetchers (`usage_live.rs`), all 10 live `*Models.js` catalog services & capability schema (`providers_ext.rs`, `combos.rs`), real OAuth refresh + proxy pools + ~30 provider probes (`providers.rs`), complete image/TTS/STT/search/fetch/video adapters (incl. pure-Rust RFC 6455 TLS WebSockets for `edge-tts` & `geminiLiveStt`, SigV4 `aws-polly`, OpenRouter SSE→WAV, all 8 `chatSearch` providers, `key_access` on video GET), full multimodal Gemini Native routing (`Format::Gemini`), SQLite-persisted `thoughtSignatureStore` (7-day TTL), Headroom `/v1/compress` runtime projection, live Claude CLI npm version + `/api/oauth/profile` `account.uuid`, strict Bedrock EventStream frame errors, and Codex 8-day `maxRefreshAgeMs` + MiniMax lease background refresh.
    - **Wave 5 (P3 CLI Subcommands & Launcher)**: Upgraded `9router.rs connect` (all 10 tools + `all`, remote login, API key lookup/create, model inheritance, `.bak-9router` backups, `0600` perms, `--print-env`, `--reset`, `--save`), `9router.rs show` (tabular masked output), `9router.rs xai video` (submit → poll → atomic MP4 download), and root launcher `-n/--no-browser`, `-l/--log` (`FileLogLayer`), and safe `stop_previous_instance`.
    - **Remaining Scope Boundary (P4 only)**: Strictly limited to environment-gated external drivers outside a single `#![forbid(unsafe_code)]` Rust binary (Playwright headless Chromium, `wreq-js` TLS ClientHello forging, `devin-cli`, in-process JS `pxpipe`, AWS SDK INI/SSO/STS/IMDS, desktop OS tray/self-updater/cloud sync, and interactive CLI TUI menus).
14. **Upstream v0.6.5 sync, native self-update & interactive terminal UI**:
    - **Reference re-sync**: the checkout tracks upstream `v0.6.5` (`e6214d7`); `assets/registry.json`, `assets/pricing.json`, `CODEBUDDY_CAPS_TABLE`, `PATTERN_THINKING` and all 92 `tests/golden/expected/*.json` were regenerated from the JS rather than hand-edited.
    - **Native self-update** (`src/update.rs`): startup and `GET /api/version` resolve the latest GitHub release. The dashboard retains the upstream manual flow with `9router.rs update`. Installation requires a matching SHA-256 and stages on the installation filesystem for atomic rename on Unix or rename-aside and rollback on Windows. `POST /api/version/update` also schedules a relaunch after graceful shutdown, using the path captured before replacement. CLI updates leave restart to the operator.
    - **Local CLI credentials**: `tui` accepts loopback origins only. It disables proxies and redirects so `x-9r-cli-token` stays on this machine.
    - **Interactive terminal UI (`src/cli_tui.rs`, `9router.rs tui --url <url>`)**: ports `cli/src/cli/terminalUI.js` and all five `menus/*` sections against the existing management API, authenticating with the same `x-9r-cli-token` machine-id token as `cli/src/cli/api/client.js`. Deliberate deviation: menus are numbered line input instead of the reference's raw-mode arrow-key `selectMenu`, so no `crossterm`/`ratatui` dependency is introduced and the UI still works when stdin is a pipe. Clipboard integration (`utils/clipboard.js`) uses the native `clip`/`pbcopy`/`xclip`/`xsel` commands; Hermes "apply to all profiles" and provider-node detail/edit are wired.
    - **`--host`/`-H` reads only `HOST`**; the reference also falls back to `HOSTNAME`, which collides with the OS machine name and would bind the server to an unbindable hostname, so that fallback is intentionally dropped.

15. **API key monitoring, organizations & org API keys (additive fork extension)**:
    - **Reference parity additions**: `GET /api/usage/keys` and `keyId` filtering on `GET /api/usage/stats` match reference `parseUsageQuery` validation (`Invalid period`/`Invalid keyId` 400, `Unknown keyId` 404, default `7d`) and response shapes (`period`, `keys[]` with zero-usage keys preserved; per-key stats suppress global pending/error state).
    - **Organizations**: Additive `organizations` table plus nullable `apiKeys.organizationId` (synced on existing DBs; `_meta.schemaVersion`/`backupSchemaVersion` remain reference-compatible at 2). CRUD at `/api/organizations` and key listing/creation at `/api/organizations/{id}/keys`; deleting an org untags its keys instead of deleting them. Keys assigned to an inactive organization are rejected with `401 authentication_error` / `code org_disabled`. Export/import round-trips organizations and key assignments.
    - **Clients**: TUI adds clipboard integration, Organizations menus, full API key actions (copy/view/rename/whitelist/limit/expiry/pause/resume/usage/org assignment/delete), custom provider detail/edit/connections, and Hermes apply-to-all; the dashboard adds a dedicated `/dashboard/organizations` page (organization CRUD, active toggle, per-org API key create/edit/copy/pause/delete with limits) linked in the sidebar, and the Endpoint page adds org assignment badges/selects and a per-key usage modal.

16. **Public usage aggregate & landing/public-page overhaul**:
    - **`GET /api/public/status` `usage` block**: additive all-time aggregate (`totalRequests`, `totalPromptTokens`, `totalCompletionTokens`, `totalTokens`, `totalCost`, `topApiKey`, `topOrganization`). Top entries expose only display label, request count, tokens, and recorded cost - never raw API keys, key IDs, organization IDs, notes, or other credentials. Backed by `Db::get_public_usage_summary` (`src/db/usage.rs`).
    - **Landing (`/landing`)**: restructured into eight sections (Hero, routing flow, usage insights, live model status, quickstart, how it works, features, CTA) using the existing palette; Hero CTA now links to `/dashboard`, FlowAnimation mobile fallback restored, stale `npx 9router`/hardcoded `v1.0` copy replaced with the actual `9router.rs` installer and `APP_CONFIG.version`.
    - **Public pages**: `/status` adds Total Overall Usage / Top API Key / Top Organization strip; `/login` gets a split hero + sign-in layout using existing semantic tokens.
    - **Subset font icon fix**: `monitor_heart` and `sensors` are absent from the embedded Material Symbols subset; `Sidebar.svelte` and `/login` now use `monitoring`, `/status` uses `monitoring`.

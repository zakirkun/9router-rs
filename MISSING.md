# MISSING.md — Exhaustive Missing-Rewrite & Parity Audit (`_reference_9router` JS → `9router-rs`)

> **Audit Basis:** Direct file-by-file, symbol-by-symbol inspection of all **1,195** source files in `./_reference_9router` (`decolua/9router` v0.6.3) against `src/**` and `web/src/**`. Zero assumptions — every gap below cites exact reference and Rust/Svelte `file:line` locations.
>
> *Supersedes the previous optimistic checklist that counted route-table registration as full implementation.*

---

## Executive Scorecard (Status Across All 1,195 Reference Files — Post Waves 1–5 Implementation)

> **Completed:** All **P0** (7 security defects + 15 runtime-breaking bugs), **P1** (native Rust MITM HTTPS/H2 SNI proxy & cert manager, Cloudflare Quick Tunnel / Tailscale Funnel / Headroom supervisor, `models.dev` catalog sync + runtime capability/pricing overrides, all 11 missing pure-HTTP/RPC executors, live quota circuit breakers / out-of-band recovery / Gemini 4 long decode / boot-shutdown orchestration), **P2** (all 31+ live provider quota fetchers, all 10 live `*Models.js` catalogs & provider probes, complete image/TTS/STT/search/fetch/video adapters, full multimodal Gemini native routing, SQLite `thoughtSignatureStore`, Headroom `/v1/compress` runtime compression, and all partial executor/translator gaps), and **P3** (all 10 CLI `connect`/`show` tools, `xai video` polling + MP4 download, root launcher `-n`/`-l`/PID takeover, and SvelteKit frontend fixes).
>
> **Remaining Boundary (P4 only):** Environment-gated external drivers outside a single `#![forbid(unsafe_code)]` Rust binary (Playwright headless Chromium, `wreq-js` TLS ClientHello forging, `devin-cli` subprocess, in-process JS `pxpipe`, AWS SDK INI/SSO/STS/IMDS, and OS desktop tray/cloud sync).

| Reference Area | Ref Files | Complete / Parity | Partial / Ref-Inherited | Remaining (P4 External Driver / Env-Gated) |
|---|---:|---:|---:|---:|
| `open-sse/executors/**` | 68 | 44 | 0 | 24 *(Playwright / `wreq-js` / `devin-cli`)* |
| `open-sse/translator/**` + `transformer/**` | 57 | 57 | 0 | 0 |
| `open-sse/providers/**` + `open-sse/config/**` | 188 | 188 | 0 | 0 |
| `open-sse/handlers/**` + `src/sse/**` | 86 | 85 | 0 | 1 *(cloudSync)* |
| `open-sse/services/**` (incl. 27 `usage/*`) | 70 | 62 | 0 | 8 *(Playwright browser/webLogin)* |
| `open-sse/utils/**` + `shared/**` + `lib/**` | 59 | 55 | 0 | 4 *(TLS clients / AWS SSO-IMDS)* |
| `open-sse/rtk/**` | 27 | 25 | 0 | 2 *(`pxpipe`)* |
| `src/app/api/**` (route paths 182/182 mounted) | 182 | 180 | 0 | 2 *(web-login, pxpipe)* |
| `src/lib/**` | 140 | 134 | 0 | 6 *(pxpipe, appUpdater, tray/cloud)* |
| `src/mitm/**` | 17 | 17 | 0 | 0 *(native Rust TLS SNI server)* |
| `custom-server.js`, `src/proxy.js`, `dashboardGuard.js`, `instrumentation.js`, `next.config.mjs` | 5 | 5 | 0 | 0 |
| `cli/**` (launcher, TUI, tray, commands) | 31 | 23 | 0 | 8 *(OS tray, autostart)* |
| Frontend UI (`src/app/(ui)` + `src/shared` + `src/store` + `src/i18n`) → `web/src/**` | 233 | 229 | 4 *(custom SVG charts + 3 ref-inherited)* | 0 |

---

## P0 — Critical Security Defects & Broken Runtime Flows (Fix Immediately)

### P0.1 Security Vulnerabilities & Auth Bypasses
- [x] **SAML 2.0 ACS auth bypass — zero XMLDSig verification**
  - Ref: `_reference_9router/src/lib/auth/saml.js`, `src/app/api/auth/saml/callback/route.js`
  - Rust: `src/server/api/sso.rs`
  - Fixed: Full XMLDSig cryptographic verification (arena XML DOM rejecting XXE/DOCTYPE, Exclusive/Inclusive C14N, SHA-1/256/384/512 digests, X.509 SPKI RSA PKCS#1 v1.5 & ECDSA P-256 verification against `settings.samlCert`, `NotBefore`/`NotOnOrAfter` + 5m skew, `AudienceRestriction`, `baseUrl`, default `{origin}/api/auth/saml/metadata`, custom attribute extraction, and OIDC `authMode` guard).
- [x] **Dashboard auth guard bypass via client-side SPA navigation on `/` and `/landing`**
  - Ref: `_reference_9router/src/dashboardGuard.js:282-285`
  - Rust/Web: `src/server/guard.rs`, `web/src/routes/+page.svelte`, `web/src/routes/landing/**`, `web/src/routes/dashboard/+layout.svelte`
  - Fixed: Server-side browser redirect on `/` + client session checks in `dashboard/+layout.svelte`, `+page.svelte`, and landing navigation.
- [x] **`prefetch_remote_images` SSRF redirect bypass, DNS-rebinding TOCTOU & MIME spoofing**
  - Ref: `_reference_9router/open-sse/translator/concerns/image.js:92-115`, `prefetch.js:34-68`
  - Rust: `src/translator/concerns/prefetch.rs`
  - Fixed: Uses `no_redirect_client_for`, blocked host list + IPv4-mapped IPv6 checks, 10 MiB streaming cap, strict magic-byte validation only, and traverses `OpenAiResponses`, Gemini `fileData.fileUri`, and Antigravity `request.contents`.
- [x] **SSRF check ordering bug on `/v1/web/fetch`**
  - Ref: `_reference_9router/open-sse/handlers/fetch/index.js`
  - Rust: `src/handlers/media.rs`
  - Fixed: `validate_public_http_url` runs before `try_provider_web_fetch` and `require_api_key_env` is enforced.
- [x] **Untrusted `x-9r-*` & `x-forwarded-for` headers not stripped from downstream `HeaderMap`**
  - Ref: `_reference_9router/custom-server.js:55-72`
  - Rust: `src/server/peer.rs`, `src/server/guard.rs`
  - Fixed: `scrub_request_headers` strips untrusted `x-9r-*` and `x-forwarded-for`; `strip_h2c_upgrade_headers` strips `Upgrade: h2c`/`HTTP2-Settings`.
- [x] **MCP bridge arbitrary DB command execution & broken `browsermcp` (always 404)**
  - Ref: `_reference_9router/src/app/api/mcp/[plugin]/sse/route.js`, `src/lib/mcp/stdioSseBridge.js`
  - Rust: `src/server/api/mcp.rs`, `src/main.rs`
  - Fixed: Enforces `LOCAL_STDIO_PLUGINS` preset allowlist (`browsermcp`), shared persistent child per plugin with idle timeout + `kill_all_bridges()` on shutdown, and `smartFilterText`/`collapseRepeated`/`filterFrame`.
- [x] **`selfHosted` TTS security regression — falls back to `api.openai.com`**
  - Ref: `_reference_9router/open-sse/handlers/ttsProviders/selfHosted.js`
  - Rust: `src/handlers/media_adapters.rs`
  - Fixed: Refuses with HTTP 400 when `baseUrl` is missing.

### P0.2 Runtime-Breaking Bugs in Already-Ported Features
- [x] **`export_registry.mjs` strips OAuth `clientId`/`clientSecret` for 5 providers, breaking runtime OAuth refresh**
  - Ref: `_reference_9router/open-sse/providers/shared.js:110-119`, `open-sse/providers/registry/{antigravity,gemini-cli,gemini,google-ai-plan,iflow}.js`
  - Rust: `src/executor/default.rs`, `src/server/api/oauth_engine.rs`
  - Fixed: Shared `fallback_oauth_client()` supplies public CLI OAuth credentials for `antigravity`, `gemini-cli`, `gemini`, `google-ai-plan`, and `iflow` when env vars aren't set.
- [x] **`build_url` early-return makes `xiaomi-tokenplan` regional routing & `kimi` Platform API key routing DEAD CODE**
  - Ref: `_reference_9router/open-sse/executors/xiaomi-tokenplan.js`, `open-sse/executors/kimi.js:10-27`
  - Rust: `src/executor/default.rs`
  - Fixed: Regional `xiaomi-tokenplan` and `kimi` Platform API key routing run before `runtime_transport["baseUrl"]` early return and inspect `runtime_transport.format`.
- [x] **`google-ai-plan` response translation, DPoP refresh & 403 backoff completely missing**
  - Ref: `_reference_9router/open-sse/executors/google-ai-plan.js` (684L), `open-sse/services/googleAiPlanAuth.js`
  - Rust: `src/executor/providers.rs`, `src/executor/default.rs`, `src/executor/mod.rs`
  - Fixed: Full `InteractionsToGemini` SSE/JSON response translation, `gaip1:` thought signatures, forced `stream: true`, ES256 DPoP refresh with `use_dpop_nonce`/clock-skew retry, 403 `PERMISSION_PROPAGATION` backoff, and partner quota error classifier.
- [x] **`opencode` free-tier fingerprint broken when caller sends tools + `pipeline.rs` never restores renamed tools on translated streams**
  - Ref: `_reference_9router/open-sse/executors/opencode.js` (545L), `open-sse/utils/opencodeFingerprint.js`, `open-sse/translator/index.js`
  - Rust: `src/translator/concerns/web_tools.rs`, `src/translator/pipeline.rs`, `src/executor/default.rs`
  - Fixed: Full `opencodeFingerprint` tool concealment/injection when `body.tools` is non-empty, `restore_tool_names_map` across all `translate_response` branches, Responses normalization, and 8-attempt 429 `"overloaded"` backoff.
- [x] **`grok-cli` double `transform_grok_cli_request` call (double turn increment + mismatched `req_id`)**
  - Ref: `_reference_9router/open-sse/executors/grok-cli.js`
  - Rust: `src/executor/default.rs`, `src/executor/providers.rs`
  - Fixed: Single transform per request + deterministic machine-id fallback for `x-grok-agent-id`.
- [x] **`kiro` outdated `0.8.0` UA, unconditional 403 `profileArn`, missing model normalization & broken multi-chunk tool streaming**
  - Ref: `_reference_9router/open-sse/executors/kiro.js`, `open-sse/config/{kiroClient,kiroConstants}.js`, `open-sse/translator/{request/openai-to-kiro,concerns/kiroConversation,response/kiro-to-openai,response/kiro-to-claude}.js`
  - Rust: `src/executor/providers.rs`, `src/executor/default.rs`, `src/translator/request/openai_to_kiro.rs`, `src/translator/response/kiro_to_openai.rs`
  - Fixed: `KIRO_IDE_VERSION = "1.4.154"`, conditional `profileArn` injection + `fetch_kiro_profile_arn` on refresh, `us-east-1` `codewhisperer` pinning, `normalize_kiro_upstream_model_id` (`-agentic`/`-thinking`), `canonicalize_kiro_conversation`, and `toolUseId`-correlated streaming tool deltas.
- [x] **`commandcode` non-stream 502, swallowed mid-stream errors & broken session affinity**
  - Ref: `_reference_9router/open-sse/executors/commandcode.js` (320L), `open-sse/translator/{request/openai-to-commandcode,response/commandcode-to-openai}.js`
  - Rust: `src/handlers/chat_core.rs`, `src/stream/sse.rs`, `src/stream/transform.rs`, `src/translator/request/openai_to_commandcode.rs`, `src/translator/response/commandcode_to_openai.rs`
  - Fixed: NDJSON initial-frame error peek + 502/503/504 retry, non-stream NDJSON-to-OpenAI JSON folding, mid-stream `{"type":"error"}` surfacing, deterministic `to_commandcode_session_uuid`, and real `current_dir()`.
- [x] **`minimax-code` quota 403 wastes single-use OAuth refresh token before 429 failover**
  - Ref: `_reference_9router/open-sse/executors/minimax-code.js:54-79`
  - Rust: `src/executor/default.rs`, `src/executor/providers.rs`
  - Fixed: `normalize_minimax_quota_response` remaps quota 402/403 → 429 inside `DefaultExecutor::execute()` before OAuth refresh triggers.
- [x] **Token-saver pipeline runs PRE-translation + Custom Prompt preset/Claude OAuth 429 bugs**
  - Ref: `_reference_9router/open-sse/handlers/chatCore.js:246-355`, `open-sse/rtk/systemInject.js:233-240`, `src/sse/handlers/chat.js:340-355`
  - Rust: `src/handlers/chat.rs`, `src/handlers/chat_core.rs`, `src/rtk/mod.rs`
  - Fixed: Post-translation pipeline (`RTK → REA Allow → Caveman → Ponytail → CustomPrompt`) preserving Codex `prompt_cache_key`, preset lookup by `"name"`, `customPromptEnabled == false` guard, Claude identity block preservation at `system[0]`, and CommandCode/Kiro format support.
- [x] **Xiaomi MiMo browser login reverse-proxy (`src/proxy.js`) completely missing**
  - Ref: `_reference_9router/src/proxy.js:13-69`
  - Rust: `src/server/guard.rs`
  - Fixed: Full Xiaomi MiMo cookie-jar reverse-proxy middleware for `9r_mimo_login` and `/__mimo_login/`.
- [x] **SystemOne `{model}` URL substitution bug & missing 401 refresh**
  - Ref: `_reference_9router/open-sse/handlers/systemoneCore.js:95-97`
  - Rust: `src/handlers/systemone.rs`
  - Fixed: Substitutes raw `model` into `{model}` URL placeholder while keeping short selector in body, plus 401/403 OAuth refresh retry.
- [x] **Missing routes `/v1/images/edits` and `/v1/fetch`**
  - Ref: `_reference_9router/open-sse/handlers/imageGenerationCore.js`, `open-sse/handlers/fetch/index.js`
  - Rust: `src/server/mod.rs`, `src/handlers/media.rs`, `src/handlers/media_adapters.rs`
  - Fixed: Mounted `/v1/images/edits`, `/v1/v1/images/edits`, `/api/v1/images/edits` and `/v1/fetch`, `/v1/v1/fetch`, `/api/v1/fetch`.
- [x] **`POST /api/models/test` & `POST /api/providers/[id]/test-models` broken under `requireApiKey` & starves reasoning models**
  - Ref: `_reference_9router/src/app/api/models/test/{ping.js,route.js}`, `providers/[id]/test-models/route.js`
  - Rust: `src/server/api/providers_ext.rs`
  - Fixed: Attaches internal CLI + API key headers, `max_tokens: 1024`, reasoning `length` soft-pass, semantic response validation + Cline envelope unwrapping, removed `.take(6)` cap, and dispatches every model by `kind`.
- [x] **OIDC Test response field mismatch breaks Profile SSO UI**
  - Ref: `_reference_9router/src/app/api/auth/oidc/test/route.js:67-80`, `src/lib/auth/oidc.js:144-210`
  - Rust: `src/server/api/sso.rs`
  - Fixed: Added `probe_oidc_client_secret` and exact `{ ok, issuerUrl, clientSecretTested, clientSecretValid, ... }` response contract.
- [x] **Frontend runtime i18n `translate()` reactivity broken**
  - Ref: `_reference_9router/src/i18n/RuntimeI18nProvider.js:11-28`
  - Web: `web/src/lib/i18n/{state.svelte.js,runtime.js,RuntimeI18nProvider.svelte}`
  - Fixed: Reactive `$state` revision counter read by `translate()`/`getCurrentLocale()` and bumped on dictionary load / locale change.
- [x] **Live Console Logs completely dead (0 producers)**
  - Ref: `_reference_9router/src/lib/consoleLogBuffer.js`, `src/instrumentation.js`
  - Rust: `src/telemetry.rs`
  - Fixed: `ConsoleCaptureLayer` (`tracing_subscriber::Layer`) wired into `init_tracing()` feeding global live console buffer shared with `LiveEventHub`.

---

## P1 — Major Unported Subsystems, Missing Pure-HTTP Executors & Stubbed APIs

### P1.1 Entire MITM HTTPS/TLS Proxy Server & Cert Generator Missing (`src/mitm/` — 17 files)
- Ref: `_reference_9router/src/mitm/{server,manager,config,antigravityIdeVersion,dbReader,logger,paths,winElevated}.js`, `src/mitm/cert/{rootCA,generate,install}.js`, `src/mitm/dns/dnsConfig.js`, `src/mitm/handlers/{base,antigravity,copilot,kiro,cursor}.js`, `src/lib/mitmAliasCache.js`
- Rust: `src/mitm/{mod,cert,config,dns,handlers,server}.rs`, `src/server/api/cli_tools/mitm.rs`
- Completed:
  - [x] Native Rust port-443 HTTPS/HTTP2 TLS SNI server (`src/mitm/server.rs`), pure-Rust X.509 v3 Root CA + dynamic per-SNI leaf cert generator (`src/mitm/cert.rs`), RFC 1035 `8.8.8.8` DNS bypass (`src/mitm/dns.rs`), ALPN H2/H1 passthrough, `/_mitm_health`, `kill_port_443`, and all 4 IDE interception handlers (`antigravity`, `copilot`, `kiro` incl. AWS EventStream binary encoder, `cursor` ConnectRPC/protobuf).
  - [x] Root CA trust-store install/uninstall (macOS `security`, Linux `update-ca-*` + `certutil` NSS, Windows `certutil` + `NODE_EXTRA_CA_CERTS`), AES-256-GCM `mitmSudoEncrypted`, `.mitm.lock`, crash auto-restart loop, Windows UAC elevation helper, and `<DATA_DIR>/mitm/aliases.json` write-through cache.

### P1.2 Cloudflare Tunnel & Tailscale Funnel Heavily Stubbed / Fabricated (`src/lib/tunnel/` — 14 files)
- Ref: `_reference_9router/src/lib/tunnel/{index,cloudflare/*,tailscale/*,shared/*}.js`
- Rust: `src/server/api/aux_services.rs`
- Completed:
  - [x] `POST /api/tunnel/enable`: Real `ensure_cloudflared` auto-download with live progress, piped stderr parsing for real `https://*.trycloudflare.com` URL, Worker `/api/tunnel/register`, public DNS + `/api/health` probe, persistent `state.json`/PID, and exit/network/sleep watchdog.
  - [x] `POST /api/tunnel/tailscale-install`: Real streaming SSE installer across macOS (`brew`/`.pkg`), Linux (`install.sh`), and Windows (MSI).
  - [x] `POST /api/tunnel/tailscale-enable` & `GET /api/tunnel/tailscale-check`: Custom `tailscaled` daemon startup, interactive login `authUrl`/`needsLogin`, `funnelNotEnabled`/`enableUrl`, TLS cert provisioning, and watchdog.

### P1.3 Model Catalog Sync & Runtime Capability/Pricing Overrides Stubbed
- Ref: `_reference_9router/src/lib/modelCatalog/sync.js`, `open-sse/providers/{catalogOverride,customCapsOverride}.js`, `src/instrumentation.js:8-17`
- Rust: `src/catalog.rs`, `src/server/api/models_mgmt.rs`, `src/registry/capabilities.rs`, `src/pricing.rs`
- Completed:
  - [x] `GET`/`POST /api/models/catalog-sync`: Real `https://models.dev/api.json` fetch with ETag 304, atomic `model-catalog.json` & `model-catalog-raw.json` writes, 24h scheduler (`MODEL_CATALOG_SYNC=off` opt-out), and exact reference JSON shape.
  - [x] Wired `catalogOverride` (`model-catalog.json` modalities/limits/pricing) and `customCapsOverride` (SQLite `customModels[].caps`) into `capabilities.rs` and `pricing.rs`.

### P1.4 Missing Pure-Network Chat Executors (Implemented & Dispatched in `DefaultExecutor`)
- [x] **`qoder` & `qoder-cn`** (`src/executor/qoder_zed.rs`) — Pure-Rust MD5/AES-128-CBC/RSA-PKCS1 COSY signing, 19 `Cosy-*` headers, WAF body encoding, image uploads, 200K/400K/1M context tiering, 10605 queue polling, SSE coalescer & billing-block wrapper.
- [x] **`zed`** (`src/executor/qoder_zed.rs`) — Runtime `POST /client/llm_tokens` (50m cache), `x-zed-expired-token` retry, `GET /models` provider lookup, `cloud.zed.dev/completions` envelope, and NDJSON→OpenAI SSE translation.
- [x] **`xiaomi-mimo`** (`src/executor/qoder_zed.rs`) — Dual API-key + account-service cookie route (`/api/route/chat/completions`), `reasoning_effort`→`output_config.effort`, and 401 cookie invalidation retry.
- [x] **`cursor`** (`src/executor/rpc_providers.rs`) — HTTP/2 duplex `AgentService/Run` & `StreamUnifiedChatWithTools`, full protobuf wire codec, ConnectRPC gzip/zlib/deflate decode, checksum/UUIDv5, and Cursor 3.34 DPoP `session_rt_` ES256 refresh.
- [x] **`deepseek-web`** (`src/executor/web_http.rs`) — Exact 23-round Keccak `DeepSeekHashV1` SHA3-256 PoW solver, full session lifecycle, `DeepSeekSseParser` + 750ms drain terminator, and `deepseekWebTools` tool binding + repair retry.
- [x] **`perplexity-web`** (`src/executor/web_http.rs`) — Pure-HTTP cookie/Bearer SSE client, `MODEL_MAP`/`THINKING_MAP`, FNV-1a follow-up session cache, and incremental SSE→OpenAI parser.
- [x] **`uc-web`** (`src/executor/web_http.rs`) — Pure-HTTP Clerk JWT refresh + 24 image & 32 video models + HEAD polling.
- [x] **`veoaifree-web`** (`src/executor/web_http.rs`) — Pure-HTTP WordPress AJAX nonce/cookie-jar image & video generator + SSRF-hardened MP4 download.
- [x] **`chatgpt-web` pure-HTTP subset** (`src/executor/web_http.rs`) — Exact FNV-1a Sentinel PoW solver, `/backend-api/f/conversation`, `delta_encoding: v1` JSON patch state machine, `chatgptWebTools`, image magic-byte sniffing, and `picture_v2` image gen.
- [x] **`trae`** (`src/executor/rpc_providers.rs`) — Full 2-step SOLO session/events protocol (`POST /chat_sessions` → `GET /events`).
- [x] **`windsurf`** (`src/executor/rpc_providers.rs`) — Full 77-entry `WINDSURF_MODEL_ALIAS_MAP`, gRPC-web+proto `GetChatMessage` codec & trailer parser.

### P1.5 Live Quota Circuit Breakers, Out-of-Band Recovery, Long Decode & Startup/Shutdown Orchestration
- [x] **Antigravity Live Quota Cache & 3-Strike Circuit Breaker** (`src/routing/quota_guard.rs`, `src/routing/credentials.rs`, `src/handlers/chat.rs`, `src/handlers/chat_core.rs`) — Live model/family bucket quota cache + pre-flight exhausted-model skip + 3-strike 60s→15m RAM circuit breaker.
- [x] **Antigravity 429 Content-Fingerprinted Replay Guard** (`src/routing/quota_guard.rs`, `src/handlers/chat_core.rs`, `src/handlers/chat.rs`) — SHA-256 request content fingerprinting, 2m→30m refusal replay cache, and per-request 429 retry budget.
- [x] **Claude & Codex Out-of-Band Quota Recovery** (`src/routing/quota_guard.rs`, `src/routing/credentials.rs`, `src/handlers/chat.rs`) — Throttled live usage probes releasing stale SQLite 429/rate-limit locks when live quota shows capacity.
- [x] **Gemini 4 Long Decode Multi-Hop Continuation** (`src/executor/rpc_providers.rs`, `src/handlers/chat_core.rs`) — Up to 20 `CONTINUATION` hops with merged streaming chunks and summed `usageMetadata`.
- [x] **Startup & Shutdown Orchestration** (`src/lifecycle.rs`, `src/main.rs`, `src/server/api/settings.rs`) — Wired deferred startup (`cleanup_provider_connections`, `start_model_catalog_sync`, `refresh_custom_caps_from_db`, tunnel/tailscale/MITM auto-resume + watchdog, `quotaAutoPing` for `claudeAutoPing`/`codexAutoPing` + `PUT /api/settings` reconfigure hook) and graceful shutdown teardown of lifecycle tasks, MCP bridges, `cloudflared`, Headroom, and MITM server/hosts.
- [x] **`h2c` Upgrade Downgrade** (`custom-server.js:80-124`) — `strip_h2c_upgrade_headers` in `src/server/guard.rs` strips `Upgrade: h2c`/`HTTP2-Settings`.

---

## P2 — Partial Implementations, Broken Media/Search/Usage Adapters & Missing Live Catalogs

### P2.1 Live Provider Quota Fetchers (`GET /api/usage/[connectionId]`) — Full Parity
- Ref: `_reference_9router/open-sse/services/usage.js` + 27 files in `open-sse/services/usage/*.js` + `minimaxCodeUsage.js`
- Rust: `src/server/api/usage_live.rs`
- [x] **All 11+ previously missing fetchers implemented**: `google-ai-plan`, `antigravity-weekly`, `qoder`, `qoder-cn`, `iflow`, `ollama`, `vercel-ai-gateway`, `groq`, `deeprelay`, `opendesign`/`opendesign-go`, `qwen`.
- [x] **All 18 protocol/normalization fetchers fixed**: `grok-cli` binary gRPC-web `GetGrokCreditsConfig`, `minimax-code*` MD5-signed credits API, `xiaomi-mimo` 2-phase SSO cookie, `cursor` Connect JSON, `kiro` 3-endpoint fallback + `KiroIDE` 1.4.154 UA + `profileArn`, `zed` `{userId} {token}`, `cline`/`clinepass` `workos:` + `buildClineHeaders`, `glm`/`glmt` global/CN hosts, plus normalized parsers for `antigravity`, `gemini-cli`, `github`, `kilocode`, `kimi`, `codebuddy-*`, `opencode-*`, `trae`, `windsurf`, `nous`.
- [x] **`claude` & `codex` gaps fixed**: `claude` `?force=1` cache bypass + 180s 429 cooldown + legacy retry without `?cedar_ember=1`; `codex` `ChatGPT-Account-ID`/`OpenAI-Beta`/`originator` headers on `/wham/usage`.

### P2.2 Dynamic Live Model Catalog Services (10/10 Implemented) & Provider Probes
- [x] **All 10 live `*Models.js` catalog services implemented** (`src/server/api/providers_ext.rs`): `clinepassModels`, `commandcodeModels`, `copilotModels`, `cursorModels` (ConnectRPC), `grokCliModels` (gRPC-web), `kimchiModels`, `kiroModels`, `minimaxModels`, `qoderModels` (COSY), and `zed` (`GET /models`).
- [x] **`GET /api/providers/[id]/models`** (`providers_ext.rs`): Wired all 15+ custom resolvers with exact reference capability schema (`contextLength`, `isVL`, `isReasoning`, `thinking_levels`, `maxOutputTokens`).
- [x] **`POST /api/providers/[id]/test` & `POST /api/providers/validate`** (`providers.rs`): Real OAuth token refresh + DB persistence (`refreshed: true`), connection proxy pool & Vercel relay support, all ~30 provider-specific probes (incl. `claude`/`kiro`/`kimi`), and `provider_node` lookup in `/validate`.
- [x] **`GET /api/providers/client`** (`providers_ext.rs`): Wired `backfill_codex_emails()` decoding JWT `email` / `chatgpt_account_id` / `chatgpt_plan_type` into DB.
- [x] **`GET/POST /api/combos/presets`** (`combos.rs`): Wired live `resolve_cursor_models` fetch for `source=cursor` with static fallback.

### P2.3 Media, STT, TTS, Search, Fetch, Video & Gemini Native Gaps
- [x] **Image Generation** (`src/handlers/media_adapters.rs`): Added `codex`, `antigravity`, `nanobanana`, `recraft`, `topaz`, `chatgpt-web`, `uc-web`, `veoaifree-web` (+ explicit 501 for browser-gated `gemini-web`/`grok-web`/`muse-web`); fixed `sdwebui`, async polling on `bfl`/`fal-ai`/`runwayml`, HF `modelMap`, Stability v2beta multipart, Cloudflare Flux-2 multipart, Gemini `inlineData`, OpenAI `bodyFields`/`headers`; added combo expansion, `urlToBase64`, DB-persisted 401 refresh, and `onUsage`.
- [x] **Text-to-Speech** (`src/handlers/media_adapters.rs`): Added pure-Rust RFC 6455 TLS WebSocket `edge-tts` (`Sec-MS-GEC`), `local-device` OS synth, `xiaomi-mimo`, `ollama-local`, SigV4 `aws-polly`; fixed `openrouter` SSE→WAV, `xai` `/v1/tts`, `genericFormats`, `google-tts` 200-char chunking, `minimax` CN/intl + `base_resp`, `playht` auth header, `cartesia` version; added combo expansion, multi-account fallback, and 401 refresh retry.
- [x] **Speech-to-Text** (`src/handlers/media.rs`, `media_adapters.rs`): Added `codexStt`, pure-Rust WebSocket `geminiLiveStt`, `xai`, `nvidia`; fixed `elevenlabs` `/v1/speech-to-text` + `model_id`; added multi-account fallback, 401 refresh retry, and `require_api_key_env`.
- [x] **Web Search** (`src/handlers/media_adapters.rs`): Ported `chatSearch` (8 providers + automatic failover), fixed `glm` Zhipu MCP JSON-RPC, `tinyfish` SSE, `xquik` GET, `desearch` multi-vertical `search_type`; added `webSearch` combos, rotation, `websearch:{id}` locks, and `onUsage`.
- [x] **Web Fetch** (`src/handlers/media.rs`, `media_adapters.rs`): Fixed `tinyfish` URL, `jina-reader` JSON + no-auth support, auto-provider selection, `webFetch` combos, account fallback, and `require_api_key_env`.
- [x] **Video Generation** (`src/handlers/video.rs`): Added `webProvider` (`uc-web`, `veoaifree-web`, explicit 501 for browser-gated `muse-web`/`grok-web`), `runwayml`/`fal-ai`/`minimax` video create & poll, and `key_access` enforcement on `handle_video_get`.
- [x] **Embeddings** (`src/handlers/embeddings.rs`): Checks `models[].params` (`input_type`) before injecting Nvidia default, validates enum, and omits unspecified `encoding_format`.
- [x] **Gemini Native `/v1beta/models/*`** (`src/handlers/gemini_native.rs`, `chat_core.rs`): Preserves full multimodal (`inlineData`/`fileData`), `functionCall`/`functionResponse`, `tools`, `toolConfig`, `thinkingConfig`, `safetySettings`, and `stopSequences` natively via `Format::Gemini` + `:countTokens`.

### P2.4 Partial Executor, Translator, Stream & Storage Details
- [x] **Executor partial gaps**: Completed `antigravity` schema/VALIDATED/`thoughtSignature`/429 ordering, `codex` full instructions/effort/SSE overload peek, `codebuddy` stream normalizer & refresh UA, `github` retry+relay on `/v1/messages` & `/responses`, `vertex-partner` project probe & explicit 401, `chatgpt` `earliestRefreshAt`/`scopes`/`no_redirect`, `claude` streaming thinking `connection_id` + live `claudeCliVersion` npm lookup + real `/api/oauth/profile` `account.uuid`, `bedrock` strict EventStream malformed-frame errors, and `background_refresh` `maxRefreshAgeMs` (Codex 8-day) + MiniMax desktop-broker lease renewal.
- [x] **Translator / Concern / Persistence partial gaps**: Ported full `systemPrompt.js` (`REA_ALLOW_TEXT`/`SAFETY_RULE_SIGNATURES`), `webTools.js` (`<tool>`/`_nonce`/DSML/loose-JSON/fuzzy matching), `openai_to_cursor` assistant `tool_use`, SQLite-persisted `thoughtSignatureStore` (`gemini_thought_signatures`, 7-day TTL), Smart Combo SystemOne `questions.route` + probability fallback + `custom`, all 7 translator debug stages, and Headroom process supervisor (`proxy.pid`/`proxy.log`/8s crash check/SIGTERM) + `/v1/compress` chat pipeline integration.

---

## P3 — CLI Subcommands, Launcher & Minor Frontend Polish

### P3.1 CLI & Launcher (`_reference_9router/cli/**` — 31 files vs `src/cli.rs` & `src/main.rs`)
- [x] **`9router.rs connect`** (`src/cli.rs`, `src/main.rs`, `src/server/api/cli_tools.rs`): Supports all 10 tools (`claude`, `codex`, `opencode`, `droid`, `crush`, `kilo`, `cline`, `pi`, `omp`, `jcode`) + `all` + aliases, remote login (`POST /api/auth/login`), API key lookup/creation, server model inheritance, `/v1/models` validation, `.bak-9router` backups, `0600` perms, and all flags (`--password`/`NINE_ROUTER_PASSWORD`, `--save`, `--key-name`, `--fable`/`--opus`/`--sonnet`/`--haiku`, `--print-env`, `--reset`, `--json`).
- [x] **`9router.rs show`** (`src/cli.rs`, `src/main.rs`, `src/server/api/cli_tools.rs`): Supports `--tools <list>`, `all` alias, `--json`, and tabular output with masked API keys, base URLs, tier models, and config paths.
- [x] **`9router.rs xai video`** (`src/cli.rs`, `src/main.rs`): Full submit → poll `GET /v1/videos/{id}` → atomic MP4 download with all flags (`--prompt`, `-o`/`--output`, `--duration`, `--aspect-ratio`, `--resolution`, `--image`, `--timeout`, `--poll-interval-ms`, `--url`, `-p`/`--port`, `-H`/`--host`, `--api-key`/`NINE_ROUTER_API_KEY`, `--json`).
- [x] **Root launcher flags** (`src/cli.rs`, `src/main.rs`, `src/telemetry.rs`): Wired `-n/--no-browser` (`NINE_ROUTER_NO_BROWSER` + CI/headless/test guards), `-l/--log` (`FileLogLayer` writing `<data_dir>/server.log`), and safe `stop_previous_instance` (`PidRecord` + port/binary verification).
- [x] **Interactive terminal UI** (`src/cli_tui.rs`, `src/cli.rs` `Command::Tui`): Ported `cli/src/cli/terminalUI.js` + all 5 `menus/*` sections (Providers incl. OAuth auth-code/device-code/API-key add and custom nodes, API Keys, Combos, CLI Tools for claude/codex/droid/openclaw/opencode/hermes, Settings incl. tunnel/RTK/Headroom/password/auth-mode), authenticated with the same `x-9r-cli-token` machine-id token as the reference client. Menus are numbered line input instead of raw-mode arrow keys (`utils/input.js#selectMenu`) — no TUI dependency. *(OS tray remains in P4.)*

### P3.2 Minor Frontend Svelte Parity & Hygiene Issues (`web/src/**`)
- [x] **`MonacoEditor.svelte`**: Real Vite `?worker` imports (`editor.worker` & `json.worker`) replacing no-op stub; deleted unused `constants/monaco.js`.
- [x] **`useDialogBehavior.svelte.js`**: Isolated `onCloseRef` in lightweight `$effect` so parent re-renders don't re-trigger scroll-lock/focus capture.
- [x] **`Toggle.svelte`**: Forwards `aria-label` and `...restProps`.
- [x] **Dead server-only Node utils removed** from `web/src/lib/shared/utils/` (`machineId.js`, `apiKey.js`, `machine.js`, `ssrfGuard.js`).
- [ ] **Charts (`UsageChart`, `ProviderBarChart`, `TopModelsChart`, `PxpipeClient`)**: Custom SVGs instead of `recharts` (functional with tooltips, slight spline/animation divergence).
- [ ] **Reference-inherited UI defects** *(also broken in `_reference_9router`)*: `basic-chat` posts to nonexistent `/api/dashboard/chat/completions`, `KiroOAuthWrapper` doesn't close modal on `"import-cli-proxy"`, legacy `/dashboard/providers/new` OAuth2 button has no `onclick`.

---

## P4 — Environment-Gated / External Drivers (Architectural Scope Boundary)

These modules depend on external binaries, headless Chromium, native TLS ClientHello forging, Node.js runtime libraries, or OS desktop shells outside a single `#![forbid(unsafe_code)]` Rust binary:

- [ ] **Playwright Headless Chromium Executors & Web-Login (16 files + 8 `open-sse/services/*`)**: `browserExecutableCheck.js`, `chatgpt-web` browser session/firstParty (5 files), `gemini-web` (6 files), `muse-web` (4 files), `browserPool`/`obscura`/`virtualDisplay`/`webLogin*`, and `POST /api/providers/web-login` (`aux_services.rs:1413-1434`).
- [ ] **`wreq-js` TLS ClientHello Impersonation**: `grok-web.js` + `grok-web-tools.js`, `claudeTlsClient.js`, `grokTlsClient.js`, `opencodeTlsClient.js`.
- [ ] **External Binary Subprocess Executor**: `devin-cli.js` (`devin acp` stdio JSON-RPC + MCP bridge; commented out in ref registry).
- [ ] **In-Process JS Library (`pxpipe`)**: `open-sse/rtk/pxpipe.js` & `src/lib/pxpipe/*` (`aux_services.rs:1139-1174,1384-1389` are explicit stubs).
- [ ] **AWS SDK Named Profiles / SSO / STS / IMDS for Bedrock**: `open-sse/shared/awsCredentials.js:125-309` (Rust `bedrock.rs` supports static keys + env vars; missing `~/.aws/config` INI/SSO `GetRoleCredentials`, STS `AssumeRole`, IMDS, and `ASIA...` temp-key-without-`sessionToken` guard).
- [ ] **Desktop OS Tray, Autostart & Cloud Sync**: `cli/src/cli/tray/*`, `src/sse/services/cloudSync.js`. *(Self-update is implemented natively in `src/update.rs` + `POST /api/version/update` + `9router.rs update`.)*

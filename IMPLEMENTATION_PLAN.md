# IMPLEMENTATION_PLAN.md — ninerouter milestones

Each milestone is small, ordered and verifiable. A milestone is complete only when
`cargo fmt --all -- --check`, `cargo check --all-targets`,
`cargo clippy --all-targets --all-features -- -D warnings` and `cargo test --all-targets`
all pass. Reference paths are relative to `./_reference_9router`.

Legend: `[x]` done · `[ ]` pending · owner in brackets (lead = integrating engineer,
claude/gemini/responses/pipeline/mgmt = parallel porting agents).

## M0 — Reference acquisition & scaffolding [lead]
- [x] Clone reference, `.gitignore`, Phase‑1 audit (`MIGRATION_AUDIT.md`)
- [x] Cargo package, module tree, release profile, lint policy
- [x] `scripts/export_registry.mjs` → `assets/registry.json` (computed PROVIDERS/PROVIDER_MODELS/PROVIDER_OAUTH)
- [x] Parity harness: `scripts/parity/{loader,register,stub,gen_golden,seed_cases}.mjs`, `tests/golden.rs`
- [x] MSVC environment helper `scripts/msvc-env.ps1`

## M1 — Core types [lead]
| Reference | Rust |
|---|---|
| `open-sse/translator/formats.js`, `services/provider.js` (detectFormat) | `src/formats.rs` |
| credentials object (`src/sse/services/auth.js`) | `src/types.rs`, `src/secret.rs` |
| `open-sse/utils/error.js`, `config/errorConfig.js` | `src/error.rs` |
| `open-sse/providers/*`, `config/providerModels.js`, `services/model.js` (alias maps) | `src/registry/{mod,models}.rs` |
- [x] Format enum + detection (+tests)
- [x] Secret newtype, Credentials
- [x] Registry snapshot loader, alias resolution, model helpers (+tests)
- [x] Error envelopes (`build_error_body`, `error_response`, `unavailable_response`, `format_provider_error`)

## M2 — Translator pipeline & shared concerns [pipeline]
| Reference | Rust |
|---|---|
| `translator/index.js` | `src/translator/{mod,pipeline,state}.rs` |
| `translator/schema/*` | `src/translator/schema.rs` |
| `concerns/{json,message,chunk,finishReason,reasoning,usage}.js`, `formats/maxTokens.js` | `src/translator/concerns/{mod,finish_reason,reasoning,usage}.rs` |
| `concerns/{thinking,thinkingUnified}.js` | `src/translator/concerns/thinking.rs` |
| `concerns/toolCall.js` | `src/translator/concerns/tool_call.rs` |
| `formats/openai.js` | `src/translator/formats/openai.rs` |
| `utils/sessionManager.js` (captureSessionId) | `src/translator/formats/session.rs` |
| `providers/capabilities.js`, `providers/thinkingLevels.js` | `src/registry/capabilities.rs` |
- [x] Registry of request/response translators, direct-route + OpenAI pivot
- [x] Schema constants, small concerns (+tests)
- [x] thinkingUnified (capture/apply/extract), tool-call repair, filterToOpenAIFormat, session id, capabilities
- [x] Golden cases for pipeline behaviour green

## M3 — Claude translators [claude]
| Reference | Rust |
|---|---|
| `request/openai-to-claude.js` | `src/translator/request/openai_to_claude.rs` |
| `request/claude-to-openai.js` | `src/translator/request/claude_to_openai.rs` |
| `response/claude-to-openai.js` | `src/translator/response/claude_to_openai.rs` |
| `response/openai-to-claude.js` | `src/translator/response/openai_to_claude.rs` |
| `formats/claude.js`, `utils/claudeCloaking.js` (cloak/decloak, prepare) | `src/translator/formats/claude.rs` |
| `concerns/claudeMessage.js` | `src/translator/concerns/claude_message.rs` |
- [x] All four translators + prepareClaudeRequest/ensureTrailingUserTurn/cloaking
- [x] Golden cases (text, tools, thinking, images, system arrays, tool results, errors) green

## M4 — Gemini / Ollama translators [gemini]
| Reference | Rust |
|---|---|
| `request/openai-to-gemini.js` (gemini, gemini-cli envelope, antigravity) | `src/translator/request/openai_to_gemini.rs` |
| `request/gemini-to-openai.js`, `request/antigravity-to-openai.js`, `request/openai-to-vertex.js` | `src/translator/request/*` |
| `response/gemini-to-openai.js`, `response/openai-to-antigravity.js` | `src/translator/response/*` |
| `request/openai-to-ollama.js`, `response/ollama-to-openai.js` | `src/translator/{request,response}/*ollama*` |
| `formats/gemini.js`, `concerns/image.js` (data-URI helpers) | `src/translator/formats/gemini.rs` |
- [x] Translators ported, golden cases green

## M5 — Responses API translators [responses]
| Reference | Rust |
|---|---|
| `request/openai-responses.js` | `src/translator/request/openai_responses.rs` |
| `response/openai-responses.js` | `src/translator/response/openai_responses.rs` |
| `formats/responsesApi.js` | `src/translator/formats/responses_api.rs` |
- [x] Both directions ported, golden cases green

## M6 — Persistence [lead]
| Reference | Rust |
|---|---|
| `src/lib/dataDir.js`, `src/lib/db/{paths,schema,migrate,driver}.js` | `src/config.rs`, `src/db/mod.rs` |
| `db/repos/{settings,connections,nodes,apiKeys,combos,alias}Repo.js`, `helpers/kvStore.js` | `src/db/repos/*.rs` |
| `db/repos/usageRepo.js` (insert/aggregate subset) | `src/db/repos/usage.rs` |
- [x] Schema identical to reference v2, WAL pragmas, repos with JSON flat-merge semantics (+tests)

## M7 — Auth & security [lead]
| Reference | Rust |
|---|---|
| `src/shared/utils/apiKey.js`, `machineId.js`, `keyLimits.js`, `keyAccess.js` | `src/auth/{api_key,machine_id}.rs` |
| `src/lib/auth/{dashboardSession,loginLimiter,trustedPeer}.js` | `src/auth/{session,limiter}.rs` |
| `src/dashboardGuard.js`, `custom-server.js` (peer IP) | `src/server/guard.rs` |
- [x] API key format/HMAC, machine id, JWT cookie, bcrypt, lockout, guard rules (+tests)

## M8 — Routing [lead]
| Reference | Rust |
|---|---|
| `open-sse/services/model.js`, `src/sse/services/model.js` | `src/routing/model.rs` |
| `open-sse/services/accountFallback.js`, `config/errorConfig.js` | `src/routing/fallback.rs` |
| `src/sse/services/auth.js` | `src/routing/credentials.rs` |
| `open-sse/services/combo.js` (fallback, round-robin) | `src/routing/combo.rs` |
- [x] Model/alias/node/combo resolution, error rules + backoff, model locks, fill-first/round-robin (+tests)

## M9 — Executor [lead]
| Reference | Rust |
|---|---|
| `open-sse/executors/base.js`, `default.js`, `index.js` | `src/executor/{mod,default}.rs` |
| `open-sse/utils/proxyFetch.js` (env proxies) | `src/executor/http.rs` |
- [x] URL building, auth descriptors + hooks, header merge, retry table, URL fallback, connect timeout, OAuth refresh grants (+mock-upstream tests)

## M10 — Streaming [lead]
| Reference | Rust |
|---|---|
| `utils/stream.js`, `streamHelpers.js`, `sseConstants.js`, `responsesStreamHelpers.js` | `src/stream/{mod,sse,transform}.rs` |
| `utils/usageTracking.js` | `src/usage.rs` |
| `utils/streamHandler.js` (stall watchdog, disconnect) | `src/stream/pipe.rs` |
- [x] Translate + passthrough modes, usage injection, [DONE] handling, terminal error frames (+tests)

## M11 — Chat orchestration [lead]
| Reference | Rust |
|---|---|
| `open-sse/handlers/chatCore.js`, `chatCore/{streaming,nonStreaming,sseToJson}Handler.js` | `src/handlers/{chat_core,non_stream,sse_to_json}.rs` |
| `src/sse/handlers/chat.js`, `open-sse/utils/{bypassHandler,clientDetector}.js` | `src/handlers/chat.rs` |
- [x] Format/target resolution, passthrough, translation, executor dispatch, 401/403 refresh, error results, account loop

## M12 — HTTP server & LLM endpoints [lead]
| Reference | Rust |
|---|---|
| `next.config.mjs` rewrites, `api/v1/*/route.js` | `src/server/mod.rs` |
| `api/v1/messages/count_tokens/route.js` | `src/handlers/count_tokens.rs` |
| `api/v1/models/route.js` (subset) | `src/handlers/models.rs` |
| `src/sse/handlers/embeddings.js`, `handlers/embeddingsCore.js` | `src/handlers/embeddings.rs` |
- [x] Router, CORS, body limit, rewrites, guard, graceful shutdown

## M13 — Management API [mgmt]
| Reference | Rust |
|---|---|
| `api/auth/{login,logout,status}`, `api/settings(+/require-login)` | `src/server/api/{auth,settings}.rs` |
| `api/keys(+/[id])`, `api/combos(+/[id])`, `api/models/alias` | `src/server/api/{keys,combos,aliases}.rs` |
| `api/providers(+/[id])`, `api/provider-nodes(+/[id])` | `src/server/api/{providers,nodes}.rs` |
| `api/health`, `api/version`, `api/init`, `api/usage/history` | `src/server/api/{misc,usage}.rs` |
- [x] Handlers with identical request/response JSON, validation messages and status codes (+tests)

## M14 — Static UI & ops [lead]
- [x] `--static-dir` SPA fallback, embedded SvelteKit + Tailwind CSS dashboard (`web/` → `ui/`), request-id/tracing spans, shutdown

## M15 — Parity suite [lead]
- [x] Integration tests with local axum mock upstreams (routing, fallback, retry, streaming, errors, CLI/env)
- [x] Golden suite fully green

## M16 — Differential check & smoke benchmark [lead]
- [x] Side-by-side JS vs Rust translator differential (golden harness) documented
- [x] Release binary size, cold start, idle RSS recorded in `MIGRATION_AUDIT.md` §7

## M17 — Packaging & docs [lead]
- [x] `[profile.release]` verified, multi-stage `Dockerfile` + `.dockerignore`
- [x] `README.md` (architecture, build/run, CLI/env/config reference, parity matrix, cleanup)

## M18 — Strict 1:1 Source-Faithful Frontend & Backend Parity Audit [lead]
- [x] Port all 26 reference pages (`_reference_9router/src/app/**`) and shared components/modals/i18n/styles 1:1 into SvelteKit 5 (`web/` → `ui/`, 0 `svelte-check` errors)
- [x] Audit & align all 176 `/api/*` routes (0 missing routes, 0 HTTP method gaps) across CLI tools (27 routes), OAuth (21 static + 33 dynamic providers), Providers/Nodes/Models/Availability, Auth/SSO/Settings/Locale/Shutdown, Usage/Quota/Translator, Aux managers (Tunnel/Headroom/pxpipe/MCP/Serverless deployers)
- [x] Audit & align core handlers (`chat`, `chat_core`, `sse_to_json`, `embeddings`, `systemone`, `video`, `media`, `models`, `gemini_native`), all specialized provider executors + Bedrock, streaming/Ollama/usage, routing/combos/capacity adapter, 9-filter RTK/Caveman/Ponytail/CustomPromptPairs, and SQLite v2 repos + WAL-safe `backup_db_lite`
- [x] Full verification gate green (`cargo fmt --all -- --check`, `cargo check --all-targets`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-targets` 267/267, `cargo build --release`)

## M19 - Upstream v0.6.5 sync, self-update & remaining gaps [lead]
| Reference | Rust |
|---|---|
| `src/lib/updater/updater.js`, `api/version/update/route.js` | `src/update.rs`, `POST /api/version/update`, `9router.rs update` |
| `open-sse/config/providerModels.js` live catalogs, `providerModelSync.js` | `src/catalog_providers.rs` |
| provider `thinkingLevels.js`, CodeBuddy capability tables | `src/registry/codebuddy.rs`, `capabilities::PATTERN_THINKING` |
| `open-sse/utils/reasoningRedaction.js` | `telemetry::{redact_reasoning,filter_reasoning_stream}` |
| `open-sse/translator/concerns/{codexSchema,webTools}.js` | `codex_schema.rs`, `web_tools.rs` |
| `open-sse/services/codexThinkingStore.js` (invalid-encrypted recovery half) | `src/executor/{default,providers}.rs` |
| `cli/src/cli/terminalUI.js` + `menus/*` | `src/cli_tui.rs` (`9router.rs tui`) |
- [x] Reference re-synced to v0.6.5 (`e6214d7`); `assets/{registry,pricing}.json` and all 92 golden expectations regenerated from the JS
- [x] Self-update: GitHub Releases check for startup and dashboard, mandatory SHA-256, same-filesystem swap, relaunch after graceful shutdown for `POST /api/version/update`
- [x] Per-provider live model catalogs (`kv` scope `providerModels`, 6h scheduler), thinking levels, CodeBuddy static catalog, reasoning redaction, capacity history stripping, Antigravity PKCE onboarding, Codex `persistent` effort, Codex tool-schema normalization, OpenCode free-tier fingerprint, Codex rejected-reasoning replay recovery
- [x] Interactive terminal UI (`9router.rs tui`): providers/keys/combos/CLI tools/settings, CLI-token auth, numbered line menus (no TUI dependency)
- [x] Gate green (`cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-targets` 435 lib + 27 suite tests)

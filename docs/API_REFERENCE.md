# API Reference

Complete HTTP contract for **`ninerouter`** — covering every LLM inference, media, web, Ollama, and `/api/*` management endpoint.

---

## 1. Authentication & Security Rules

`ninerouter` enforces `dashboardGuard` across every route:

| Route Group | Auth Requirement |
|---|---|
| **Public Health & Auth** (`/api/health`, `/api/init`, `/api/version`, `/api/settings/require-login`, `/api/auth/login`, `/api/auth/logout`, `/api/auth/status`) | Open (login enforces 5-fail progressive lockout and blocks remote default-password logins with `403 mustChangePassword`). |
| **LLM / Media Endpoints** (`/v1/*`, `/v1/v1/*`, `/api/v1/*`, `/v1beta/*`, `/codex/*`, `/responses`, `/api/tags`, `/api/chat`) | **Remote peers:** require a valid API key (`Authorization: Bearer sk-...`, `x-api-key`, `x-goog-api-key`, or `?key=`) or `x-9r-cli-token`. **Localhost peers** (`127.0.0.1` / `::1` without proxy headers): allowed when `settings.requireApiKey` is `false`; otherwise API key required. |
| **Management APIs** (`/api/*`) | Deny-by-default: require valid `auth_token` HttpOnly JWT cookie (from `POST /api/auth/login`) or `x-9r-cli-token` (generated from `DATA_DIR/machine-id` + `auth/cli-secret`). Localhost bypass applies only when `settings.requireLogin` is `false`. |
| **Local-Only Endpoints** (`/api/auth/reset-password`, `/api/shutdown`, `/api/version/shutdown`) | Strictly restricted to direct loopback TCP peers (`127.0.0.1` / `::1`) without forwarding headers. |

### Standard Error Envelope

All error responses from LLM routes return OpenAI-compatible JSON with `Access-Control-Allow-Origin: *`:

```json
{
  "error": {
    "message": "Detailed error description",
    "type": "rate_limit_error",
    "code": "rate_limit_exceeded"
  }
}
```

| HTTP Status | `error.type` | `error.code` |
|---:|---|---|
| `400` | `invalid_request_error` | `bad_request` |
| `401` | `authentication_error` | `invalid_api_key` |
| `402` | `billing_error` | `payment_required` |
| `403` | `permission_error` | `insufficient_quota` |
| `404` | `invalid_request_error` | `model_not_found` |
| `406` | `invalid_request_error` | `model_not_supported` |
| `429` | `rate_limit_error` | `rate_limit_exceeded` |
| `500` / `502` / `503` / `504` | `server_error` | `internal_server_error` / `bad_gateway` / `service_unavailable` / `gateway_timeout` |

When all accounts for a model are cooling down, `503` includes `Retry-After: <seconds>` and a human-readable suffix `(reset after 1m 12s)`.

---

## 2. LLM, Media & Web Endpoints

### Chat, Messages & Responses

| Method | Paths | Description |
|---|---|---|
| `POST` | `/v1/chat/completions`, `/v1/v1/chat/completions`, `/api/v1/chat/completions`, `/v1`, `/api/chat` | OpenAI Chat Completions (also auto-detects Claude/Gemini/Responses bodies). Supports `provider/model`, custom node `prefix/model`, aliases, and combos (`fallback`, `round-robin`, `smart`, `fusion`). |
| `POST` | `/v1/messages`, `/v1/v1/messages`, `/api/v1/messages` | Anthropic Messages API with bidirectional translation, OAuth cloaking, cache anchoring, and signed-thinking replay/recovery. |
| `POST` | `/v1/messages/count_tokens`, `/v1/v1/messages/count_tokens`, `/api/v1/messages/count_tokens` | Fast Anthropic-compatible token count estimator (`{"input_tokens": N}`). |
| `POST` | `/v1/responses`, `/v1/v1/responses`, `/api/v1/responses`, `/responses`, `/codex/{*path}` | OpenAI Responses API & Codex CLI passthrough/translation, including forced-stream SSE→JSON folding when `stream: false`. |
| `POST` | `/v1/responses/compact`, `/api/v1/responses/compact` | Forwards context compaction requests to upstream `/responses/compact`. |
| `POST` | `/v1beta/models/{model}:generateContent`, `/v1beta/models/{model}:streamGenerateContent` | Native Gemini REST & SSE endpoint (also mirrored under `/api/v1beta/models/*`). |

#### Special Routing Headers

- `x-session-id` / `x-claude-code-session-id` / `x-conversation-id`: Pins session identity for `smart` combo stickiness, Claude OAuth session hashing, and Antigravity trajectory labels.
- `x-claude-code-compaction: true` + `x-9router-compact-model: <provider/model>`: Overrides target model during Claude Code conversation compaction (falls back to `settings.compactModel`).

```bash
# Example: OpenAI client calling Anthropic Claude via ninerouter
curl -s http://127.0.0.1:20128/v1/chat/completions \
  -H "Authorization: Bearer sk-YOUR-KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "anthropic/claude-sonnet-4-5",
    "stream": true,
    "messages": [{"role": "user", "content": "Hello!"}]
  }'
```

### Models, Embeddings & Ollama

| Method | Paths | Description |
|---|---|---|
| `GET` | `/v1/models`, `/v1/v1/models`, `/api/v1/models`, `/v1beta/models` | OpenAI model catalog filtered by active connections, disabled models, custom models, combos, and per-key `accessAllow` restrictions. |
| `GET` | `/v1/models/info?id={alias}/{modelId}[&kind=...]` | Detailed single-model metadata including `capabilities`, `contextWindow`, `maxOutput`, `endpoint`, and active `pricing`. |
| `GET` | `/v1/models/{*model}` | OpenAI-standard single-model retrieval. |
| `POST` | `/v1/embeddings`, `/v1/v1/embeddings`, `/api/v1/embeddings` | OpenAI embeddings endpoint (supports built-in and `custom-embedding-*` nodes). |
| `GET` | `/api/tags` | Ollama-compatible model listing derived from active `/v1/models`. |

### Images, Audio, Web Fetch & Search

| Method | Paths | Request Body / Notes |
|---|---|---|
| `POST` | `/v1/images/generations` | OpenAI JSON `{ model: "openai/gpt-image-1", prompt, size, ... }`. |
| `POST` | `/v1/audio/speech` | OpenAI JSON `{ model: "openai/tts-1", input, voice, ... }`. |
| `POST` | `/v1/audio/transcriptions` | `multipart/form-data` with `model` (e.g. `openai/whisper-1`) and `file`; strips provider prefix before forwarding to upstream `/audio/transcriptions`. |
| `POST` | `/v1/web/fetch` | JSON `{ url, maxChars? }`. **SSRF-hardened**: rejects non-http(s), `localhost`/`.local`/`.internal`, RFC 1918 private IPs, loopback, link-local / cloud metadata (`169.254.169.254`), and disables redirects. Returns `{ url, status, contentType, title, content }`. |
| `POST` | `/v1/search` | JSON `{ query, provider?, max_results? }`. Routes through configured `tavily`, `brave-search`, `exa`, `serper`, or `perplexity` connection and returns `{ query, provider, results: [{ title, url, snippet }] }`. |

---

## 3. Management & Observability API (`/api/*`)

### Health, Version, Auth & Lifecycle

| Method | Path | Description |
|---|---|---|
| `GET` | `/api/health` | Returns `{"ok": true}`. |
| `GET` | `/api/init` | Returns `200 Initialized`. |
| `GET` | `/api/version` | Returns `{ currentVersion, latestVersion, hasUpdate }`. |
| `GET` | `/api/auth/status` | Returns `{ requireLogin, authenticated, hasPassword, isDefaultPassword, isLocal }`. |
| `POST` | `/api/auth/login` | `{ password }` → sets HttpOnly `auth_token` cookie (24h HS256 JWT). |
| `POST` | `/api/auth/logout` | Clears `auth_token` cookie. |
| `POST` | `/api/auth/reset-password` | *(Local-only)* Resets password hash in SQLite to default / `INITIAL_PASSWORD`. |
| `POST` | `/api/shutdown`, `/api/version/shutdown` | *(Local-only)* Triggers graceful Axum server drain and clean process exit. |
| `GET` / `POST` | `/api/locale` | Get or set UI locale (`en`, `vi`, `zh`, `zh-CN`, `zh-TW`, `ja`, `ko`, `es`, `fr`, `de`, `pt`, `ru`, `id`); sets `NEXT_LOCALE` cookie. |

### Settings, Database Backup & Proxy Pools

| Method | Path | Description |
|---|---|---|
| `GET` / `PATCH` | `/api/settings` | Read or merge runtime settings (`requireLogin`, `requireApiKey`, `fallbackStrategy`, `stickyRoundRobinLimit`, `comboStrategy`, `comboStrategies`, `capacityAdapter`, `customPromptEnabled`, `customPrompt`, `enableObservability`, `outboundProxy*`, `compactModel`, password rotation via `currentPassword` + `newPassword`). |
| `GET` | `/api/settings/require-login` | Public check returning `{ requireLogin }`. |
| `GET` / `POST` | `/api/settings/database` | Full JSON database export (`x-9r-password` header) and transactional import (`{ password, ...snapshot }`). |
| `POST` | `/api/settings/proxy-test` | `{ proxyUrl }` → tests connectivity through an HTTP/HTTPS/SOCKS5 proxy. |
| `GET` / `POST` | `/api/proxy-pools` | List (`?includeUsage=true`) or create named proxy/relay pools (`http`, `vercel`, `cloudflare`, `deno`, `netlify`, `strictProxy`). |
| `GET` / `PUT` / `DELETE` | `/api/proxy-pools/{id}` | Fetch, update, or delete a proxy pool. |
| `POST` | `/api/proxy-pools/{id}/test` | Probe a stored proxy pool and persist `testStatus` / `lastTested`. |

### Providers, Custom Nodes & OAuth Token Import

| Method | Path | Description |
|---|---|---|
| `GET` / `POST` | `/api/providers` | List all connections (secrets redacted) or create a new API-key/OAuth/Bedrock connection. |
| `GET` / `PUT` / `DELETE` | `/api/providers/{id}` | Manage a single connection (`priority`, `isActive`, `defaultModel`, `apiKey`, `providerSpecificData`, per-connection proxy). |
| `POST` | `/api/providers/{id}/test` | Live credential probe (supports OpenAI, Anthropic, Gemini, GitHub, Ollama Local, and AWS Bedrock SigV4 `foundation-models`). |
| `GET` / `PUT` | `/api/providers/{id}/overrides` | Read or update `settings.providerOverrides[provider]` (custom headers, `connectTimeoutMs`). |
| `POST` | `/api/providers/validate` | Validate credentials (`provider`, `apiKey`, `providerSpecificData`) before saving. |
| `POST` | `/api/providers/test-batch` | `{ mode: "provider"\|"oauth"\|"free"\|"apikey"\|"compatible"\|"all", providerId? }` → sequential health check with summary. |
| `POST` | `/api/providers/reorder` | `{ ids: [...] }` → atomically reassign connection priorities `1..N`. |
| `GET` / `POST` | `/api/provider-nodes` | List or create custom `openai-compatible` (`chat`/`responses`), `anthropic-compatible`, or `custom-embedding` nodes. |
| `POST` | `/api/provider-nodes/validate` | `{ baseUrl, apiKey?, type? }` → probe a custom node before creating it. |
| `PUT` / `DELETE` | `/api/provider-nodes/{id}` | Update node metadata (propagates `prefix`/`baseUrl`/`apiType` to child connections) or delete node + children. |
| `POST` | `/api/oauth/import` | Generic OAuth/access-token importer (`{ provider, accessToken, refreshToken?, expiresAt?, email?, name?, projectId?, providerSpecificData? }`). |
| `POST` | `/api/oauth/codex/import-token` | Import a ChatGPT/Codex JWT access token (decodes `email`, `chatgpt_account_id`, `chatgpt_plan_type`, `exp`). |
| `POST` | `/api/oauth/codex/bulk-import` | `{ tokens: [...] }` → bulk Codex token import. |
| `POST` | `/api/oauth/kiro/api-key`, `/api/oauth/kiro/import`, `/api/oauth/cursor/import`, `/api/oauth/iflow/cookie`, `/api/oauth/gitlab/pat`, `/api/oauth/zed/import` | Provider-specific token/PAT/cookie import routes. |

### Combos, API Keys, Models & Pricing

| Method | Path | Description |
|---|---|---|
| `GET` / `POST` | `/api/combos` | List or create model combos (`name`, `models[]`, `kind?`). |
| `GET` / `PUT` / `DELETE` | `/api/combos/{id}` | Fetch, update (resets in-memory rotation & sticky sessions), or delete a combo. |
| `GET` / `POST` | `/api/combos/presets` | Preview (`?source=cursor\|claude`) or batch-create default client-alias combos. |
| `GET` / `POST` | `/api/keys` | List or mint HMAC-signed API keys (`name`, `accessRestricted`, `accessAllow[]`, `limitType`, `limitValue`, `limitReset`, `expiresAt`). |
| `GET` / `PUT` / `DELETE` | `/api/keys/{id}` | Inspect, update quotas/allowlists, or revoke an API key. |
| `GET` / `PUT` / `DELETE` | `/api/models/alias` | Manage model aliases (`{ alias, model }`, `DELETE ?alias=...`). |
| `GET` / `POST` / `DELETE` | `/api/models/custom` | Manage custom model entries per provider alias. |
| `GET` / `POST` / `DELETE` | `/api/models/disabled` | Hide specific models from `/v1/models`. |
| `GET` / `POST` | `/api/models/availability` | Inspect active cooldowns/unavailable models; `POST { action: "clearCooldown", provider?, model?, connectionId? }` clears locks immediately. |
| `POST` | `/api/models/test` | `{ model, kind? }` → live internal ping returning `{ ok, status, latencyMs, error }`. |
| `GET` / `PATCH` / `DELETE` | `/api/pricing` | Inspect merged pricing catalog (`assets/pricing.json` + SQLite overrides), upsert custom per-million USD rates, or reset overrides. |

### Translator Debugger & Usage Analytics

| Method | Path | Description |
|---|---|---|
| `POST` | `/api/translator/translate` | `{ step: 1\|2\|3, body }` → inspect format detection (step 1), OpenAI pivot (step 2), and final target wire body + URL + redacted headers (step 3). |
| `GET` | `/api/usage/history?limit=100` | Most recent usage log rows (`1..1000`). |
| `GET` | `/api/usage/stats?period=today\|24h\|7d\|30d\|60d\|all` | Aggregated totals, USD cost, by-provider, by-model, and `_meta.totalRequestsLifetime`. |
| `GET` | `/api/usage/chart?days=30` | Daily time-series breakdown (`1..365` days). |
| `GET` | `/api/usage/providers` | Distinct providers observed in usage history. |
| `GET` | `/api/usage/stream` | Live SSE stream (`event: activity`, periodic stats frames, `: ping` keepalive). |
| `GET` | `/api/usage/request-details?page=1&pageSize=20&provider=...` | Paginated observability logs (`request`/`response` conversation bodies redacted for safety). |
| `POST` | `/api/usage/{connectionId}/claude-reset`, `/api/usage/{connectionId}/codex-reset-credits` | Clear cooldown locks and restore `active` status for a connection. |

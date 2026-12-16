# Migration Guide: `decolua/9router` (Node.js) → `ninerouter` (Rust)

`ninerouter` is designed as a **zero-data-loss, drop-in replacement** for an existing `decolua/9router` installation. Your existing `DATA_DIR`, SQLite database (`db/data.sqlite`), `.env` file, JWT secret, machine ID, dashboard password, API keys, provider connections, custom nodes, proxy pools, combos, aliases, pricing overrides, and usage history work out of the box.

---

## 1. Compatibility Checklist

| Artifact in `DATA_DIR` | Compatibility | Notes |
|---|---|---|
| `db/data.sqlite` (Schema v2) | **Byte-compatible (bidirectional)** | Exact same 10 tables, columns, WAL mode, JSON encodings, and `_meta` keys (`schemaVersion`, `backupSchemaVersion`, `appVersion`, `migratedAt`, `totalRequestsLifetime`). |
| `db/data.sqlite` (Older Schema v1) | **Auto-upgraded safely** | Creates a timestamped backup in `db/backups/schema-1-to-2-<ts>.sqlite` before running additive `ALTER TABLE` / `CREATE TABLE IF NOT EXISTS` statements. |
| Legacy JSON files (`db.json`, `usage.json`, `disabledModels.json`, `request-details.json`) | **Auto-migrated once** | Imports all records atomically into SQLite, archives originals into `db/backups/migrate-from-json-<ts>/`, and writes `db/.migrated-from-json`. |
| `.env` (`./.env` and `DATA_DIR/.env`) | **Auto-loaded** | Precedence: `CLI flags > process env > DATA_DIR/.env > ./.env > defaults`. Never overwrites explicitly exported shell variables. |
| `jwt-secret` | **Byte-identical** | Existing browser dashboard login cookies stay valid across the switch. |
| `machine-id` & `auth/cli-secret` | **Byte-identical** | Existing `sk-{machineId16}-{keyId6}-{hmac8}` API keys and `x-9r-cli-token` CLI auth validate without regenerating keys. |
| Dashboard password (`settings.password` / `INITIAL_PASSWORD`) | **Byte-identical** | Standard `bcrypt` verification matches Node's `bcryptjs`. |

---

## 2. Step-by-Step Upgrade Procedure

### Step 1 — Stop the existing Node.js 9router process
Ensure only one process owns `DATA_DIR/db/data.sqlite` at a time (SQLite WAL files `.sqlite-wal` / `.sqlite-shm` flush cleanly on exit).

### Step 2 — Back up your existing `DATA_DIR` (recommended)
Even though `ninerouter` creates automatic pre-migration backups inside `DATA_DIR/db/backups/`, take a snapshot first:

```bash
# Linux / macOS
cp -a ~/.9router ~/.9router.backup-$(date +%Y%m%d)

# Windows PowerShell
Copy-Item -Recurse "$env:APPDATA\9router" "$env:APPDATA\9router-backup"
```

### Step 3 — Point `ninerouter` at your existing `DATA_DIR`

By default, `ninerouter` resolves the exact same default `DATA_DIR` as `decolua/9router`:
- **Linux / macOS:** `~/.9router`
- **Windows:** `%APPDATA%\9router` (Note: if a shared `.env` contains a Unix-style `/app/data` path on Windows where it does not exist, `ninerouter` automatically falls back to `%APPDATA%\9router`.)

Launch with your existing directory:

```bash
# Using default DATA_DIR
./ninerouter

# Or explicitly pointing to an existing directory
./ninerouter --data-dir /path/to/existing/9router-data --port 20128
```

### Step 4 — Verify Startup & Existing Data

```bash
# 1. Health check
curl -s http://127.0.0.1:20128/api/health
# => {"ok":true}

# 2. Verify existing API key still works (use one of your existing sk-... keys)
curl -s http://127.0.0.1:20128/v1/models \
  -H "Authorization: Bearer sk-YOUR-EXISTING-KEY"

# 3. Open the embedded SvelteKit dashboard
# http://127.0.0.1:20128/
```

---

## 3. OAuth Client Credentials (Security Improvement)

Unlike the Node.js repository, `ninerouter` **never embeds third-party OAuth client secrets** in source control or `assets/registry.json`.

- **Existing active OAuth access tokens** stored in your SQLite `providerConnections` table work immediately.
- **OAuth token refresh** (reactive 401/403 retry and proactive background refresh) for providers that require a client ID/secret (such as `gemini`, `gemini-cli`, `antigravity`, `iflow`, `kimi`, `claude`, `codex`) reads runtime environment variables:

```bash
# Pattern: NINEROUTER_OAUTH_<PROVIDER_UPPER_UNDERSCORE>_CLIENT_ID
#          NINEROUTER_OAUTH_<PROVIDER_UPPER_UNDERSCORE>_CLIENT_SECRET

export NINEROUTER_OAUTH_GEMINI_CLIENT_ID="your-client-id.apps.googleusercontent.com"
export NINEROUTER_OAUTH_GEMINI_CLIENT_SECRET="your-client-secret"

export NINEROUTER_OAUTH_ANTIGRAVITY_CLIENT_ID="..."
export NINEROUTER_OAUTH_ANTIGRAVITY_CLIENT_SECRET="..."
```

Place these in `DATA_DIR/.env` or your container/systemd environment.

---

## 4. Database Export & Import (JSON Backup / Cross-Machine Move)

You can migrate state between a Node.js `9router` instance and a Rust `ninerouter` instance over HTTP using the identical `/api/settings/database` contract:

```bash
# Export full database snapshot (requires your dashboard password)
curl -s http://127.0.0.1:20128/api/settings/database \
  -H "Cookie: auth_token=<JWT>" \
  -H "x-9r-password: YOUR_PASSWORD" \
  -o 9router-export.json

# Import snapshot into another ninerouter (or 9router) instance
jq --arg pw "YOUR_PASSWORD" '. + {password: $pw}' 9router-export.json \
  | curl -s -X POST http://127.0.0.1:20128/api/settings/database \
      -H "Cookie: auth_token=<JWT>" \
      -H "Content-Type: application/json" \
      -d @-
```

You can also perform Export / Import directly from the web dashboard at **Settings → Database Export / Import**.

---

## 5. Rollback to Node.js `decolua/9router`

Because `ninerouter` preserves the exact SQLite schema v2 tables, columns, JSON payloads, and `_meta` metadata:

1. Stop `ninerouter` cleanly (`Ctrl-C`, `SIGTERM`, or `POST /api/shutdown`).
2. Start `decolua/9router` pointing at the same `DATA_DIR`.
3. All connections, combos, API keys, usage logs, and settings created or updated by `ninerouter` remain 100% readable by the Node.js server.

---

## 6. Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `403 mustChangePassword` on remote login | `INITIAL_PASSWORD` is still default `123456` and request comes from a non-loopback IP | Log in from `127.0.0.1` and rotate password in **Settings**, or set `INITIAL_PASSWORD` env var to a strong password. |
| `401 API key required for remote API access` | Client connects from non-loopback IP without an API key | Pass `Authorization: Bearer sk-...` (or `x-api-key`) created in **API Keys**. |
| Reverse proxy clients appear as `127.0.0.1` (or fail `TRUST_PROXY`) | Reverse proxy headers ignored by default for security | Set `TRUST_PROXY=true` only when `ninerouter` binds loopback behind a trusted Nginx/Caddy/Traefik proxy. |
| `OAuth refresh failed` for Google/Gemini providers | Third-party client secrets stripped from embedded registry | Set `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_ID` and `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_SECRET` in `DATA_DIR/.env`. |
| AWS Bedrock returns `SignatureDoesNotMatch` | Clock skew or missing `sessionToken` for temporary STS keys | Sync host NTP clock and include `sessionToken` in `providerSpecificData` (or `AWS_SESSION_TOKEN` env var). |

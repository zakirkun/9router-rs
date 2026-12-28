# Production Deployment & Operations Guide

This guide covers cross-platform installation, CI/CD release builds, building from source, containerizing, reverse-proxying, securing, monitoring, and operating **`ninerouter`** in production environments.

---

## 0. Cross-Platform Installer Scripts & CI/CD Releases

### Prebuilt Binary Installers

All installers install the **`9router.rs`** entrypoint (`9router.rs.exe` on Windows; Docker `ENTRYPOINT ["/usr/local/bin/9router.rs"]`), verify `SHA256SUMS.txt` before extracting, and support `--dry-run` / `-DryRun` plus offline `--archive` / `-Archive` installation.

| Platform | Command |
|---|---|
| **Linux / macOS / Raspberry Pi / WSL** | `curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh \| sh` |
| **Linux / macOS + background service** | `curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh \| sh -s -- --service` |
| **Linux (force static musl)** | `curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh \| sh -s -- --libc musl` |
| **macOS Universal (`arm64` + `x86_64`)** | `curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.sh \| sh -s -- --universal` |
| **Windows (x64 & ARM64 PowerShell)** | `irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.ps1 \| iex` |
| **Windows + logon Scheduled Task** | `& ([scriptblock]::Create((irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/install.ps1))) -RegisterTask` |
| **Uninstall (Linux / macOS)** | `curl -fsSL https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/uninstall.sh \| sh` |
| **Uninstall (Windows)** | `irm https://raw.githubusercontent.com/zakirkun/9router-rs/main/scripts/uninstall.ps1 \| iex` |

### Automated GitHub Actions CI/CD

- **CI (`.github/workflows/ci.yml`)**: Runs on every PR and push to `main` — SvelteKit typecheck & build, `cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test --all-targets` across Linux + macOS + Windows, `shellcheck` + POSIX/PowerShell installer dry-runs, and Docker build verification.
- **Cross-Platform Release (`.github/workflows/release.yml`)**: Runs on `git tag vX.Y.Z && git push origin vX.Y.Z` (or manual `workflow_dispatch`):
  1. Builds the SvelteKit static UI once (`web/` → `ui/`).
  2. Compiles optimized release binaries across **11 targets** (`x86_64`/`aarch64`/`armv7` Linux glibc & static musl, Apple Silicon/Intel/Universal macOS, Windows x64 & ARM64).
  3. Generates `SHA256SUMS.txt`, SLSA build provenance attestations (`actions/attest-build-provenance`), and publishes a GitHub Release with attached installers.
  4. Builds and pushes a multi-arch (`linux/amd64`, `linux/arm64`) OCI image to `ghcr.io/zakirkun/9router-rs`.

---

## 1. Building an Optimized Release Binary

`Cargo.toml` configures an aggressively optimized `[profile.release]` (`opt-level = 3`, `lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`):

```bash
# 1. Build the embedded SvelteKit + Tailwind CSS dashboard into ui/
npm --prefix web ci
npm --prefix web run check
npm --prefix web run build

# 2. Compile the single static-asset-embedded Rust binary
cargo build --release

# Output: target/release/ninerouter (~11.5 MB, zero runtime Node/SQLite dependencies)
```

> **Windows MSVC:** Source `. .\scripts\msvc-env.ps1` once per PowerShell session before running `cargo`.

---

## 2. Docker & Docker Compose

### Single Container

```bash
docker build -t ninerouter:latest .

docker run -d \
  --name ninerouter \
  --restart unless-stopped \
  -p 127.0.0.1:20128:20128 \
  -v ninerouter-data:/app/data \
  -e INITIAL_PASSWORD="change-me-strong-password" \
  -e TRUST_PROXY=true \
  -e AUTH_COOKIE_SECURE=true \
  -e RUST_LOG=info \
  ninerouter:latest
```

### Production `docker-compose.yml`

```yaml
services:
  ninerouter:
    build: .
    image: ninerouter:latest
    container_name: ninerouter
    restart: unless-stopped
    ports:
      - "127.0.0.1:20128:20128"
    volumes:
      - ./data:/app/data
    environment:
      HOST: "0.0.0.0"
      PORT: "20128"
      DATA_DIR: "/app/data"
      INITIAL_PASSWORD: "${INITIAL_PASSWORD:?set INITIAL_PASSWORD}"
      TRUST_PROXY: "true"
      AUTH_COOKIE_SECURE: "true"
      RUST_LOG: "info"
      # Optional: OAuth client credentials for token refresh
      # NINEROUTER_OAUTH_GEMINI_CLIENT_ID: "..."
      # NINEROUTER_OAUTH_GEMINI_CLIENT_SECRET: "..."
    healthcheck:
      test: ["CMD", "curl", "-fsS", "http://127.0.0.1:20128/api/health"]
      interval: 30s
      timeout: 5s
      retries: 3
      start_period: 5s
    read_only: true
    tmpfs:
      - /tmp
    security_opt:
      - no-new-privileges:true
```

---

## 3. Reverse Proxy Templates (TLS + SSE Streaming)

When exposing `ninerouter` behind TLS, **always disable response buffering** so Server-Sent Events (SSE) stream token-by-token without stalling, and bind `ninerouter` to `127.0.0.1:20128` with `TRUST_PROXY=true` and `AUTH_COOKIE_SECURE=true`.

### Nginx

```nginx
server {
    listen 443 ssl http2;
    server_name router.example.com;

    ssl_certificate     /etc/letsencrypt/live/router.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/router.example.com/privkey.pem;

    client_max_body_size 128m;

    location / {
        proxy_pass http://127.0.0.1:20128;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Connection "";

        # Critical for SSE streaming
        proxy_buffering off;
        proxy_cache off;
        chunked_transfer_encoding on;
        proxy_read_timeout 600s;
        proxy_send_timeout 600s;
    }
}
```

### Caddy

```caddyfile
router.example.com {
    reverse_proxy 127.0.0.1:20128 {
        flush_interval -1
        transport http {
            read_timeout 600s
            write_timeout 600s
        }
    }
}
```

---

## 4. Systemd Service (Linux)

Create `/etc/systemd/system/ninerouter.service`:

```ini
[Unit]
Description=9Router AI Gateway (Rust)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=ninerouter
Group=ninerouter
WorkingDirectory=/var/lib/ninerouter
EnvironmentFile=-/etc/ninerouter/ninerouter.env
ExecStart=/usr/local/bin/ninerouter --host 127.0.0.1 --port 20128 --data-dir /var/lib/ninerouter --log-json
Restart=on-failure
RestartSec=3
TimeoutStopSec=30
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/ninerouter
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

Enable & start:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now ninerouter
sudo journalctl -u ninerouter -f
```

---

## 5. Complete Environment Variable Reference

| Variable | Default | Description |
|---|---|---|
| `HOST` | `0.0.0.0` | Listen address (`--host` overrides). `HOSTNAME` is deliberately not read — it is the OS-standard machine name. |
| `PORT` | `20128` | Listen TCP port (`--port` overrides). |
| `DATA_DIR` | `~/.9router` / `%APPDATA%\9router` | Persistent data directory containing `db/data.sqlite`, `jwt-secret`, `machine-id`, and optional `.env`. |
| `NINEROUTER_STATIC_DIR` | *(embedded)* | Optional filesystem directory overriding embedded `ui/` assets (`--static-dir`). |
| `INITIAL_PASSWORD` | `123456` | Initial dashboard password until rotated in SQLite. Remote login is blocked if still `123456`. |
| `JWT_SECRET` | `DATA_DIR/jwt-secret` | HS256 signing secret for dashboard session cookies. |
| `API_KEY_SECRET` | `endpoint-proxy-api-key-secret` | HMAC secret for signing/validating `sk-*` client API keys. |
| `MACHINE_ID_SALT` | `endpoint-proxy-salt` | Salt combined with `DATA_DIR/machine-id`. |
| `TRUST_PROXY` | `false` | Trust `X-Forwarded-For`/`X-Real-IP`/`X-Forwarded-Proto` when peer TCP socket is loopback. |
| `AUTH_COOKIE_SECURE` | `false` | Force `Secure` flag on `auth_token` cookies (also auto-enabled on `X-Forwarded-Proto: https`). |
| `RUST_LOG` / `LOG_LEVEL` | `info` | Structured `tracing` log level/filter (e.g. `info,ninerouter::routing=debug`). |
| `ENABLE_REQUEST_LOGS` | `false` | Persist sanitized metadata rows to SQLite `requestDetails` (also toggleable live via `settings.enableObservability`). |
| `NINEROUTER_PROXY_CLIENT_MAX_BODY_SIZE` | `128mb` | Max HTTP request payload size. |
| `NINEROUTER_DISABLE_UPDATE_CHECK` | `false` | Set to `1`/`true` to disable release checks for startup logs and `GET /api/version`. Explicit `update` still works. |
| `NINEROUTER_REPO` | `zakirkun/9router-rs` | GitHub `owner/repo` used by self-update checks and downloads. |
| `NINEROUTER_TARGET` | *(host triple)* | Override the release target triple (for example, for standalone Linux/macOS binaries). Linux builds detect glibc vs musl. |
| `FETCH_CONNECT_TIMEOUT_MS` | `60000` | Upstream TCP connect + response headers timeout. |
| `STREAM_STALL_TIMEOUT_MS` | `360000` | Max idle gap between upstream SSE chunks before emitting terminal error frame. |
| `FETCH_KEEPALIVE_TIMEOUT_MS` | `4000` | HTTP pool idle keep-alive timeout. |
| `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` | *(unset)* | Process-level outbound proxy fallback (overridden by connection proxy, proxy pool, or SQLite `settings.outboundProxy*`). |
| `BG_REFRESH_INTERVAL_MS` | `300000` | Background OAuth token refresh sweep interval (5 min). |
| `BG_REFRESH_DELAY_MS` | `1500` | Delay between sequential OAuth refreshes. |
| `BG_REFRESH_GOOGLE_DELAY_MS` | `12000` | Delay between sequential Google (`antigravity`/`gemini-cli`) OAuth refreshes. |
| `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_ID` | *(unset)* | Runtime OAuth client ID for providers stripped from source control. |
| `NINEROUTER_OAUTH_<PROVIDER>_CLIENT_SECRET` | *(unset)* | Runtime OAuth client secret for providers stripped from source control. |
| `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN` / `AWS_REGION` | `us-east-1` | Fallback credentials/region for Amazon Bedrock connections when not set per connection. |
| `AZURE_ENDPOINT` / `AZURE_API_VERSION` / `AZURE_DEPLOYMENT` | *(unset)* | Fallback defaults for Azure OpenAI connections. |
| `OLLAMA_HOST` | `http://localhost:11434` | Default endpoint for `ollama-local` provider. |

---

## 6. Security Hardening Checklist

1. **Rotate Default Password Immediately**: Set a strong `INITIAL_PASSWORD` before first boot or change it via **Settings → Password**. Never leave `123456` active.
2. **Require API Keys for Remote Traffic**: Keep `requireApiKey: true` and `requireLogin: true` in SQLite settings. Issue least-privilege API keys with `accessRestricted: true`, `accessAllow`, and `limitType` (`usd` or `tokens`) quotas.
3. **Bind Loopback Behind TLS**: Run `--host 127.0.0.1` behind Nginx/Caddy with HTTPS, `TRUST_PROXY=true`, and `AUTH_COOKIE_SECURE=true`.
4. **Lock Down `DATA_DIR` Permissions**: Ensure `DATA_DIR` (`db/data.sqlite`, `jwt-secret`, `auth/cli-secret`, `.env`) is `0700` / owned exclusively by the service user.
5. **Structured Logging**: Run with `--log-json` in production; all API keys, OAuth tokens, and `Authorization` headers are redacted via `Secret` and never logged.

---

## 7. Backups & Observability

- **Online SQLite Backups**: Because SQLite runs in WAL mode, either call `GET /api/settings/database` (logical JSON export) or run `sqlite3 /path/to/data.sqlite ".backup '/backups/data-$(date +%F).sqlite'"` safely without stopping the server.
- **Automatic Retention**: `requestDetails` is automatically capped at the most recent 500 records (each payload field truncated at 1 MB) and all sensitive headers (`authorization`, `x-api-key`, `cookie`, `token`) are stripped before write.
- **Metrics & Footprint (`x86_64` release build)**:
  - Binary size: **12.10 MB** (`12,684,800 bytes`, includes SQLite 3 + 151-provider registry + 143-model pricing table + embedded SvelteKit dashboard)
  - Cold start to `200 /api/health`: **~650 ms**
  - Idle private RSS: **~3–7 MB**

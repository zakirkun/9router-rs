//! Interactive terminal UI (reference: `cli/src/cli/terminalUI.js` + `cli/src/cli/menus/*`).
//!
//! The reference drives an arrow-key raw-mode menu through `utils/input.js#selectMenu`. This
//! port keeps the same sections, actions and API calls but renders numbered, line-based menus
//! instead: no TUI dependency, and it still works when stdin is a pipe.
//!
//! ponytail: no clipboard integration (`utils/clipboard.js` needs a platform helper); keys and
//! URLs are printed instead. Add `arboard` if copy-on-select is worth a dependency.
//! ponytail: Hermes "apply to all profiles" and the provider-node edit flow are not wired —
//! quick setup + reset per profile, and node add/delete, cover the reference's main paths.

use crate::auth::machine_id::{MachineIdentity, CLI_TOKEN_HEADER};
use crate::config::{resolve_data_dir, DEFAULT_MACHINE_ID_SALT};
use crate::secret::Secret;
use serde_json::{json, Map, Value};
use std::io::{self, Write};
use std::path::PathBuf;

/// Providers whose OAuth login is RFC 8628 device-code (reference: `DEVICE_CODE_PROVIDERS`).
const DEVICE_CODE_PROVIDERS: &[&str] = &["github", "qwen", "kiro", "glm"];

/// Claude Code tier models set by Quick Setup (reference: `CLAUDE_MODEL_TYPES`).
const CLAUDE_MODEL_TYPES: &[(&str, &str, &str)] = &[
    (
        "sonnet",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "cc/claude-sonnet-5-5",
    ),
    (
        "opus",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "cc/claude-opus-4-5-20251101",
    ),
    (
        "haiku",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "cc/claude-haiku-4-5-20251001",
    ),
];

pub struct TuiArgs {
    pub url: Option<String>,
    pub host: String,
    pub port: u16,
    pub data_dir: Option<PathBuf>,
}

struct Reply {
    status: u16,
    body: Value,
}

impl Reply {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status) && self.body.get("error").is_none()
    }

    fn error(&self) -> String {
        if let Some(s) = self.body.get("error").and_then(Value::as_str) {
            return s.to_string();
        }
        if let Some(s) = self
            .body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            return s.to_string();
        }
        format!("HTTP {}", self.status)
    }
}

struct Tui {
    http: reqwest::Client,
    base: String,
    token: Secret,
}

fn local_origin(base: &str) -> anyhow::Result<String> {
    let url = url::Url::parse(base)?;
    let local = match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    anyhow::ensure!(
        local && matches!(url.scheme(), "http" | "https"),
        "TUI requires a loopback server URL"
    );
    Ok(url.origin().ascii_serialization())
}

/// Start the terminal UI against a running server.
pub async fn run_tui(args: TuiArgs) -> anyhow::Result<()> {
    let host = match args.host.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" | "[::]" | "::1" => "[::1]",
        other => other,
    };
    let base = local_origin(&crate::cli::resolve_video_base_url(
        args.url.as_deref(),
        host,
        args.port,
    ))?;
    let dir = resolve_data_dir(args.data_dir.as_deref());
    let machine = MachineIdentity::load_or_create(&dir, DEFAULT_MACHINE_ID_SALT)
        .map_err(|e| anyhow::anyhow!("failed to load machine identity: {e}"))?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build HTTP client: {e}"))?;
    let tui = Tui {
        http,
        base,
        token: machine.cli_token().into(),
    };

    match tui.get("/api/settings").await {
        Ok(r) if r.status == 401 || r.status == 403 => {
            anyhow::bail!(
                "{} rejected the local CLI token; this UI only manages a server running on this machine",
                tui.base
            )
        }
        Ok(r) if r.ok() => {}
        Ok(r) => anyhow::bail!("{}: {}", tui.base, r.error()),
        Err(e) => anyhow::bail!("{e}"),
    }

    tui.main_menu().await;
    println!("\nBye.");
    Ok(())
}

// ── terminal helpers ─────────────────────────────────────────────────────────

fn clear() {
    print!("\u{1b}[2J\u{1b}[H");
    let _ = io::stdout().flush();
}

fn prompt(label: &str) -> String {
    print!("{label}");
    let _ = io::stdout().flush();
    let mut buf = String::new();
    match io::stdin().read_line(&mut buf) {
        Ok(_) => buf.trim().to_string(),
        Err(_) => String::new(),
    }
}

fn confirm(question: &str) -> bool {
    loop {
        let answer = prompt(&format!("{question} (y/n): ")).to_lowercase();
        match answer.as_str() {
            "y" | "yes" => return true,
            "n" | "no" => return false,
            "" => return false,
            _ => println!("Please answer 'y' or 'n'"),
        }
    }
}

fn pause() {
    let _ = prompt("Press Enter to continue...");
}

/// Numbered selection: `None` means back (0, blank or EOF).
fn choose(count: usize) -> Option<usize> {
    let answer = prompt("\nSelect option (number): ");
    if answer.is_empty() || answer == "0" {
        return None;
    }
    match answer.parse::<usize>() {
        Ok(n) if n >= 1 && n <= count => Some(n - 1),
        _ => {
            println!("Invalid selection. Please enter a number between 1 and {count}");
            None
        }
    }
}

fn render(title: &str, breadcrumb: &[&str], header: &[String], items: &[String]) {
    clear();
    println!("\n=== {title} ===");
    if !breadcrumb.is_empty() {
        println!("{}", breadcrumb.join(" > "));
    }
    for line in header {
        println!("{line}");
    }
    println!();
    for (index, item) in items.iter().enumerate() {
        println!("  {}. {item}", index + 1);
    }
    println!("  0. Back");
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn display_name(provider_id: &str) -> String {
    crate::registry::entry(provider_id)
        .and_then(|e| e.display.as_ref())
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| provider_id.to_string())
}

fn mask_key(key: &str) -> String {
    crate::server::api::cli_tools::mask_cli_api_key(key)
}

fn array_of(body: &Value, key: &str) -> Vec<Value> {
    body.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

/// `"1,3 5"` → indexes (0-based). Invalid entries are ignored.
fn parse_indexes(raw: &str, count: usize) -> Vec<usize> {
    let mut out: Vec<usize> = Vec::new();
    for part in raw.split([' ', ',', '\t']).filter(|s| !s.is_empty()) {
        if let Ok(n) = part.parse::<usize>() {
            if n >= 1 && n <= count && !out.contains(&(n - 1)) {
                out.push(n - 1);
            }
        }
    }
    out
}

// ── HTTP ─────────────────────────────────────────────────────────────────────

impl Tui {
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Reply, String> {
        let url = format!("{}{path}", self.base);
        let mut req = self
            .http
            .request(method, &url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(CLI_TOKEN_HEADER, self.token.expose());
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("cannot reach {url}: {e}"))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("{url}: failed to read response: {e}"))?;
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok(Reply { status, body })
    }

    async fn get(&self, path: &str) -> Result<Reply, String> {
        self.send(reqwest::Method::GET, path, None).await
    }

    async fn endpoint(&self) -> String {
        if let Ok(reply) = self.get("/api/tunnel/status").await {
            let tunnel = &reply.body["tunnel"];
            if tunnel.get("enabled") == Some(&Value::Bool(true)) {
                if let Some(url) = tunnel
                    .get("publicUrl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return format!("{}/v1", url.trim_end_matches('/'));
                }
            }
        }
        format!("{}/v1", self.base)
    }

    async fn keys(&self) -> Vec<Value> {
        self.get("/api/keys")
            .await
            .map(|r| array_of(&r.body, "keys"))
            .unwrap_or_default()
    }

    async fn first_key(&self) -> Option<String> {
        self.keys()
            .await
            .first()
            .map(|k| text(k, "key"))
            .filter(|k| !k.is_empty())
    }

    async fn report(&self, reply: Result<Reply, String>, success: &str) {
        match reply {
            Ok(r) if r.ok() => println!("\nOK {success}"),
            Ok(r) => println!("\nERR {}", r.error()),
            Err(e) => println!("\nERR {e}"),
        }
        pause();
    }

    // ── main menu ────────────────────────────────────────────────────────────

    async fn main_menu(&self) {
        loop {
            let endpoint = self.endpoint().await;
            let keys = self.keys().await;
            let mut header = vec![format!("Endpoint: {endpoint}")];
            match keys.first() {
                Some(k) => header.push(format!("Key: {}", text(k, "key"))),
                None => header.push("Key: no API keys yet".to_string()),
            }
            let items = vec![
                "Providers".to_string(),
                "API Keys".to_string(),
                "Combos".to_string(),
                "CLI Tools".to_string(),
                "Settings".to_string(),
            ];
            render("9Router Terminal UI", &["9Router"], &header, &items);
            match choose(items.len()) {
                None => return,
                Some(0) => self.providers_menu().await,
                Some(1) => self.api_keys_menu().await,
                Some(2) => self.combos_menu().await,
                Some(3) => self.cli_tools_menu().await,
                Some(4) => self.settings_menu().await,
                Some(_) => {}
            }
        }
    }

    // ── providers ────────────────────────────────────────────────────────────

    async fn providers_menu(&self) {
        loop {
            let reply = match self.get("/api/providers").await {
                Ok(r) if r.ok() => r,
                Ok(r) => {
                    println!("\nERR {}", r.error());
                    pause();
                    return;
                }
                Err(e) => {
                    println!("\nERR {e}");
                    pause();
                    return;
                }
            };
            let connections = array_of(&reply.body, "connections");
            let nodes = self
                .get("/api/provider-nodes")
                .await
                .map(|r| array_of(&r.body, "nodes"))
                .unwrap_or_default();

            // One menu row per provider that actually has connections, in first-seen order.
            let mut providers: Vec<String> = Vec::new();
            for conn in &connections {
                let id = text(conn, "provider");
                if !id.is_empty() && !providers.contains(&id) {
                    providers.push(id);
                }
            }

            let mut items: Vec<String> = providers
                .iter()
                .map(|id| {
                    let count = connections
                        .iter()
                        .filter(|c| text(c, "provider") == *id)
                        .count();
                    format!("{} - {count} connected", display_name(id))
                })
                .collect();
            items.push("Add Provider Connection".to_string());
            items.push(format!("Custom Providers - {} configured", nodes.len()));

            let header = vec![format!(
                "{} connection(s) across {} provider(s)",
                connections.len(),
                providers.len()
            )];
            render(
                "Providers Management",
                &["9Router", "Providers"],
                &header,
                &items,
            );

            match choose(items.len()) {
                None => return,
                Some(i) if i < providers.len() => {
                    self.provider_detail(&providers[i], &connections).await;
                }
                Some(i) if i == providers.len() => self.add_connection().await,
                Some(_) => self.custom_providers_menu().await,
            }
        }
    }

    async fn provider_detail(&self, provider_id: &str, all: &[Value]) {
        let remote = all
            .iter()
            .filter(|c| text(c, "provider") == provider_id)
            .cloned()
            .collect::<Vec<_>>();
        let mut labels: Vec<String> = remote
            .iter()
            .map(|c| {
                let name = {
                    let n = text(c, "name");
                    if n.is_empty() {
                        text(c, "email")
                    } else {
                        n
                    }
                };
                let status = match text(c, "testStatus").as_str() {
                    "active" => "active",
                    "error" => "error",
                    _ => "unknown",
                };
                format!("{name} ({status})")
            })
            .collect();
        labels.push("Add New Connection".to_string());

        loop {
            let header = vec![
                format!("Provider: {} ({provider_id})", display_name(provider_id)),
                format!("Alias: {}", crate::registry::provider_alias(provider_id)),
            ];
            render(
                "Provider Connections",
                &["9Router", "Providers", &display_name(provider_id)],
                &header,
                &labels,
            );
            match choose(labels.len()) {
                None => return,
                Some(i) if i < remote.len() => {
                    if !self.connection_actions(&remote[i]).await {
                        return;
                    }
                }
                Some(_) => {
                    self.add_connection_for(provider_id).await;
                    return;
                }
            }
        }
    }

    /// Returns `false` when the connection was deleted (caller re-renders the list).
    async fn connection_actions(&self, conn: &Value) -> bool {
        let id = text(conn, "id");
        let name = {
            let n = text(conn, "name");
            if n.is_empty() {
                text(conn, "email")
            } else {
                n
            }
        };
        let items = vec![
            "Rename Connection".to_string(),
            "Test Connection".to_string(),
            "Delete Connection".to_string(),
        ];
        let header = vec![
            format!("Connection: {name}"),
            format!("Provider: {}", text(conn, "provider")),
            format!("Auth: {}", text(conn, "authType")),
        ];
        render(
            "Connection",
            &["9Router", "Providers", &name],
            &header,
            &items,
        );
        match choose(items.len()) {
            None => true,
            Some(0) => {
                let new_name = prompt(&format!("New name (current: {name}): "));
                if new_name.is_empty() {
                    return true;
                }
                let body = json!({ "name": new_name });
                self.report(
                    self.send(
                        reqwest::Method::PUT,
                        &format!("/api/providers/{id}"),
                        Some(&body),
                    )
                    .await,
                    "Connection renamed",
                )
                .await;
                true
            }
            Some(1) => {
                let reply = self
                    .send(
                        reqwest::Method::POST,
                        &format!("/api/providers/{id}/test"),
                        Some(&json!({})),
                    )
                    .await;
                match reply {
                    Ok(r) if r.ok() => {
                        let valid = r
                            .body
                            .get("valid")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let detail = text(&r.body, "error");
                        if valid {
                            println!("\nOK connection is working");
                        } else {
                            println!("\nERR connection failed: {detail}");
                        }
                    }
                    Ok(r) => println!("\nERR {}", r.error()),
                    Err(e) => println!("\nERR {e}"),
                }
                pause();
                true
            }
            Some(_) => {
                if !confirm(&format!("Delete connection \"{name}\"?")) {
                    return true;
                }
                self.report(
                    self.send(
                        reqwest::Method::DELETE,
                        &format!("/api/providers/{id}"),
                        None,
                    )
                    .await,
                    "Connection deleted",
                )
                .await;
                false
            }
        }
    }

    async fn add_connection(&self) {
        let mut ids: Vec<&str> = crate::registry::provider_ids();
        ids.sort_unstable();
        let items: Vec<String> = ids
            .iter()
            .map(|id| format!("{} ({id})", display_name(id)))
            .collect();
        render(
            "Add Provider Connection",
            &["9Router", "Providers"],
            &["Select the provider to connect".to_string()],
            &items,
        );
        let Some(index) = choose(items.len()) else {
            return;
        };
        let provider = ids[index];
        self.add_connection_for(provider).await;
    }

    async fn add_connection_for(&self, provider_id: &str) {
        let supports_oauth = crate::registry::oauth_config(provider_id).is_some();
        if supports_oauth {
            let items = vec!["OAuth login".to_string(), "API key".to_string()];
            render(
                &format!("Add {} connection", display_name(provider_id)),
                &["9Router", "Providers", provider_id],
                &[],
                &items,
            );
            match choose(items.len()) {
                Some(0) => self.add_oauth_connection(provider_id).await,
                Some(_) => self.add_api_key_connection(provider_id).await,
                None => {}
            }
        } else {
            self.add_api_key_connection(provider_id).await;
        }
    }

    async fn add_api_key_connection(&self, provider_id: &str) {
        let name = prompt("Connection Name: ");
        if name.is_empty() {
            println!("Cancelled");
            pause();
            return;
        }
        let key = prompt("API Key: ");
        if key.is_empty() {
            println!("Cancelled");
            pause();
            return;
        }
        let body = json!({ "provider": provider_id, "name": name, "apiKey": key });
        self.report(
            self.send(reqwest::Method::POST, "/api/providers", Some(&body))
                .await,
            "Connection created",
        )
        .await;
    }

    async fn add_oauth_connection(&self, provider_id: &str) {
        if DEVICE_CODE_PROVIDERS.contains(&provider_id) {
            self.add_device_code_connection(provider_id).await;
        } else {
            self.add_authorization_code_connection(provider_id).await;
        }
    }

    async fn add_authorization_code_connection(&self, provider_id: &str) {
        // Codex (and xAI) require the callback on a fixed local port.
        let redirect_uri = if provider_id == "codex" {
            "http://localhost:1455/auth/callback".to_string()
        } else {
            format!("{}/callback", self.base)
        };
        let path = format!(
            "/api/oauth/{provider_id}/authorize?redirect_uri={}",
            urlencode(&redirect_uri)
        );
        let reply = match self.get(&path).await {
            Ok(r) if r.ok() => r,
            Ok(r) => {
                println!("\nERR {}", r.error());
                pause();
                return;
            }
            Err(e) => {
                println!("\nERR {e}");
                pause();
                return;
            }
        };
        let auth_url = text(&reply.body, "authUrl");
        let code_verifier = text(&reply.body, "codeVerifier");
        let state = text(&reply.body, "state");
        let redirect_uri = {
            let from_server = text(&reply.body, "redirectUri");
            if from_server.is_empty() {
                redirect_uri
            } else {
                from_server
            }
        };
        if auth_url.is_empty() {
            println!("\nERR no authorization URL returned");
            pause();
            return;
        }

        clear();
        println!("\nOpen this URL in a browser:\n  {auth_url}\n");
        println!("Then copy the callback URL from the address bar (http://.../callback?code=...).");
        let callback = prompt("\nPaste callback URL: ");
        if callback.is_empty() {
            println!("Cancelled");
            pause();
            return;
        }
        let Ok(parsed) = url::Url::parse(callback.trim()) else {
            println!("\nERR invalid URL");
            pause();
            return;
        };
        let mut code = String::new();
        let mut url_state = String::new();
        let mut error = String::new();
        let mut error_description = String::new();
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "code" => code = v.to_string(),
                "state" => url_state = v.to_string(),
                "error" => error = v.to_string(),
                "error_description" => error_description = v.to_string(),
                _ => {}
            }
        }
        if !error.is_empty() {
            let detail = if error_description.is_empty() {
                error
            } else {
                error_description
            };
            println!("\nERR authorization failed: {detail}");
            pause();
            return;
        }
        if code.is_empty() {
            println!("\nERR no authorization code found in URL");
            pause();
            return;
        }
        let state = if url_state.is_empty() {
            state
        } else {
            url_state
        };
        let body = json!({
            "code": code,
            "redirectUri": redirect_uri,
            "codeVerifier": code_verifier,
            "state": state,
        });
        self.report(
            self.send(
                reqwest::Method::POST,
                &format!("/api/oauth/{provider_id}/exchange"),
                Some(&body),
            )
            .await,
            "Connection created",
        )
        .await;
    }

    async fn add_device_code_connection(&self, provider_id: &str) {
        let reply = match self
            .get(&format!("/api/oauth/{provider_id}/device-code"))
            .await
        {
            Ok(r) if r.ok() => r,
            Ok(r) => {
                println!("\nERR {}", r.error());
                pause();
                return;
            }
            Err(e) => {
                println!("\nERR {e}");
                pause();
                return;
            }
        };
        let device_code = text(&reply.body, "device_code");
        let user_code = text(&reply.body, "user_code");
        let verification_uri = text(&reply.body, "verification_uri");
        let verification_complete = text(&reply.body, "verification_uri_complete");
        let code_verifier = text(&reply.body, "codeVerifier");
        let extra = reply
            .body
            .get("extraData")
            .cloned()
            .unwrap_or_else(|| reply.body.clone());
        if device_code.is_empty() {
            println!("\nERR no device code returned");
            pause();
            return;
        }

        let mut url_shown = 0;
        if !verification_complete.is_empty() {
            url_shown += 1;
            println!("\n{url_shown}. Open: {verification_complete}");
        } else {
            url_shown += 1;
            println!("\n{url_shown}. Open: {verification_uri}");
            if !user_code.is_empty() {
                url_shown += 1;
                println!("{url_shown}. Enter code: {user_code}");
            }
        }
        println!("\nWaiting for authorization...");

        for _ in 0..60 {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let body = json!({
                "deviceCode": device_code,
                "codeVerifier": code_verifier,
                "extraData": extra,
            });
            let poll = self
                .send(
                    reqwest::Method::POST,
                    &format!("/api/oauth/{provider_id}/poll"),
                    Some(&body),
                )
                .await;
            match poll {
                Ok(r) if r.ok() => {
                    println!("\nOK connection created");
                    pause();
                    return;
                }
                Ok(r) => {
                    let pending = r
                        .body
                        .get("pending")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if pending {
                        print!(".");
                        let _ = io::stdout().flush();
                        continue;
                    }
                    println!("\nERR {}", r.error());
                    pause();
                    return;
                }
                Err(e) => {
                    println!("\nERR {e}");
                    pause();
                    return;
                }
            }
        }
        println!("\nERR timed out waiting for authorization");
        pause();
    }

    async fn custom_providers_menu(&self) {
        loop {
            let nodes = self
                .get("/api/provider-nodes")
                .await
                .map(|r| array_of(&r.body, "nodes"))
                .unwrap_or_default();
            let mut items: Vec<String> = nodes
                .iter()
                .map(|n| {
                    format!(
                        "[{}] {} ({})",
                        text(n, "prefix"),
                        text(n, "name"),
                        text(n, "type")
                    )
                })
                .collect();
            items.push("Add Custom Provider".to_string());
            render(
                "Custom Providers",
                &["9Router", "Providers", "Custom"],
                &[],
                &items,
            );
            match choose(items.len()) {
                None => return,
                Some(i) if i < nodes.len() => {
                    let node = &nodes[i];
                    let id = text(node, "id");
                    if confirm(&format!(
                        "Delete custom provider \"{}\"?",
                        text(node, "name")
                    )) {
                        self.report(
                            self.send(
                                reqwest::Method::DELETE,
                                &format!("/api/provider-nodes/{id}"),
                                None,
                            )
                            .await,
                            "Custom provider deleted",
                        )
                        .await;
                    }
                }
                Some(_) => self.add_custom_provider().await,
            }
        }
    }

    async fn add_custom_provider(&self) {
        let types = [
            "openai-compatible (chat)",
            "openai-compatible (responses)",
            "anthropic-compatible",
        ];
        render(
            "Add Custom Provider",
            &["9Router", "Providers", "Custom"],
            &[],
            &types.map(str::to_string),
        );
        let Some(kind) = choose(types.len()) else {
            return;
        };
        let name = prompt("Name: ");
        let prefix = prompt("Prefix (e.g. myprov): ");
        let base_url = prompt("Base URL (blank = default): ");
        if name.is_empty() || prefix.is_empty() {
            println!("Name and prefix are required");
            pause();
            return;
        }
        let mut body = Map::new();
        body.insert("name".into(), json!(name));
        body.insert("prefix".into(), json!(prefix.trim_end_matches('/')));
        if !base_url.is_empty() {
            body.insert("baseUrl".into(), json!(base_url));
        }
        match kind {
            0 => {
                body.insert("type".into(), json!("openai-compatible"));
                body.insert("apiType".into(), json!("chat"));
            }
            1 => {
                body.insert("type".into(), json!("openai-compatible"));
                body.insert("apiType".into(), json!("responses"));
            }
            _ => {
                body.insert("type".into(), json!("anthropic-compatible"));
            }
        }
        self.report(
            self.send(
                reqwest::Method::POST,
                "/api/provider-nodes",
                Some(&Value::Object(body)),
            )
            .await,
            "Custom provider created",
        )
        .await;
    }

    // ── api keys ─────────────────────────────────────────────────────────────

    async fn api_keys_menu(&self) {
        loop {
            let keys = self.keys().await;
            let mut items: Vec<String> = keys
                .iter()
                .map(|k| format!("{} ({})", text(k, "name"), mask_key(&text(k, "key"))))
                .collect();
            items.push("Create New API Key".to_string());
            let endpoint = self.endpoint().await;
            render(
                "API Keys Management",
                &["9Router", "API Keys"],
                &[format!("Endpoint: {endpoint}")],
                &items,
            );
            match choose(items.len()) {
                None => return,
                Some(i) if i < keys.len() => self.api_key_actions(&keys[i]).await,
                Some(_) => {
                    let name = prompt("Enter key name: ");
                    if name.is_empty() {
                        println!("Key name cannot be empty");
                        pause();
                        continue;
                    }
                    let body = json!({ "name": name });
                    match self
                        .send(reqwest::Method::POST, "/api/keys", Some(&body))
                        .await
                    {
                        Ok(r) if r.ok() => {
                            println!("\nOK API key created");
                            println!("Save it now, it is not shown in full again:");
                            println!("Key: {}", text(&r.body, "key"));
                            println!("Name: {}", text(&r.body, "name"));
                            println!("ID: {}", text(&r.body, "id"));
                        }
                        Ok(r) => println!("\nERR {}", r.error()),
                        Err(e) => println!("\nERR {e}"),
                    }
                    pause();
                }
            }
        }
    }

    async fn api_key_actions(&self, key: &Value) {
        let name = text(key, "name");
        let items = vec!["View Full Key".to_string(), "Delete Key".to_string()];
        render(
            "API Key",
            &["9Router", "API Keys", &name],
            &[
                format!("Name: {name}"),
                format!("Created: {}", text(key, "createdAt")),
            ],
            &items,
        );
        match choose(items.len()) {
            Some(0) => {
                println!("\nKey: {}", text(key, "key"));
                println!("ID: {}", text(key, "id"));
                pause();
            }
            Some(_) => {
                if !confirm(&format!("Delete API key \"{name}\"?")) {
                    return;
                }
                let id = text(key, "id");
                self.report(
                    self.send(reqwest::Method::DELETE, &format!("/api/keys/{id}"), None)
                        .await,
                    "API key deleted",
                )
                .await;
            }
            None => {}
        }
    }

    // ── combos ───────────────────────────────────────────────────────────────

    async fn combos_menu(&self) {
        loop {
            let combos = self
                .get("/api/combos")
                .await
                .map(|r| array_of(&r.body, "combos"))
                .unwrap_or_default();
            let mut items: Vec<String> = combos
                .iter()
                .map(|c| {
                    let models = array_of(c, "models")
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    format!("{}: {}", text(c, "name"), truncate(&models, 70))
                })
                .collect();
            items.push("Create New Combo".to_string());
            render("Combos Management", &["9Router", "Combos"], &[], &items);
            match choose(items.len()) {
                None => return,
                Some(i) if i < combos.len() => self.combo_actions(&combos[i]).await,
                Some(_) => self.create_combo().await,
            }
        }
    }

    async fn combo_actions(&self, combo: &Value) {
        let name = text(combo, "name");
        let models = array_of(combo, "models");
        let items = vec!["Edit Combo".to_string(), "Delete Combo".to_string()];
        render(
            "Combo",
            &["9Router", "Combos", &name],
            &[format!(
                "Models: {}",
                models
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" -> ")
            )],
            &items,
        );
        let id = text(combo, "id");
        match choose(items.len()) {
            Some(0) => {
                let new_name = prompt(&format!("New name (Enter to keep \"{name}\"): "));
                let new_models = if confirm("Replace the model chain?") {
                    match self.pick_models(2).await {
                        Some(m) => m,
                        None => return,
                    }
                } else {
                    models
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                };
                let mut body = Map::new();
                body.insert(
                    "name".into(),
                    json!(if new_name.is_empty() { name } else { new_name }),
                );
                body.insert("models".into(), json!(new_models));
                self.report(
                    self.send(
                        reqwest::Method::PUT,
                        &format!("/api/combos/{id}"),
                        Some(&Value::Object(body)),
                    )
                    .await,
                    "Combo saved",
                )
                .await;
            }
            Some(_) => {
                if !confirm(&format!("Delete combo \"{name}\"?")) {
                    return;
                }
                self.report(
                    self.send(reqwest::Method::DELETE, &format!("/api/combos/{id}"), None)
                        .await,
                    "Combo deleted",
                )
                .await;
            }
            None => {}
        }
    }

    async fn create_combo(&self) {
        let name = prompt("Combo name: ");
        if name.is_empty() {
            println!("Combo name is required");
            pause();
            return;
        }
        let Some(models) = self.pick_models(2).await else {
            return;
        };
        let body = json!({ "name": name, "models": models });
        self.report(
            self.send(reqwest::Method::POST, "/api/combos", Some(&body))
                .await,
            "Combo created",
        )
        .await;
    }

    /// Numbered model picker over `GET /api/models` (reference: `utils/modelSelector.js`).
    async fn pick_models(&self, min: usize) -> Option<Vec<String>> {
        let reply = self.get("/api/models").await.ok()?;
        let mut available: Vec<String> = array_of(&reply.body, "models")
            .iter()
            .filter(|m| text(m, "provider") != "combo")
            .map(|m| text(m, "fullModel"))
            .filter(|m| !m.is_empty())
            .collect();
        if available.is_empty() {
            println!("\nNo models available. Add providers first.");
            pause();
            return None;
        }
        println!("\n{} models available", available.len());
        let filter = prompt("Filter (Enter for all): ").to_lowercase();
        if !filter.is_empty() {
            available.retain(|m| m.to_lowercase().contains(&filter));
            if available.is_empty() {
                println!("No models match the filter");
                pause();
                return None;
            }
        }
        for (index, model) in available.iter().enumerate() {
            println!("  {}. {model}", index + 1);
        }
        println!("\nEnter {min}+ numbers separated by commas (or 'cancel'):");
        loop {
            let raw = prompt("> ");
            if raw.is_empty() || raw.eq_ignore_ascii_case("cancel") {
                return None;
            }
            let picked = parse_indexes(&raw, available.len());
            if picked.len() < min {
                println!("Select at least {min} models");
                continue;
            }
            return Some(picked.into_iter().map(|i| available[i].clone()).collect());
        }
    }

    // ── CLI tools ────────────────────────────────────────────────────────────

    async fn cli_tools_menu(&self) {
        let tools = [
            "Claude Code",
            "Codex CLI",
            "Factory Droid",
            "Open Claw",
            "OpenCode",
            "Hermes",
        ];
        loop {
            let endpoint = self.endpoint().await;
            let items: Vec<String> = tools.iter().map(|t| (*t).to_string()).collect();
            render(
                "CLI Tools",
                &["9Router", "CLI Tools"],
                &[
                    "Configure CLI tools to use 9Router".to_string(),
                    format!("Endpoint: {endpoint}"),
                ],
                &items,
            );
            match choose(items.len()) {
                None => return,
                Some(0) => self.claude_menu().await,
                Some(1) => self.simple_tool_menu("codex", "Codex CLI").await,
                Some(2) => self.simple_tool_menu("droid", "Factory Droid").await,
                Some(3) => self.simple_tool_menu("openclaw", "Open Claw").await,
                Some(4) => self.opencode_menu().await,
                Some(5) => self.hermes_menu().await,
                Some(_) => {}
            }
        }
    }

    async fn tool_settings(&self, tool: &str, profile: Option<&str>) -> Value {
        let path = match profile {
            Some(p) => format!("/api/cli-tools/{tool}-settings?profile={}", urlencode(p)),
            None => format!("/api/cli-tools/{tool}-settings"),
        };
        self.get(&path).await.map(|r| r.body).unwrap_or(Value::Null)
    }

    async fn claude_menu(&self) {
        loop {
            let settings = self.tool_settings("claude", None).await;
            let env = &settings["settings"]["env"];
            let mut header = Vec::new();
            let base = text(env, "ANTHROPIC_BASE_URL");
            if base.is_empty() {
                header.push("Status: not configured".to_string());
            } else {
                header.push("Status: configured".to_string());
                header.push(format!("Endpoint: {base}"));
                let token = text(env, "ANTHROPIC_AUTH_TOKEN");
                if !token.is_empty() {
                    header.push(format!("API Key: {}...", truncate(&token, 10)));
                }
            }
            let mut items = vec!["Quick Setup (recommended)".to_string()];
            for (flag, env_key, _) in CLAUDE_MODEL_TYPES {
                let current = {
                    let v = text(env, env_key);
                    if v.is_empty() {
                        "Not set".to_string()
                    } else {
                        v
                    }
                };
                items.push(format!("{flag} -> {current}"));
            }
            items.push("Reset to Default".to_string());
            render(
                "Claude Code Settings",
                &["9Router", "CLI Tools", "Claude Code"],
                &header,
                &items,
            );

            match choose(items.len()) {
                None => return,
                Some(0) => {
                    let Some(key) = self.first_key().await else {
                        println!("\nNo API keys found. Create one in API Keys menu first.");
                        pause();
                        continue;
                    };
                    let endpoint = self.endpoint().await;
                    let mut env = Map::new();
                    env.insert("ANTHROPIC_BASE_URL".into(), json!(endpoint));
                    env.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(key));
                    env.insert("API_TIMEOUT_MS".into(), json!("600000"));
                    for (_, env_key, default) in CLAUDE_MODEL_TYPES {
                        env.insert((*env_key).into(), json!(default));
                    }
                    let body = json!({ "env": Value::Object(env) });
                    self.report(
                        self.send(
                            reqwest::Method::POST,
                            "/api/cli-tools/claude-settings",
                            Some(&body),
                        )
                        .await,
                        "Quick Setup completed",
                    )
                    .await;
                }
                Some(i) if i <= CLAUDE_MODEL_TYPES.len() => {
                    let (flag, env_key, _) = CLAUDE_MODEL_TYPES[i - 1];
                    let Some(picked) = self.pick_one_model(&format!("Select {flag} model")).await
                    else {
                        continue;
                    };
                    let mut env = Map::new();
                    env.insert((*env_key).into(), json!(picked));
                    if base.is_empty() {
                        env.insert("ANTHROPIC_BASE_URL".into(), json!(self.endpoint().await));
                        env.insert("API_TIMEOUT_MS".into(), json!("600000"));
                        if let Some(key) = self.first_key().await {
                            env.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(key));
                        }
                    }
                    let body = json!({ "env": Value::Object(env) });
                    self.report(
                        self.send(
                            reqwest::Method::POST,
                            "/api/cli-tools/claude-settings",
                            Some(&body),
                        )
                        .await,
                        &format!("{flag} -> {picked} saved"),
                    )
                    .await;
                }
                Some(_) => {
                    self.report(
                        self.send(
                            reqwest::Method::DELETE,
                            "/api/cli-tools/claude-settings",
                            None,
                        )
                        .await,
                        "Settings reset",
                    )
                    .await;
                }
            }
        }
    }

    /// Header + Quick Setup / Reset menu shared by codex, droid and openclaw.
    async fn simple_tool_menu(&self, tool: &str, label: &str) {
        loop {
            let settings = self.tool_settings(tool, None).await;
            let installed = settings
                .get("installed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let configured = settings
                .get("has9Router")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut header = vec![if installed {
                format!("Status: {} install detected", label)
            } else {
                format!("Status: {label} not installed")
            }];
            if configured {
                header.push("9Router: configured".to_string());
            } else {
                header.push("9Router: not configured".to_string());
            }
            let endpoint = match tool {
                "codex" => find_toml_value(&settings, "base_url"),
                "droid" => text(&settings["settings"]["customModels"][0], "baseUrl"),
                _ => text(
                    &settings["settings"]["models"]["providers"]["9router"],
                    "baseUrl",
                ),
            };
            if !endpoint.is_empty() {
                header.push(format!("Endpoint: {endpoint}"));
            }
            let items = vec!["Quick Setup".to_string(), "Reset to Default".to_string()];
            render(
                &format!("{label} Settings"),
                &["9Router", "CLI Tools", label],
                &header,
                &items,
            );
            match choose(items.len()) {
                None => return,
                Some(0) => {
                    let Some(key) = self.first_key().await else {
                        println!("\nNo API keys found. Create one in API Keys menu first.");
                        pause();
                        continue;
                    };
                    let Some(model) = self.pick_one_model(&format!("Select {label} model")).await
                    else {
                        continue;
                    };
                    let endpoint = self.endpoint().await;
                    let body = json!({ "baseUrl": endpoint, "apiKey": key, "model": model });
                    self.report(
                        self.send(
                            reqwest::Method::POST,
                            &format!("/api/cli-tools/{tool}-settings"),
                            Some(&body),
                        )
                        .await,
                        &format!("{label} setup completed"),
                    )
                    .await;
                }
                Some(_) => {
                    self.report(
                        self.send(
                            reqwest::Method::DELETE,
                            &format!("/api/cli-tools/{tool}-settings"),
                            None,
                        )
                        .await,
                        &format!("{label} settings reset"),
                    )
                    .await;
                }
            }
        }
    }

    async fn opencode_menu(&self) {
        loop {
            let settings = self.tool_settings("opencode", None).await;
            let installed = settings
                .get("installed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let configured = settings
                .get("has9Router")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut header = vec![if installed {
                "Status: OpenCode CLI installed".to_string()
            } else {
                "Status: OpenCode CLI not installed".to_string()
            }];
            header.push(if configured {
                "9Router: configured".to_string()
            } else {
                "9Router: not configured".to_string()
            });
            let base_url = text(&settings["opencode"], "baseURL");
            if !base_url.is_empty() {
                header.push(format!("Endpoint: {base_url}"));
            }
            let models = array_of(&settings["opencode"], "models");
            if !models.is_empty() {
                header.push(format!(
                    "Models: {}",
                    models
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            let items = vec!["Quick Setup".to_string(), "Reset to Default".to_string()];
            render(
                "OpenCode CLI Settings",
                &["9Router", "CLI Tools", "OpenCode"],
                &header,
                &items,
            );
            match choose(items.len()) {
                None => return,
                Some(0) => {
                    let Some(key) = self.first_key().await else {
                        println!("\nNo API keys found. Create one in API Keys menu first.");
                        pause();
                        continue;
                    };
                    let Some(models) = self.pick_models(1).await else {
                        continue;
                    };
                    let active = models.first().cloned().unwrap_or_default();
                    let endpoint = self.endpoint().await;
                    let body = json!({
                        "baseUrl": endpoint,
                        "apiKey": key,
                        "models": models,
                        "activeModel": active,
                    });
                    self.report(
                        self.send(
                            reqwest::Method::POST,
                            "/api/cli-tools/opencode-settings",
                            Some(&body),
                        )
                        .await,
                        "OpenCode setup completed",
                    )
                    .await;
                }
                Some(_) => {
                    self.report(
                        self.send(
                            reqwest::Method::DELETE,
                            "/api/cli-tools/opencode-settings",
                            None,
                        )
                        .await,
                        "OpenCode settings reset",
                    )
                    .await;
                }
            }
        }
    }

    async fn hermes_menu(&self) {
        let mut active = "default".to_string();
        loop {
            let profiles = self
                .get("/api/cli-tools/hermes-profiles")
                .await
                .map(|r| array_of(&r.body, "profiles"))
                .unwrap_or_default();
            if !profiles.is_empty() && !profiles.iter().any(|p| text(p, "name") == active) {
                active = "default".to_string();
            }
            let settings = self.tool_settings("hermes", Some(&active)).await;
            let installed = settings
                .get("installed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let configured = settings
                .get("has9Router")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut header = vec![
                if installed {
                    "Status: Hermes Agent installed".to_string()
                } else {
                    "Status: Hermes Agent not installed".to_string()
                },
                format!(
                    "9Router: {} ({active})",
                    if configured {
                        "configured"
                    } else {
                        "not configured"
                    }
                ),
            ];
            let base_url = text(&settings["settings"]["model"], "base_url");
            if !base_url.is_empty() {
                header.push(format!("Endpoint: {base_url}"));
            }
            let items = vec![
                format!("Profile: {active}"),
                "Quick Setup".to_string(),
                "Reset Profile".to_string(),
            ];
            render(
                "Hermes Agent Settings",
                &["9Router", "CLI Tools", "Hermes"],
                &header,
                &items,
            );
            match choose(items.len()) {
                None => return,
                Some(0) => {
                    if profiles.is_empty() {
                        println!("\nNo Hermes profiles found.");
                        pause();
                        continue;
                    }
                    let names: Vec<String> = profiles.iter().map(|p| text(p, "name")).collect();
                    render(
                        "Hermes Profiles",
                        &["9Router", "CLI Tools", "Hermes"],
                        &[],
                        &names,
                    );
                    if let Some(i) = choose(names.len()) {
                        active = names[i].clone();
                    }
                }
                Some(1) => {
                    let Some(key) = self.first_key().await else {
                        println!("\nNo API keys found. Create one in API Keys menu first.");
                        pause();
                        continue;
                    };
                    let Some(model) = self.pick_one_model("Select Hermes model").await else {
                        continue;
                    };
                    let endpoint = self.endpoint().await;
                    let body = json!({ "baseUrl": endpoint, "apiKey": key, "model": model });
                    self.report(
                        self.send(
                            reqwest::Method::POST,
                            &format!(
                                "/api/cli-tools/hermes-settings?profile={}",
                                urlencode(&active)
                            ),
                            Some(&body),
                        )
                        .await,
                        "Hermes setup completed",
                    )
                    .await;
                }
                Some(_) => {
                    self.report(
                        self.send(
                            reqwest::Method::DELETE,
                            &format!(
                                "/api/cli-tools/hermes-settings?profile={}",
                                urlencode(&active)
                            ),
                            None,
                        )
                        .await,
                        &format!("Hermes settings reset for \"{active}\""),
                    )
                    .await;
                }
            }
        }
    }

    /// Single-model picker (reference: `selectModelFromList`).
    async fn pick_one_model(&self, title: &str) -> Option<String> {
        let mut picked = self.pick_models(1).await?;
        if picked.is_empty() {
            return None;
        }
        println!("\n{} -> {}", title, picked[0]);
        Some(picked.remove(0))
    }

    // ── settings ─────────────────────────────────────────────────────────────

    async fn settings_menu(&self) {
        loop {
            let settings = self
                .get("/api/settings")
                .await
                .map(|r| r.body)
                .unwrap_or(Value::Null);
            let tunnel = self
                .get("/api/tunnel/status")
                .await
                .map(|r| r.body)
                .unwrap_or(Value::Null);
            let tunnel_enabled = tunnel["tunnel"].get("enabled") == Some(&Value::Bool(true));
            let public_url = text(&tunnel["tunnel"], "publicUrl");
            let rtk_on = settings.get("rtkEnabled") != Some(&Value::Bool(false));
            let headroom_on = settings.get("headroomEnabled") == Some(&Value::Bool(true));
            let auth_mode = {
                let m = text(&settings, "authMode");
                if m.is_empty() {
                    "password".to_string()
                } else {
                    m
                }
            };

            let mut header = Vec::new();
            if tunnel_enabled && !public_url.is_empty() {
                header.push(format!("Endpoint: {public_url}/v1"));
                header.push(format!(
                    "Tunnel: ON ({})",
                    text(&tunnel["tunnel"], "shortId")
                ));
            } else {
                header.push(format!("Endpoint: {}/v1", self.base));
                header.push("Tunnel: OFF (local only)".to_string());
            }
            header.push(format!(
                "RTK: {} (Token Saver)",
                if rtk_on { "ON" } else { "OFF" }
            ));
            header.push(format!(
                "Headroom: {} ({})",
                if headroom_on { "ON" } else { "OFF" },
                {
                    let url = text(&settings, "headroomUrl");
                    if url.is_empty() {
                        "http://localhost:8787".to_string()
                    } else {
                        url
                    }
                }
            ));
            header.push(format!("Auth: {} (login mode)", auth_mode.to_uppercase()));

            let items = vec![
                "Tunnel ON".to_string(),
                "Tunnel OFF".to_string(),
                format!(
                    "Token Saver (RTK): {} -> toggle",
                    if rtk_on { "ON" } else { "OFF" }
                ),
                format!(
                    "Token Saver (Headroom): {} -> toggle",
                    if headroom_on { "ON" } else { "OFF" }
                ),
                "Reset Password to Default".to_string(),
                if auth_mode == "password" {
                    "Reset Auth Mode (already password)".to_string()
                } else {
                    format!("Reset Auth Mode to Password (current: {auth_mode})")
                },
            ];
            render("Settings", &["9Router", "Settings"], &header, &items);

            match choose(items.len()) {
                None => return,
                Some(0) => {
                    println!("\nCreating tunnel...");
                    self.report(
                        self.send(reqwest::Method::POST, "/api/tunnel/enable", None)
                            .await,
                        "Tunnel enabled",
                    )
                    .await;
                }
                Some(1) => {
                    self.report(
                        self.send(reqwest::Method::POST, "/api/tunnel/disable", None)
                            .await,
                        "Tunnel disabled",
                    )
                    .await;
                }
                Some(2) => {
                    let body = json!({ "rtkEnabled": !rtk_on });
                    self.report(
                        self.send(reqwest::Method::PATCH, "/api/settings", Some(&body))
                            .await,
                        if rtk_on {
                            "Token Saver disabled"
                        } else {
                            "Token Saver enabled"
                        },
                    )
                    .await;
                }
                Some(3) => {
                    let body = json!({ "headroomEnabled": !headroom_on });
                    self.report(
                        self.send(reqwest::Method::PATCH, "/api/settings", Some(&body))
                            .await,
                        if headroom_on {
                            "Headroom disabled"
                        } else {
                            "Headroom enabled"
                        },
                    )
                    .await;
                }
                Some(4) => {
                    if !confirm("Reset dashboard password to default \"123456\"?") {
                        return;
                    }
                    self.report(
                        self.send(reqwest::Method::POST, "/api/auth/reset-password", None)
                            .await,
                        "Password reset. Default: 123456",
                    )
                    .await;
                }
                Some(_) => {
                    if auth_mode == "password" {
                        println!("\nAuth mode is already password.");
                        pause();
                        continue;
                    }
                    if !confirm("Reset auth mode to PASSWORD (disable OIDC)?") {
                        continue;
                    }
                    let body = json!({ "authMode": "password" });
                    self.report(
                        self.send(reqwest::Method::PATCH, "/api/settings", Some(&body))
                            .await,
                        "Auth mode reset to password. OIDC disabled.",
                    )
                    .await;
                }
            }
        }
    }
}

/// Pull `key = "value"` out of the raw Codex TOML string (reference `buildCodexHeader`).
fn find_toml_value(settings: &Value, key: &str) -> String {
    let raw = text(settings, "config");
    for line in raw.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(&format!("{key} = ")) {
            return rest.trim().trim_matches('"').to_string();
        }
    }
    String::new()
}

fn urlencode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_token_stays_on_loopback() {
        for base in [
            "http://localhost:20128",
            "http://127.0.0.1",
            "https://[::1]",
        ] {
            assert_eq!(local_origin(base).ok().as_deref(), Some(base));
        }
        for base in [
            "http://localhost.example",
            "https://127.0.0.1@example.org",
            "http://192.0.2.1",
        ] {
            assert!(local_origin(base).is_err());
        }
    }

    #[test]
    fn parses_number_lists_and_filters_duplicates() {
        assert_eq!(parse_indexes("1,3 5", 5), vec![0, 2, 4]);
        assert_eq!(parse_indexes("2,2,x,99", 3), vec![1]);
        assert!(parse_indexes("", 3).is_empty());
    }

    #[test]
    fn truncates_on_char_boundaries() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcdef", 5), "ab...");
        assert_eq!(truncate("日本語テキスト", 4), "日...");
    }

    #[test]
    fn reads_raw_codex_base_url() {
        let settings =
            json!({ "config": "model = \"x\"\n[9router]\nbase_url = \"http://h/v1\"\n" });
        assert_eq!(find_toml_value(&settings, "base_url"), "http://h/v1");
        assert_eq!(find_toml_value(&settings, "missing"), "");
    }
}

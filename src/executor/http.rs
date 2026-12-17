//! Upstream HTTP client pool with outbound proxy support and keep-alive cap
//! (reference: `open-sse/utils/proxyFetch.js`, `open-sse/config/runtimeConfig.js`).

use crate::config::RuntimeConfig;
use crate::db::Settings;
use crate::types::Credentials;
use reqwest::{Client, Proxy};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const MAX_CACHED_PROXY_CLIENTS: usize = 20;
const ALLOWED_PROXY_SCHEMES: &[&str] = &["http", "https", "socks5", "socks4", "socks5h", "socks4a"];

/// Reusable HTTP clients (direct + SQLite outbound proxy + per-proxy cache).
#[derive(Debug, Clone)]
pub struct HttpClients {
    direct: Client,
    direct_no_redirect: Client,
    env_proxy_client: Option<Client>,
    keepalive: Duration,
    outbound_http_proxy: Option<String>,
    outbound_https_proxy: Option<String>,
    outbound_all_proxy: Option<String>,
    outbound_no_proxy: Option<String>,
    /// Runtime global outbound proxy loaded from SQLite `settings`
    /// (`outboundProxyEnabled`, `outboundProxyUrl`, `outboundNoProxy`).
    settings_proxy: Arc<RwLock<Option<(String, String)>>>,
    proxy_cache: Arc<Mutex<HashMap<String, Client>>>,
}

impl HttpClients {
    /// Build the default direct client + env-configured proxy client.
    pub fn from_config(cfg: &RuntimeConfig) -> Result<Self, reqwest::Error> {
        let direct = build_client(cfg.fetch_keepalive_timeout, None, false, false, true)?;
        let direct_no_redirect =
            build_client(cfg.fetch_keepalive_timeout, None, false, false, false)?;
        let env_proxy_client = build_env_proxy_client(cfg).ok().flatten();
        Ok(Self {
            direct,
            direct_no_redirect,
            env_proxy_client,
            keepalive: cfg.fetch_keepalive_timeout,
            outbound_http_proxy: cfg.outbound_http_proxy.clone(),
            outbound_https_proxy: cfg.outbound_https_proxy.clone(),
            outbound_all_proxy: cfg.outbound_all_proxy.clone(),
            outbound_no_proxy: cfg.outbound_no_proxy.clone(),
            settings_proxy: Arc::new(RwLock::new(None)),
            proxy_cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Synchronize global outbound proxy settings from SQLite `settings`
    /// (`applyOutboundProxyEnv` in `src/lib/network/outboundProxy.js`).
    pub fn apply_settings_proxy(&self, settings: &Settings) {
        let enabled = settings
            .get("outboundProxyEnabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let raw_url = settings
            .str_key("outboundProxyUrl")
            .map(str::trim)
            .unwrap_or("");
        let no_proxy = settings
            .str_key("outboundNoProxy")
            .map(str::trim)
            .unwrap_or("");
        let next = if enabled && !raw_url.is_empty() {
            validate_proxy_url(raw_url).map(|u| (u, no_proxy.to_string()))
        } else {
            None
        };
        if let Ok(mut guard) = self.settings_proxy.write() {
            *guard = next;
        }
    }

    /// Probe connectivity through a proxy URL (`testProxyUrl`).
    pub async fn test_proxy(
        &self,
        proxy_url: &str,
        test_target: &str,
        timeout: Duration,
    ) -> Result<(u16, u64), String> {
        let validated =
            validate_proxy_url(proxy_url).ok_or_else(|| "Invalid proxy URL scheme".to_string())?;
        let client = self
            .cached_proxy_client(&validated)
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        let resp = tokio::time::timeout(timeout, client.get(test_target).send())
            .await
            .map_err(|_| "Proxy test timed out".to_string())?
            .map_err(|e| e.to_string())?;
        Ok((resp.status().as_u16(), started.elapsed().as_millis() as u64))
    }

    /// Pick the appropriate `reqwest::Client` for a target URL + connection proxy settings.
    ///
    /// Note: per-request connect/headers timeout is enforced via `tokio::time::timeout`
    /// around `.send()` rather than `ClientBuilder::timeout`, so long SSE streams are
    /// never aborted by a total-request timeout.
    pub fn client_for(
        &self,
        target_url: &str,
        creds: Option<&Credentials>,
    ) -> Result<Client, String> {
        self.client_for_with_options(target_url, creds, false, true)
    }

    /// Pick a fresh-socket `reqwest::Client` (no pooled keep-alive reuse) for retries
    /// after stale-connection 502s or transport resets (`forceFreshSocket` in `proxyFetch.js`).
    pub fn fresh_client_for(
        &self,
        target_url: &str,
        creds: Option<&Credentials>,
    ) -> Result<Client, String> {
        self.client_for_with_options(target_url, creds, true, true)
    }

    /// Pick a `reqwest::Client` that refuses HTTP redirects (`redirect: "error"` in `bedrock.js`),
    /// preventing AWS SigV4 signed requests from replaying `x-amz-security-token` elsewhere.
    pub fn no_redirect_client_for(
        &self,
        target_url: &str,
        creds: Option<&Credentials>,
    ) -> Result<Client, String> {
        self.client_for_with_options(target_url, creds, false, false)
    }

    fn client_for_with_options(
        &self,
        target_url: &str,
        creds: Option<&Credentials>,
        fresh_socket: bool,
        follow_redirects: bool,
    ) -> Result<Client, String> {
        // 1. Per-connection explicit proxy (providerSpecificData)
        if let Some(c) = creds {
            let enabled = c
                .provider_specific_data
                .get("connectionProxyEnabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let strict = c
                .provider_specific_data
                .get("strictProxy")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let has_relay = c
                .psd_str("vercelRelayUrl")
                .is_some_and(|u| !u.trim().is_empty());
            let raw_url = c.psd_str("connectionProxyUrl").unwrap_or("").trim();
            let no_proxy = c.psd_str("connectionNoProxy").unwrap_or("").trim();
            let bypassed = !no_proxy.is_empty() && should_bypass_no_proxy(target_url, no_proxy);
            let proxy_intended = enabled
                || !raw_url.is_empty()
                || c.psd_str("proxyPoolId")
                    .is_some_and(|s| !s.trim().is_empty())
                || c.psd_str("connectionProxyPoolId")
                    .is_some_and(|s| !s.trim().is_empty());

            if enabled && !raw_url.is_empty() && !bypassed {
                let normalized = normalize_proxy_url(raw_url);
                let client_res = if fresh_socket || !follow_redirects {
                    build_client(
                        self.keepalive,
                        Some(&normalized),
                        false,
                        fresh_socket,
                        follow_redirects,
                    )
                } else {
                    self.cached_proxy_client(&normalized)
                };
                return client_res.map_err(|e| {
                    if strict {
                        format!("[ProxyFetch] Proxy required but failed (strictProxy=true): {e}")
                    } else {
                        e.to_string()
                    }
                });
            }

            // Strict mode means "never leave over the direct IP" when a proxy was intended
            // and neither resolved nor routed via an HTTP relay pool (proxyFetch.js L579-585).
            if strict && proxy_intended && !has_relay && !bypassed {
                return Err(
                    "[ProxyFetch] Proxy required but none resolved (strictProxy=true)".into(),
                );
            }
        }

        // 2. Global SQLite outbound proxy (`settings.outboundProxyEnabled`)
        let settings_pair = self.settings_proxy.read().ok().and_then(|g| g.clone());
        if let Some((proxy_url, no_proxy)) = settings_pair {
            if !should_bypass_no_proxy(target_url, &no_proxy) {
                let normalized = normalize_proxy_url(&proxy_url);
                let client_res = if fresh_socket || !follow_redirects {
                    build_client(
                        self.keepalive,
                        Some(&normalized),
                        false,
                        fresh_socket,
                        follow_redirects,
                    )
                } else {
                    self.cached_proxy_client(&normalized)
                };
                if let Ok(c) = client_res {
                    return Ok(c);
                }
            }
        }

        // 3. Environment outbound proxy (respecting NO_PROXY)
        if let Some(env_url) = self.env_proxy_url(target_url) {
            if !fresh_socket && follow_redirects {
                if let Some(c) = &self.env_proxy_client {
                    return Ok(c.clone());
                }
                if let Ok(c) = self.cached_proxy_client(&normalize_proxy_url(&env_url)) {
                    return Ok(c);
                }
            } else if let Ok(c) = build_client(
                self.keepalive,
                Some(&normalize_proxy_url(&env_url)),
                false,
                fresh_socket,
                follow_redirects,
            ) {
                return Ok(c);
            }
        }

        if fresh_socket {
            return build_client(self.keepalive, None, false, true, follow_redirects)
                .map_err(|e| e.to_string());
        }
        if !follow_redirects {
            return Ok(self.direct_no_redirect.clone());
        }
        Ok(self.direct.clone())
    }

    /// Direct client (no proxy) for internal/OAuth calls when no proxy applies.
    pub fn direct(&self) -> &Client {
        &self.direct
    }

    fn env_proxy_url(&self, target_url: &str) -> Option<String> {
        if let Some(np) = self.outbound_no_proxy.as_deref() {
            if should_bypass_no_proxy(target_url, np) {
                return None;
            }
        }
        let scheme = url::Url::parse(target_url)
            .ok()?
            .scheme()
            .to_ascii_lowercase();
        if scheme == "https" {
            self.outbound_https_proxy
                .clone()
                .or_else(|| self.outbound_all_proxy.clone())
        } else {
            self.outbound_http_proxy
                .clone()
                .or_else(|| self.outbound_all_proxy.clone())
        }
    }

    fn cached_proxy_client(&self, proxy_url: &str) -> Result<Client, reqwest::Error> {
        if let Ok(cache) = self.proxy_cache.lock() {
            if let Some(client) = cache.get(proxy_url) {
                return Ok(client.clone());
            }
        }
        let client = build_client(self.keepalive, Some(proxy_url), false, false, true)?;
        if let Ok(mut cache) = self.proxy_cache.lock() {
            if cache.len() >= MAX_CACHED_PROXY_CLIENTS {
                if let Some(first_key) = cache.keys().next().cloned() {
                    cache.remove(&first_key);
                }
            }
            cache.insert(proxy_url.to_string(), client.clone());
        }
        Ok(client)
    }
}

fn validate_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('`')
        || trimmed.contains('$')
    {
        return None;
    }
    let normalized = normalize_proxy_url(trimmed);
    let parsed = url::Url::parse(&normalized).ok()?;
    if !ALLOWED_PROXY_SCHEMES.contains(&parsed.scheme().to_ascii_lowercase().as_str()) {
        return None;
    }
    Some(parsed.to_string())
}

fn build_client(
    keepalive: Duration,
    proxy_url: Option<&str>,
    no_env_proxy: bool,
    fresh_socket: bool,
    follow_redirects: bool,
) -> Result<Client, reqwest::Error> {
    let mut builder = Client::builder().tcp_keepalive(Some(Duration::from_secs(30)));
    if fresh_socket {
        builder = builder.pool_max_idle_per_host(0);
    } else {
        builder = builder.pool_idle_timeout(keepalive);
    }
    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if let Some(p) = proxy_url {
        builder = builder.proxy(Proxy::all(p)?);
    } else if !no_env_proxy {
        builder = builder.no_proxy();
    }
    builder.build()
}

fn build_env_proxy_client(cfg: &RuntimeConfig) -> Result<Option<Client>, reqwest::Error> {
    if cfg.outbound_http_proxy.is_none()
        && cfg.outbound_https_proxy.is_none()
        && cfg.outbound_all_proxy.is_none()
    {
        return Ok(None);
    }
    let mut builder = Client::builder()
        .pool_idle_timeout(cfg.fetch_keepalive_timeout)
        .tcp_keepalive(Some(Duration::from_secs(30)));
    if let Some(p) = &cfg.outbound_all_proxy {
        builder = builder.proxy(Proxy::all(normalize_proxy_url(p))?);
    }
    if let Some(p) = &cfg.outbound_http_proxy {
        builder = builder.proxy(Proxy::http(normalize_proxy_url(p))?);
    }
    if let Some(p) = &cfg.outbound_https_proxy {
        builder = builder.proxy(Proxy::https(normalize_proxy_url(p))?);
    }
    Ok(Some(builder.build()?))
}

fn normalize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if url::Url::parse(trimmed).is_ok() {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    }
}

/// `shouldBypassByNoProxy(targetUrl, noProxyValue)`.
pub fn should_bypass_no_proxy(target_url: &str, no_proxy: &str) -> bool {
    if no_proxy.trim().is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(target_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let hostname = host.to_ascii_lowercase();
    no_proxy
        .split(',')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .any(|pat| {
            if pat == "*" {
                return true;
            }
            if let Some(bare) = pat.strip_prefix('.') {
                hostname.ends_with(&pat) || hostname == bare
            } else {
                hostname == pat || hostname.ends_with(&format!(".{pat}"))
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_proxy_matching() {
        assert!(should_bypass_no_proxy(
            "http://localhost:8080/v1",
            "localhost,127.0.0.1"
        ));
        assert!(should_bypass_no_proxy(
            "https://sub.example.com/a",
            ".example.com"
        ));
        assert!(should_bypass_no_proxy(
            "https://example.com/a",
            ".example.com"
        ));
        assert!(!should_bypass_no_proxy(
            "https://other.com/a",
            "example.com"
        ));
        assert!(should_bypass_no_proxy("https://any.com/a", "*"));
    }

    #[test]
    fn strict_proxy_allows_relay_pool_and_blocks_unresolved_pool() {
        let cfg = RuntimeConfig::for_test(std::env::temp_dir());
        let clients = HttpClients::from_config(&cfg).unwrap();

        // Relay pool with strictProxy=true and connectionProxyEnabled=false must NOT fail
        let mut relay_creds = Credentials::default();
        relay_creds
            .provider_specific_data
            .insert("strictProxy".into(), serde_json::json!(true));
        relay_creds
            .provider_specific_data
            .insert("connectionProxyEnabled".into(), serde_json::json!(false));
        relay_creds.provider_specific_data.insert(
            "vercelRelayUrl".into(),
            serde_json::json!("https://relay.example.com/api"),
        );
        assert!(clients
            .client_for("https://relay.example.com/api", Some(&relay_creds))
            .is_ok());

        // Strict proxy with intended pool and no resolved proxy MUST fail
        let mut strict_empty = Credentials::default();
        strict_empty
            .provider_specific_data
            .insert("strictProxy".into(), serde_json::json!(true));
        strict_empty
            .provider_specific_data
            .insert("proxyPoolId".into(), serde_json::json!("pool-1"));
        assert!(clients
            .client_for(
                "https://api.openai.com/v1/chat/completions",
                Some(&strict_empty)
            )
            .is_err());

        // strictProxy=true with NO proxy intended (e.g. Qoder replay guard) passes
        let mut no_intent = Credentials::default();
        no_intent
            .provider_specific_data
            .insert("strictProxy".into(), serde_json::json!(true));
        assert!(clients
            .client_for(
                "https://api.openai.com/v1/chat/completions",
                Some(&no_intent)
            )
            .is_ok());
    }
}

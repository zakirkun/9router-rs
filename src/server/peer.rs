//! Socket-derived peer identity and reverse-proxy hygiene
//! (reference: `custom-server.js`, `src/dashboardGuard.js`).

use crate::util::is_loopback_hostname;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request};
use std::net::SocketAddr;

/// Derived peer metadata attached to each request by the guard middleware.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    /// Unspoofable socket peer IP (or forwarded client IP if the TCP peer is a loopback proxy).
    pub client_ip: String,
    /// True if `X-Forwarded-For` or `X-Real-IP` was present on the incoming request.
    pub via_proxy: bool,
    /// True if the TCP socket peer itself is loopback (`127.0.0.1`, `::1`, `::ffff:127.0.0.1`).
    pub socket_is_loopback: bool,
}

impl PeerInfo {
    /// Extract peer info from TCP `ConnectInfo<SocketAddr>` and incoming headers.
    ///
    /// Matches `custom-server.js`:
    /// - Forwarding headers (`x-real-ip`, `x-forwarded-for`) are trusted ONLY when the
    ///   TCP socket peer is a loopback reverse proxy.
    /// - Any presence of `x-real-ip` or `x-forwarded-for` sets `via_proxy = true`,
    ///   causing [`Self::is_local_request`] to return `false`.
    pub fn from_request<B>(req: &Request<B>) -> Self {
        Self::from_request_with_trust_proxy(req, false)
    }

    pub fn from_request_with_trust_proxy<B>(req: &Request<B>, trust_proxy: bool) -> Self {
        if let Some(existing) = req.extensions().get::<PeerInfo>() {
            return existing.clone();
        }
        let socket_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip().to_string())
            .unwrap_or_default();
        Self::from_socket_and_headers_with_trust(&socket_ip, req.headers(), trust_proxy)
    }

    pub fn from_socket_and_headers(socket_ip: &str, headers: &HeaderMap) -> Self {
        Self::from_socket_and_headers_with_trust(socket_ip, headers, false)
    }

    pub fn from_socket_and_headers_with_trust(
        socket_ip: &str,
        headers: &HeaderMap,
        trust_proxy: bool,
    ) -> Self {
        let xff = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let x_real_ip = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let via_proxy = xff.is_some() || x_real_ip.is_some();
        let socket_is_loopback = is_loopback_hostname(socket_ip);

        let proxy_ip = x_real_ip.or_else(|| {
            xff.and_then(|raw| raw.split(',').next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

        let client_ip = match (socket_is_loopback || trust_proxy, proxy_ip) {
            (true, Some(pip)) => pip.to_string(),
            _ => socket_ip.to_string(),
        };

        Self {
            client_ip,
            via_proxy,
            socket_is_loopback,
        }
    }

    /// Reference `isLocalRequest(request)` in `src/dashboardGuard.js`:
    /// - Fails if request came through a reverse proxy (`via_proxy`)
    /// - Fails if peer IP is not loopback
    /// - Fails if `Origin` header is present and not a loopback hostname (CSRF protection)
    pub fn is_local_request(&self, headers: &HeaderMap) -> bool {
        if self.via_proxy {
            return false;
        }
        if !is_loopback_hostname(&self.client_ip) {
            return false;
        }
        if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
            let Ok(parsed) = url::Url::parse(origin) else {
                return false;
            };
            let Some(host) = parsed.host_str() else {
                return false;
            };
            if !is_loopback_hostname(host) {
                return false;
            }
        }
        true
    }

    /// Scrub spoofable internal & forwarding headers from the downstream request
    /// after [`PeerInfo`] has been derived from the real TCP socket
    /// (reference: `custom-server.js:55-72`).
    pub fn scrub_request_headers(&self, headers: &mut HeaderMap, trust_proxy: bool) {
        headers.remove("x-9r-real-ip");
        headers.remove("x-9r-via-proxy");
        headers.remove("x-9r-peer-token");
        headers.remove("x-forwarded-for");
        if !self.socket_is_loopback && !trust_proxy {
            headers.remove("x-real-ip");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn direct_loopback_is_local_but_proxied_is_not() {
        let h = HeaderMap::new();
        let direct = PeerInfo::from_socket_and_headers("127.0.0.1", &h);
        assert!(direct.is_local_request(&h));

        let mut proxied_h = HeaderMap::new();
        proxied_h.insert("x-forwarded-for", HeaderValue::from_static("127.0.0.1"));
        let proxied = PeerInfo::from_socket_and_headers("127.0.0.1", &proxied_h);
        assert!(proxied.via_proxy);
        assert!(!proxied.is_local_request(&proxied_h));
    }

    #[test]
    fn spoofed_xff_from_remote_peer_is_ignored() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", HeaderValue::from_static("127.0.0.1"));
        let remote = PeerInfo::from_socket_and_headers("203.0.113.9", &h);
        assert_eq!(remote.client_ip, "203.0.113.9");
        assert!(!remote.is_local_request(&h));
    }

    #[test]
    fn cross_origin_browser_request_blocked_from_local_privilege() {
        let mut h = HeaderMap::new();
        h.insert("origin", HeaderValue::from_static("https://evil.example"));
        let direct = PeerInfo::from_socket_and_headers("127.0.0.1", &h);
        assert!(!direct.is_local_request(&h));

        let mut ok_h = HeaderMap::new();
        ok_h.insert("origin", HeaderValue::from_static("http://localhost:20128"));
        assert!(direct.is_local_request(&ok_h));
    }

    #[test]
    fn scrub_request_headers_strips_spoofable_headers_and_preserves_cli_token() {
        let mut h = HeaderMap::new();
        h.insert("x-9r-real-ip", HeaderValue::from_static("127.0.0.1"));
        h.insert("x-9r-via-proxy", HeaderValue::from_static("1"));
        h.insert("x-9r-peer-token", HeaderValue::from_static("forged"));
        h.insert("x-forwarded-for", HeaderValue::from_static("127.0.0.1"));
        h.insert("x-real-ip", HeaderValue::from_static("127.0.0.1"));
        h.insert("x-9r-cli-token", HeaderValue::from_static("valid-cli-tok"));

        let remote = PeerInfo::from_socket_and_headers_with_trust("203.0.113.5", &h, false);
        assert_eq!(remote.client_ip, "203.0.113.5");
        assert!(remote.via_proxy);
        remote.scrub_request_headers(&mut h, false);

        assert!(h.get("x-9r-real-ip").is_none());
        assert!(h.get("x-9r-via-proxy").is_none());
        assert!(h.get("x-9r-peer-token").is_none());
        assert!(h.get("x-forwarded-for").is_none());
        assert!(h.get("x-real-ip").is_none());
        assert_eq!(
            h.get("x-9r-cli-token").and_then(|v| v.to_str().ok()),
            Some("valid-cli-tok")
        );
    }
}

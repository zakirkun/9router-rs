//! Authentication, access-control, `h2c` downgrade, and Xiaomi MiMo login reverse-proxy middleware
//! (reference: `src/dashboardGuard.js`, `src/proxy.js`, `src/lib/mimoLoginSession.js`,
//! `custom-server.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::auth::machine_id::CLI_TOKEN_HEADER;
use crate::auth::session::{extract_cookie, verify_token, AUTH_COOKIE_NAME};
use crate::error::json_response;
use crate::server::peer::PeerInfo;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

const PUBLIC_API_PATHS: &[&str] = &[
    "/api/health",
    "/api/init",
    "/api/locale",
    "/api/public/status",
    "/api/auth/login",
    "/api/auth/logout",
    "/api/auth/status",
    "/api/auth/oidc",
    "/api/auth/saml",
    "/api/version",
    "/api/settings/require-login",
];

const PUBLIC_PREFIXES: &[&str] = &[
    "/v1",
    "/v1beta",
    "/api/v1",
    "/api/v1beta",
    "/api/tags",
    "/api/chat",
    "/codex",
    "/responses",
    "/systemone",
];

const ALWAYS_PROTECTED: &[&str] = &[
    "/api/shutdown",
    "/api/settings/database",
    "/api/version/shutdown",
    "/api/version/update",
    "/api/auth/oidc/test",
    "/api/auth/saml/test",
    "/api/oauth/commandcode/auto-import",
    "/api/oauth/cursor/auto-import",
    "/api/oauth/kiro/auto-import",
    "/api/oauth/xiaomi-mimo/auto-import",
    "/api/oauth/zed/auto-import",
    "/api/oauth/minimax-code/lease",
    "/api/oauth/minimax-code-global/lease",
];

const LOCAL_ONLY_PATHS: &[&str] = &[
    "/api/cli-tools/cowork-settings",
    "/api/cli-tools/antigravity-mitm",
    "/api/mcp/",
    "/api/tunnel/tailscale-install",
    "/api/tunnel/tailscale-enable",
    "/api/tunnel/tailscale-disable",
    "/api/tunnel/tailscale-check",
    "/api/tunnel/enable",
    "/api/tunnel/disable",
    "/api/oauth/commandcode/auto-import",
    "/api/oauth/cursor/auto-import",
    "/api/oauth/kiro/auto-import",
    "/api/oauth/xiaomi-mimo/auto-import",
    "/api/oauth/zed/auto-import",
    "/api/oauth/minimax-code/lease",
    "/api/oauth/minimax-code-global/lease",
    "/api/auth/reset-password",
    "/api/headroom/start",
    "/api/headroom/stop",
    "/api/headroom/proxy",
];

// ── Xiaomi MiMo interactive login reverse-proxy constants (`src/lib/mimoLoginSession.js`) ──

const MIMO_ACCOUNT_HOST: &str = "account.xiaomi.com";
const MIMO_SESSION_COOKIE: &str = "9r_mimo_login";
const MIMO_SESSION_TTL_MS: i64 = 15 * 60 * 1000;
const MIMO_COOKIE_JSON_BUDGET: usize = 2800;
const MIMO_CLEAR_COOKIE: &str = "9r_mimo_login=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0";

const ALL_MIMO_BASES: &[&str] = &[
    "https://mimo-server-cn.xiaomimimo.com",
    "https://mimo-server-sgp.xiaomimimo.com",
    "https://mimo-server-ams.xiaomimimo.com",
    "https://mimo-server-ru.xiaomimimo.com",
    "https://mimo-server-in.xiaomimimo.com",
];

const MIMO_APP_PREFIXES: &[&str] = &[
    "/_next/",
    "/_app/",
    "/api/",
    "/dashboard",
    "/v1/",
    "/v1beta/",
    "/login",
    "/landing",
    "/status",
    "/__mimo_login/",
    "/i18n/",
    "/icons/",
    "/providers/",
    "/backgrounds/",
];

const MIMO_APP_FILES: &[&str] = &[
    "/",
    "/favicon.svg",
    "/favicon.ico",
    "/file.svg",
    "/globe.svg",
    "/next.svg",
    "/vercel.svg",
    "/window.svg",
    "/sw.js",
    "/robots.txt",
    "/manifest.webmanifest",
];

const MIMO_STRIP_UPSTREAM_HEADERS: &[&str] = &[
    "host",
    "cookie",
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "upgrade",
    "expect",
    "proxy-connection",
    "authorization",
    "proxy-authorization",
    "x-9r-cli-token",
    "accept-encoding",
];

static MIMO_KEEP_COOKIE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(passToken|userId|cUserId|serviceToken|.*_serviceToken|.*_ph|.*_slh|deviceId)$")
        .ok()
});

static MIMO_HOST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^mimo-server-(cn|sgp|ams|ru|in)\.xiaomimimo\.com$").ok());

fn matches_prefix(pathname: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| {
        if p.ends_with('/') {
            pathname.starts_with(p)
        } else {
            pathname == *p || pathname.starts_with(&format!("{p}/"))
        }
    })
}

fn is_public_llm_api(pathname: &str) -> bool {
    matches_prefix(pathname, PUBLIC_PREFIXES)
}

fn is_public_api(pathname: &str) -> bool {
    is_public_llm_api(pathname) || matches_prefix(pathname, PUBLIC_API_PATHS)
}

fn has_valid_cli_token(state: &AppState, headers: &HeaderMap) -> bool {
    headers
        .get(CLI_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|tok| state.machine.verify_cli_token(tok))
}

fn has_valid_jwt(state: &AppState, headers: &HeaderMap) -> bool {
    extract_cookie(headers, AUTH_COOKIE_NAME)
        .and_then(|tok| verify_token(state.config.jwt_secret.expose(), &tok))
        .is_some()
}

async fn is_authenticated(state: &AppState, headers: &HeaderMap) -> bool {
    if has_valid_jwt(state, headers) {
        return true;
    }
    if let Ok(settings) = state.db.get_settings().await {
        if !settings.require_login() {
            return true;
        }
    }
    false
}

fn redirect_to(location: &'static str) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::TEMPORARY_REDIRECT;
    resp.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(location));
    resp
}

fn is_tunnel_host_blocked(headers: &HeaderMap, settings: &crate::db::Settings) -> bool {
    if settings.tunnel_dashboard_access() {
        return false;
    }
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let matches_url = |key: &str| {
        settings
            .str_key(key)
            .and_then(|u| url::Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .is_some_and(|h| !h.is_empty() && h == host)
    };
    matches_url("tunnelUrl") || matches_url("tailscaleUrl")
}

/// True when the incoming HTTP request is a browser document navigation request
/// (`Sec-Fetch-Dest: document` or `Accept` including `text/html` / `application/xhtml+xml`).
fn is_document_request(headers: &HeaderMap) -> bool {
    if headers
        .get("sec-fetch-dest")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("document"))
    {
        return true;
    }
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| {
            let low = accept.to_ascii_lowercase();
            low.contains("text/html") || low.contains("application/xhtml+xml")
        })
}

/// Strip HTTP/1.1 `Upgrade: h2c` / `HTTP2-Settings` headers sent by JetBrains Runtime 25
/// so requests downgrade cleanly to HTTP/1.1 (reference: `custom-server.js:80-124`).
fn strip_h2c_upgrade_headers(headers: &mut HeaderMap) {
    let is_h2c = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("h2c"));
    let has_h2_settings = headers.contains_key("http2-settings");
    if !is_h2c && !has_h2_settings {
        return;
    }
    if is_h2c {
        headers.remove(header::UPGRADE);
    }
    headers.remove("http2-settings");
    if let Some(conn) = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    {
        let filtered: Vec<&str> = conn
            .split(',')
            .map(str::trim)
            .filter(|tok| {
                !tok.is_empty()
                    && !tok.eq_ignore_ascii_case("upgrade")
                    && !tok.eq_ignore_ascii_case("http2-settings")
            })
            .collect();
        if filtered.is_empty() {
            headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
        } else if let Ok(hv) = HeaderValue::from_str(&filtered.join(", ")) {
            headers.insert(header::CONNECTION, hv);
        }
    }
}

// ── Xiaomi MiMo Session Cookie & Reverse-Proxy Helpers ──────────────────────

#[derive(Debug, Clone)]
struct MimoCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
}

#[derive(Debug, Clone)]
struct MimoLoginSession {
    state: String,
    region: String,
    proxy_url: Option<String>,
    jar: HashMap<String, MimoCookie>,
    created_at: i64,
    upstream_base: &'static str,
}

fn resolve_mimo_region_base(region: &str) -> &'static str {
    match region.to_ascii_lowercase().as_str() {
        "cn" => "https://mimo-server-cn.xiaomimimo.com",
        "ams" => "https://mimo-server-ams.xiaomimimo.com",
        "ru" => "https://mimo-server-ru.xiaomimimo.com",
        "in" => "https://mimo-server-in.xiaomimimo.com",
        _ => "https://mimo-server-sgp.xiaomimimo.com",
    }
}

fn has_raw_mimo_session_cookie(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|raw| {
            raw.split(';')
                .any(|part| part.trim().starts_with("9r_mimo_login="))
        })
}

fn mimo_origin_of(headers: &HeaderMap, fallback: &str) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    if let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("{proto}://{host}");
    }
    fallback.trim_end_matches('/').to_string()
}

fn mimo_decode_cookie(value: &str) -> Option<MimoLoginSession> {
    let json_str = if let Some(b64) = value.strip_prefix("v2.") {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64)
            .or_else(|_| {
                let std_b64 = b64.replace('-', "+").replace('_', "/");
                let pad = (4 - (std_b64.len() % 4)) % 4;
                base64::engine::general_purpose::STANDARD
                    .decode(format!("{std_b64}{}", "=".repeat(pad)))
            })
            .ok()?;
        String::from_utf8(bytes).ok()?
    } else if let Some(raw) = value.strip_prefix("v1.") {
        url::form_urlencoded::parse(format!("v={raw}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())?
    } else {
        return None;
    };

    let payload: Value = serde_json::from_str(&json_str).ok()?;
    let created_at = payload.get("t").and_then(Value::as_i64)?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    if now_ms - created_at > MIMO_SESSION_TTL_MS {
        return None;
    }
    let state = payload.get("s").and_then(Value::as_str)?.to_string();
    let r = payload.get("r").and_then(Value::as_str).unwrap_or("sgp");
    let region = match r {
        "cn" | "sgp" | "ams" | "ru" | "in" => r.to_string(),
        _ => "sgp".to_string(),
    };
    let proxy_url = payload
        .get("p")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut jar = HashMap::new();
    if let Some(arr) = payload.get("j").and_then(Value::as_array) {
        for raw in arr {
            if let Some(items) = raw.as_array() {
                if let (Some(n), Some(v), Some(d), Some(p)) = (
                    items.first().and_then(Value::as_str),
                    items.get(1).and_then(Value::as_str),
                    items.get(2).and_then(Value::as_str),
                    items.get(3).and_then(Value::as_str),
                ) {
                    let key = format!("{n}|{d}|{p}");
                    jar.insert(
                        key,
                        MimoCookie {
                            name: n.to_string(),
                            value: v.to_string(),
                            domain: d.to_string(),
                            path: p.to_string(),
                        },
                    );
                }
            }
        }
    }
    let upstream_base = resolve_mimo_region_base(&region);
    Some(MimoLoginSession {
        state,
        region,
        proxy_url,
        jar,
        created_at,
        upstream_base,
    })
}

fn mimo_encode_cookie(sess: &MimoLoginSession) -> String {
    let entries: Vec<Value> = sess
        .jar
        .values()
        .map(|c| json!([c.name, c.value, c.domain, c.path]))
        .collect();
    let make_payload = |j: &[Value]| {
        json!({
            "s": sess.state,
            "r": sess.region,
            "t": sess.created_at,
            "p": sess.proxy_url.as_deref().unwrap_or(""),
            "j": j,
        })
        .to_string()
    };
    let mut payload = make_payload(&entries);
    if payload.len() > MIMO_COOKIE_JSON_BUDGET {
        let kept: Vec<Value> = sess
            .jar
            .values()
            .filter(|c| {
                MIMO_KEEP_COOKIE_RE
                    .as_ref()
                    .is_some_and(|re| re.is_match(&c.name))
            })
            .map(|c| json!([c.name, c.value, c.domain, c.path]))
            .collect();
        payload = make_payload(&kept);
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
    format!("v2.{encoded}")
}

fn mimo_attach_session_cookie(mut resp: Response, sess: &MimoLoginSession) -> Response {
    let cookie = format!(
        "{MIMO_SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        mimo_encode_cookie(sess),
        MIMO_SESSION_TTL_MS / 1000
    );
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
    resp
}

fn append_clear_mimo_cookie(mut resp: Response) -> Response {
    resp.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static(MIMO_CLEAR_COOKIE),
    );
    resp
}

fn is_mimo_takeover_path(pathname: &str) -> bool {
    pathname.starts_with("/__mimo_login/mimo/")
}

fn is_mimo_account_proxy_path(pathname: &str) -> bool {
    if MIMO_APP_FILES.contains(&pathname) {
        return false;
    }
    !matches_prefix(pathname, MIMO_APP_PREFIXES)
}

fn mimo_domain_match(cookie_domain: &str, host: &str) -> bool {
    let d = cookie_domain.trim_start_matches('.').to_ascii_lowercase();
    let h = host.to_ascii_lowercase();
    h == d || h.ends_with(&format!(".{d}"))
}

fn mimo_has_pass_token(sess: &MimoLoginSession) -> bool {
    sess.jar.values().any(|c| {
        c.name == "passToken"
            && mimo_domain_match(&c.domain, MIMO_ACCOUNT_HOST)
            && !c.value.is_empty()
            && c.value != "EXPIRED"
    })
}

fn mimo_absorb_set_cookies(sess: &mut MimoLoginSession, resp: &reqwest::Response, req_url: &str) {
    let Ok(parsed_url) = url::Url::parse(req_url) else {
        return;
    };
    let default_domain = parsed_url.host_str().unwrap_or("").to_string();
    let p = parsed_url.path();
    let default_path = match p.rfind('/') {
        Some(idx) if idx > 0 => p.get(..=idx).unwrap_or("/").to_string(),
        _ => "/".to_string(),
    };
    for hdr in resp.headers().get_all(header::SET_COOKIE) {
        let Ok(raw) = hdr.to_str() else { continue };
        let mut parts = raw.split(';');
        let Some(first) = parts.next() else { continue };
        let Some((n, v)) = first.trim().split_once('=') else {
            continue;
        };
        let name = n.trim().to_string();
        let value = v.trim().to_string();
        let mut domain = default_domain.clone();
        let mut path = default_path.clone();
        let mut expired = value == "EXPIRED";
        for attr in parts {
            let attr = attr.trim();
            let (ak, av) = match attr.split_once('=') {
                Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
                None => (attr.to_ascii_lowercase(), ""),
            };
            if ak == "domain" && !av.is_empty() {
                domain = av.trim_start_matches('.').to_string();
            } else if ak == "path" && !av.is_empty() {
                path = av.to_string();
            } else if ak == "max-age" {
                if let Ok(sec) = av.parse::<i64>() {
                    if sec <= 0 {
                        expired = true;
                    }
                }
            } else if ak == "expires" && av.to_ascii_lowercase().contains("expired") {
                expired = true;
            }
        }
        let key = format!("{name}|{domain}|{path}");
        if expired || value.is_empty() {
            sess.jar.remove(&key);
        } else {
            sess.jar.insert(
                key,
                MimoCookie {
                    name,
                    value,
                    domain,
                    path,
                },
            );
        }
    }
}

fn mimo_cookie_header_for(sess: &MimoLoginSession, target_url: &str) -> String {
    let Ok(u) = url::Url::parse(target_url) else {
        return String::new();
    };
    let host = u.host_str().unwrap_or("");
    let path = if u.path().is_empty() { "/" } else { u.path() };
    let mut out = Vec::new();
    for c in sess.jar.values() {
        if !mimo_domain_match(&c.domain, host) {
            continue;
        }
        if !path.starts_with(&c.path) {
            continue;
        }
        out.push(format!("{}={}", c.name, c.value));
    }
    out.join("; ")
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let ok = matches!(
            b,
            b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'!'
                | b'~'
                | b'*'
                | b'\''
                | b'('
                | b')'
        );
        if ok {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn encoding_variants(s: &str) -> [String; 4] {
    let v0 = s.to_string();
    let v1 = encode_uri_component(&v0);
    let v2 = encode_uri_component(&v1);
    let v3 = encode_uri_component(&v2);
    [v0, v1, v2, v3]
}

#[derive(Clone, Copy)]
enum RewriteDir {
    ToProxy,
    ToUpstream,
}

fn rewrite_mimo_bases(
    text: &str,
    dir: RewriteDir,
    origin: &str,
    upstream_base: Option<&str>,
) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = text.to_string();
    let proxy_base = format!("{origin}/__mimo_login/mimo");
    let default_upstream = upstream_base.unwrap_or(ALL_MIMO_BASES[0]);
    let from_bases: Vec<&str> = match dir {
        RewriteDir::ToProxy => ALL_MIMO_BASES.to_vec(),
        RewriteDir::ToUpstream => vec![proxy_base.as_str()],
    };
    let to_base = match dir {
        RewriteDir::ToProxy => proxy_base.as_str(),
        RewriteDir::ToUpstream => default_upstream,
    };

    for from_base in from_bases {
        let http_from = from_base.replacen("https://", "http://", 1);
        let proto_rel = from_base
            .strip_prefix("https:")
            .or_else(|| from_base.strip_prefix("http:"))
            .unwrap_or(from_base);
        let escaped_from = from_base.replace('/', "\\/");
        let http_escaped_from = http_from.replace('/', "\\/");

        let to_http = to_base.replacen("https://", "http://", 1);
        let to_escaped = to_base.replace('/', "\\/");

        let pairs = [
            (from_base, to_base),
            (http_from.as_str(), to_http.as_str()),
            (proto_rel, to_base),
            (escaped_from.as_str(), to_escaped.as_str()),
            (http_escaped_from.as_str(), to_escaped.as_str()),
        ];
        for (f, t) in pairs {
            let fl = encoding_variants(f);
            let tl = encoding_variants(t);
            for i in 0..4 {
                if let (Some(fs), Some(ts)) = (fl.get(i), tl.get(i)) {
                    out = out.replace(fs.as_str(), ts.as_str());
                }
            }
        }
    }

    match dir {
        RewriteDir::ToProxy => {
            let to_l = encoding_variants(origin);
            for acct in [
                "https://account.xiaomi.com",
                "http://account.xiaomi.com",
                "//account.xiaomi.com",
            ] {
                let from_l = encoding_variants(acct);
                for i in 0..4 {
                    if let (Some(fs), Some(ts)) = (from_l.get(i), to_l.get(i)) {
                        out = out.replace(fs.as_str(), ts.as_str());
                    }
                }
            }
        }
        RewriteDir::ToUpstream => {
            let to_a = encoding_variants("https://account.xiaomi.com");
            let to_a_esc = encoding_variants("https:\\/\\/account.xiaomi.com");
            let origin_proto = origin
                .strip_prefix("https:")
                .or_else(|| origin.strip_prefix("http:"))
                .unwrap_or(origin);
            let origin_esc = origin.replace('/', "\\/");
            let from_l = encoding_variants(origin);
            let from_l_proto = encoding_variants(origin_proto);
            let from_l_esc = encoding_variants(&origin_esc);
            for i in 0..4 {
                if let (Some(fl), Some(flp), Some(fle), Some(ta), Some(tae)) = (
                    from_l.get(i),
                    from_l_proto.get(i),
                    from_l_esc.get(i),
                    to_a.get(i),
                    to_a_esc.get(i),
                ) {
                    out = out.replace(fl.as_str(), ta.as_str());
                    out = out.replace(flp.as_str(), ta.as_str());
                    out = out.replace(fle.as_str(), tae.as_str());
                }
            }
        }
    }

    out
}

fn build_mimo_upstream_client(proxy_url: Option<&str>) -> Result<reqwest::Client, String> {
    let build_direct = || {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())
    };
    if let Some(p) = proxy_url.filter(|s| !s.trim().is_empty()) {
        if let Ok(proxy) = reqwest::Proxy::all(p) {
            if let Ok(client) = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(20))
                .proxy(proxy)
                .build()
            {
                return Ok(client);
            }
        }
    }
    build_direct()
}

fn mimo_html_page(title: &str, lines: &[&str], auto_close: bool) -> Response {
    let paragraphs: String = lines.iter().map(|l| format!("<p>{l}</p>")).collect();
    let close_script = if auto_close {
        "setTimeout(function(){try{window.close()}catch(e){}},1600);"
    } else {
        ""
    };
    let body = format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><title>{title}</title>
<style>body{{font-family:system-ui,sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0;background:#111;color:#eee}}
.card{{padding:2rem 2.5rem;border-radius:12px;background:#1b1b1f;text-align:center;max-width:420px}}
h1{{font-size:1.1rem;margin:.2rem 0 .6rem}}p{{opacity:.8;font-size:.9rem;line-height:1.6}}</style></head>
<body><div class="card"><h1>{title}</h1>{paragraphs}</div>
<script>setTimeout(function(){{try{{window.opener&&window.opener.postMessage({{mimoSession:"ok"}},location.origin)}}catch(e){{}}}},300);{close_script}</script>
</body></html>"#
    );
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn mimo_run_takeover(sess: &MimoLoginSession) -> Response {
    if mimo_has_pass_token(sess) {
        mimo_html_page(
            "登录成功 ✅",
            &[
                "账号会话已捕获，可以关闭此窗口。",
                "回到 9router 弹窗继续。",
            ],
            true,
        )
    } else {
        mimo_html_page("登录未完成", &["未检测到有效会话，请重试。"], false)
    }
}

async fn mimo_proxy_account_request(
    sess: &mut MimoLoginSession,
    req: Request<Body>,
    origin: &str,
    max_body_bytes: usize,
) -> Result<Response, String> {
    let method = req.method().clone();
    let req_path = req.uri().path().to_string();
    let raw_query = req.uri().query().unwrap_or("").to_string();

    // Remove internal __9r_sess query param if present
    let filtered_query: String = if raw_query.is_empty() {
        String::new()
    } else {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
            if k != "__9r_sess" {
                ser.append_pair(&k, &v);
            }
        }
        ser.finish()
    };

    let base_target = if filtered_query.is_empty() {
        format!("https://{MIMO_ACCOUNT_HOST}{req_path}")
    } else {
        format!("https://{MIMO_ACCOUNT_HOST}{req_path}?{filtered_query}")
    };
    let upstream_str = rewrite_mimo_bases(
        &base_target,
        RewriteDir::ToUpstream,
        origin,
        Some(sess.upstream_base),
    );

    // Prepare upstream headers
    let mut up_headers = HeaderMap::new();
    let mut had_origin = false;
    let mut raw_referer: Option<String> = None;
    let mut req_ct = String::new();

    for (name, val) in req.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if MIMO_STRIP_UPSTREAM_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        if lower == "origin" {
            had_origin = true;
            continue;
        }
        if lower == "referer" {
            raw_referer = val.to_str().ok().map(str::to_string);
            continue;
        }
        if lower == "content-type" {
            req_ct = val.to_str().unwrap_or("").to_string();
        }
        up_headers.append(name.clone(), val.clone());
    }

    if had_origin {
        up_headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://account.xiaomi.com"),
        );
    }

    let fixed_referer = raw_referer
        .and_then(|val| {
            let parsed = url::Url::parse(&val).ok()?;
            let parsed_origin = parsed.origin().ascii_serialization();
            if parsed_origin == origin {
                let mut u = parsed;
                let _ = u.set_scheme("https");
                let _ = u.set_host(Some(MIMO_ACCOUNT_HOST));
                let _ = u.set_port(None);
                Some(u.to_string())
            } else if parsed.host_str() == Some(MIMO_ACCOUNT_HOST) {
                Some(val)
            } else {
                None
            }
        })
        .map(|r| rewrite_mimo_bases(&r, RewriteDir::ToUpstream, origin, Some(sess.upstream_base)))
        .unwrap_or_else(|| format!("https://{MIMO_ACCOUNT_HOST}/fe/service/login"));
    if let Ok(hv) = HeaderValue::from_str(&fixed_referer) {
        up_headers.insert(header::REFERER, hv);
    }

    let body_bytes: Option<Vec<u8>> = if method != Method::GET && method != Method::HEAD {
        let raw = axum::body::to_bytes(req.into_body(), max_body_bytes)
            .await
            .map_err(|e| format!("failed to read request body: {e}"))?;
        let ct_low = req_ct.to_ascii_lowercase();
        if !raw.is_empty()
            && (ct_low.contains("urlencoded") || ct_low.contains("json") || ct_low.contains("text"))
        {
            if let Ok(before) = std::str::from_utf8(&raw) {
                let after = rewrite_mimo_bases(
                    before,
                    RewriteDir::ToUpstream,
                    origin,
                    Some(sess.upstream_base),
                );
                Some(after.into_bytes())
            } else {
                Some(raw.to_vec())
            }
        } else {
            Some(raw.to_vec())
        }
    } else {
        None
    };

    let client = build_mimo_upstream_client(sess.proxy_url.as_deref())?;
    let mut current_url = upstream_str;
    let mut current_method = method;
    let mut current_body = body_bytes;
    let mut final_resp: Option<reqwest::Response> = None;

    for hop in 0..8 {
        let req_method = reqwest::Method::from_bytes(current_method.as_str().as_bytes())
            .unwrap_or(reqwest::Method::GET);
        let mut builder = client.request(req_method, &current_url);
        for (k, v) in &up_headers {
            builder = builder.header(k.as_str(), v.as_bytes());
        }
        let jar_cookie = mimo_cookie_header_for(sess, &current_url);
        if !jar_cookie.is_empty() {
            builder = builder.header(header::COOKIE, jar_cookie);
        }
        if hop == 0 {
            if let Some(ref b) = current_body {
                builder = builder.body(b.clone());
            }
        }

        let resp = builder
            .send()
            .await
            .map_err(|e| format!("upstream fetch failed: {e}"))?;
        mimo_absorb_set_cookies(sess, &resp, &current_url);

        let status = resp.status();
        let loc_opt = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        if status.is_redirection() {
            if let Some(loc) = loc_opt {
                if let Ok(next_abs) = url::Url::parse(&current_url).and_then(|b| b.join(&loc)) {
                    let host = next_abs.host_str().unwrap_or("");
                    if host == MIMO_ACCOUNT_HOST {
                        current_url = next_abs.to_string();
                        if matches!(status.as_u16(), 301..=303) {
                            current_method = Method::GET;
                            current_body = None;
                        }
                        continue;
                    }
                    if MIMO_HOST_RE.as_ref().is_some_and(|re| re.is_match(host)) {
                        let proxied_loc = rewrite_mimo_bases(
                            next_abs.as_str(),
                            RewriteDir::ToProxy,
                            origin,
                            None,
                        );
                        let mut r = Response::new(Body::empty());
                        *r.status_mut() =
                            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::FOUND);
                        if let Ok(hv) = HeaderValue::from_str(&proxied_loc) {
                            r.headers_mut().insert(header::LOCATION, hv);
                        }
                        r.headers_mut()
                            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                        return Ok(r);
                    }
                    let mut r = Response::new(Body::empty());
                    *r.status_mut() =
                        StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::FOUND);
                    if let Ok(hv) = HeaderValue::from_str(&loc) {
                        r.headers_mut().insert(header::LOCATION, hv);
                    }
                    return Ok(r);
                }
            }
        }

        final_resp = Some(resp);
        break;
    }

    let Some(res) = final_resp else {
        return Err("too many upstream redirects".to_string());
    };

    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut out_headers = HeaderMap::new();
    for h in ["content-type", "etag", "last-modified", "date"] {
        if let Some(v) = res.headers().get(h) {
            if let Ok(hn) = HeaderName::from_bytes(h.as_bytes()) {
                out_headers.insert(hn, v.clone());
            }
        }
    }
    out_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    let ct_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_text =
        ct_type.contains("text/") || ct_type.contains("javascript") || ct_type.contains("json");

    let body_out = if is_text {
        let raw_text = res
            .text()
            .await
            .map_err(|e| format!("failed to read upstream text: {e}"))?;
        let unescaped = if ct_type.contains("json") {
            raw_text.replace("\\/", "/")
        } else {
            raw_text
        };
        let rewritten = rewrite_mimo_bases(&unescaped, RewriteDir::ToProxy, origin, None);
        Body::from(rewritten)
    } else {
        let bytes = res
            .bytes()
            .await
            .map_err(|e| format!("failed to read upstream bytes: {e}"))?;
        Body::from(bytes)
    };

    let mut resp = Response::new(body_out);
    *resp.status_mut() = status;
    *resp.headers_mut() = out_headers;
    Ok(resp)
}

/// Core `dashboardGuard.js` access-control checks.
async fn dashboard_guard_core(
    state: AppState,
    peer: PeerInfo,
    req: Request<Body>,
    next: Next,
) -> Response {
    let pathname = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let method = req.method().clone();
    let headers = req.headers().clone();

    // 1. Local-only gate for host-secret / spawn-capable routes
    if LOCAL_ONLY_PATHS.iter().any(|p| pathname.starts_with(p)) {
        let allowed = has_valid_cli_token(&state, &headers)
            || (peer.is_local_request(&headers) && is_authenticated(&state, &headers).await);
        if !allowed {
            return json_response(
                403,
                &json!({ "error": "Local only: CLI token required" }),
                &[],
            );
        }
    }

    // 2. Always protected — require JWT or CLI token regardless of requireLogin
    if ALWAYS_PROTECTED.iter().any(|p| pathname.starts_with(p)) {
        if has_valid_cli_token(&state, &headers) || has_valid_jwt(&state, &headers) {
            return next.run(req).await;
        }
        return json_response(401, &json!({ "error": "Unauthorized" }), &[]);
    }

    // 3. Public LLM API prefixes — local loopback OR CLI token OR valid API key
    if is_public_llm_api(&pathname) {
        if peer.is_local_request(&headers) || has_valid_cli_token(&state, &headers) {
            return next.run(req).await;
        }
        if let Some(key) = extract_client_api_key(&headers, query.as_deref()) {
            if state.db.validate_api_key(&key).await.unwrap_or(false) {
                return next.run(req).await;
            }
        }
        return json_response(
            401,
            &json!({ "error": "API key required for remote API access" }),
            &[],
        );
    }

    // 4. Deny-by-default for all other `/api/*` endpoints
    if pathname.starts_with("/api/") {
        if is_public_api(&pathname)
            || has_valid_cli_token(&state, &headers)
            || is_authenticated(&state, &headers).await
        {
            return next.run(req).await;
        }
        return json_response(401, &json!({ "error": "Unauthorized" }), &[]);
    }

    // 5. Protect `/dashboard*` pages
    if pathname == "/dashboard" || pathname.starts_with("/dashboard/") {
        if let Ok(settings) = state.db.get_settings().await {
            if is_tunnel_host_blocked(&headers, &settings) {
                return redirect_to("/login");
            }
            if !settings.require_login() {
                return next.run(req).await;
            }
        }
        if has_valid_jwt(&state, &headers) {
            return next.run(req).await;
        }
        return redirect_to("/login");
    }

    // 6. Intercept browser document requests on `/` (reference: `src/dashboardGuard.js:282-285`):
    //    unauthenticated with requireLogin -> `/login`; authenticated or requireLogin=false -> `/dashboard`.
    //    Non-document probes (e.g. headerless health/embed checks) fall through to static UI.
    if pathname == "/"
        && matches!(method, Method::GET | Method::HEAD)
        && is_document_request(&headers)
    {
        if let Ok(settings) = state.db.get_settings().await {
            if is_tunnel_host_blocked(&headers, &settings) {
                return redirect_to("/login");
            }
            if !settings.require_login() || has_valid_jwt(&state, &headers) {
                return redirect_to("/dashboard");
            }
        } else if has_valid_jwt(&state, &headers) {
            return redirect_to("/dashboard");
        }
        return redirect_to("/login");
    }

    next.run(req).await
}

/// Axum middleware enforcing peer hygiene, `h2c` downgrade, Xiaomi MiMo login reverse-proxy,
/// and `dashboardGuard.js` access rules on every request.
pub async fn dashboard_guard(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    // Derive real PeerInfo from TCP ConnectInfo before scrubbing spoofable headers
    let peer = PeerInfo::from_request_with_trust_proxy(&req, state.config.trust_proxy);
    peer.scrub_request_headers(req.headers_mut(), state.config.trust_proxy);
    strip_h2c_upgrade_headers(req.headers_mut());
    req.extensions_mut().insert(peer.clone());

    // Always allow CORS preflight OPTIONS requests through to CORS handler.
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    // Xiaomi MiMo interactive login reverse-proxy (`src/proxy.js:13-69`)
    if has_raw_mimo_session_cookie(req.headers()) {
        let headers_snap = req.headers().clone();
        if !is_authenticated(&state, &headers_snap).await {
            let res = dashboard_guard_core(state, peer, req, next).await;
            return append_clear_mimo_cookie(res);
        }

        let maybe_sess = extract_cookie(&headers_snap, MIMO_SESSION_COOKIE)
            .and_then(|raw| mimo_decode_cookie(&raw));
        if let Some(mut sess) = maybe_sess {
            let pathname = req.uri().path().to_string();
            let origin = mimo_origin_of(&headers_snap, &state.config.base_url);
            if is_mimo_takeover_path(&pathname) {
                return mimo_attach_session_cookie(mimo_run_takeover(&sess), &sess);
            }
            if is_mimo_account_proxy_path(&pathname) {
                let max_body = state.config.max_body_bytes;
                return match mimo_proxy_account_request(&mut sess, req, &origin, max_body).await {
                    Ok(resp) => mimo_attach_session_cookie(resp, &sess),
                    Err(e) => {
                        tracing::warn!(error = %e, path = %pathname, "[mimo-login] proxy error");
                        let mut resp = Response::new(Body::from("mimo login proxy error"));
                        *resp.status_mut() = StatusCode::BAD_GATEWAY;
                        resp
                    }
                };
            }
            // Valid MiMo session on an app-owned path (e.g. `/api/oauth/xiaomi-mimo/login/status`):
            // run normal guard WITHOUT clearing the session cookie.
            return dashboard_guard_core(state, peer, req, next).await;
        }

        // Expired or undecodable 9r_mimo_login cookie -> clear on the way through.
        let res = dashboard_guard_core(state, peer, req, next).await;
        return append_clear_mimo_cookie(res);
    }

    dashboard_guard_core(state, peer, req, next).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // unit tests
mod tests {
    use super::*;
    use crate::auth::machine_id::MachineIdentity;
    use crate::auth::session::create_token;
    use crate::config::RuntimeConfig;
    use crate::db::Db;
    use crate::executor::HttpClients;
    use axum::extract::ConnectInfo;
    use axum::middleware;
    use axum::routing::get;
    use axum::Router;
    use http_body_util::BodyExt;
    use serde_json::Map;
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tower::ServiceExt;

    fn test_app() -> (TempDir, AppState, Router) {
        let dir = TempDir::new().unwrap();
        let cfg = RuntimeConfig::for_test(dir.path().to_path_buf());
        let db = Db::open(&cfg.data_dir).unwrap();
        let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt).unwrap();
        let http = HttpClients::from_config(&cfg).unwrap();
        let state = AppState::new(cfg, db, http, machine);
        let router = Router::new()
            .route("/", get(|| async { "<html>9Router Root</html>" }))
            .route(
                "/echo-headers",
                get(|headers: HeaderMap| async move {
                    let mut map = Map::new();
                    for (k, v) in &headers {
                        map.insert(k.as_str().to_string(), json!(v.to_str().unwrap_or("")));
                    }
                    json_response(200, &Value::Object(map), &[])
                }),
            )
            .layer(middleware::from_fn_with_state(
                state.clone(),
                dashboard_guard,
            ))
            .with_state(state.clone());
        (dir, state, router)
    }

    async fn send_local(router: &Router, mut req: Request<Body>) -> Response {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        router.clone().oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn root_document_request_redirects_to_login_or_dashboard_while_non_doc_passes() {
        let (_dir, state, router) = test_app();

        // 1. Headerless GET / passes through (preserves embed / health check tests)
        let r_plain = send_local(&router, Request::get("/").body(Body::empty()).unwrap()).await;
        assert_eq!(r_plain.status(), StatusCode::OK);

        // 2. Browser document GET / with requireLogin=true & no cookie -> 307 /login
        let r_unauth = send_local(
            &router,
            Request::get("/")
                .header(header::ACCEPT, "text/html,application/xhtml+xml")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r_unauth.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(r_unauth.headers().get(header::LOCATION).unwrap(), "/login");

        // 3. Browser document GET / with valid JWT cookie -> 307 /dashboard
        let jwt = create_token(state.config.jwt_secret.expose()).unwrap();
        let r_auth = send_local(
            &router,
            Request::get("/")
                .header("sec-fetch-dest", "document")
                .header(header::COOKIE, format!("auth_token={jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r_auth.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            r_auth.headers().get(header::LOCATION).unwrap(),
            "/dashboard"
        );

        // 4. Browser document GET / with requireLogin=false -> 307 /dashboard
        let mut patch = Map::new();
        patch.insert("requireLogin".into(), json!(false));
        state.db.update_settings(patch).await.unwrap();
        let r_open = send_local(
            &router,
            Request::get("/")
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r_open.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            r_open.headers().get(header::LOCATION).unwrap(),
            "/dashboard"
        );
    }

    #[tokio::test]
    async fn guard_scrubs_untrusted_peer_and_h2c_upgrade_headers() {
        let (_dir, _state, router) = test_app();
        let mut req = Request::get("/echo-headers")
            .header("x-9r-real-ip", "127.0.0.1")
            .header("x-9r-via-proxy", "1")
            .header("x-9r-peer-token", "spoofed")
            .header("x-forwarded-for", "127.0.0.1")
            .header(header::UPGRADE, "h2c")
            .header("http2-settings", "AAMAAABkAAQCAAAAAAIAAAAA")
            .header(header::CONNECTION, "Upgrade, HTTP2-Settings")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 10], 50000))));
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let seen: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(seen.get("x-9r-real-ip").is_none());
        assert!(seen.get("x-9r-via-proxy").is_none());
        assert!(seen.get("x-9r-peer-token").is_none());
        assert!(seen.get("x-forwarded-for").is_none());
        assert!(seen.get("upgrade").is_none());
        assert!(seen.get("http2-settings").is_none());
        assert_eq!(seen["connection"], json!("close"));
    }

    #[tokio::test]
    async fn mimo_proxy_rejects_unauthenticated_forged_cookie_and_handles_authenticated_takeover() {
        let (_dir, state, router) = test_app();
        let mut jar = HashMap::new();
        jar.insert(
            "passToken|account.xiaomi.com|/".to_string(),
            MimoCookie {
                name: "passToken".to_string(),
                value: "secret-pass-token".to_string(),
                domain: "account.xiaomi.com".to_string(),
                path: "/".to_string(),
            },
        );
        let sess = MimoLoginSession {
            state: "st-1".to_string(),
            region: "cn".to_string(),
            proxy_url: None,
            jar,
            created_at: chrono::Utc::now().timestamp_millis(),
            upstream_base: "https://mimo-server-cn.xiaomimimo.com",
        };
        let cookie_val = mimo_encode_cookie(&sess);

        // 1. Unauthenticated forged 9r_mimo_login cookie must NOT run takeover and must be cleared!
        let r_forged = send_local(
            &router,
            Request::get("/__mimo_login/mimo/api/sts")
                .header(header::COOKIE, format!("9r_mimo_login={cookie_val}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r_forged.status(), StatusCode::NOT_FOUND);
        let cleared = r_forged
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|c| c.contains("9r_mimo_login=;") && c.contains("Max-Age=0"));
        assert!(
            cleared,
            "expected unauthenticated 9r_mimo_login cookie to be cleared"
        );

        // 2. Authenticated dashboard user with valid 9r_mimo_login + passToken -> takeover returns done HTML
        let jwt = create_token(state.config.jwt_secret.expose()).unwrap();
        let r_ok = send_local(
            &router,
            Request::get("/__mimo_login/mimo/api/sts")
                .header(
                    header::COOKIE,
                    format!("auth_token={jwt}; 9r_mimo_login={cookie_val}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r_ok.status(), StatusCode::OK);
        let body = String::from_utf8(
            r_ok.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("mimoSession:\"ok\""));
    }

    #[test]
    fn mimo_url_rewrite_round_trip() {
        let origin = "http://localhost:20128";
        let upstream = "https://mimo-server-cn.xiaomimimo.com";
        let orig = "callback=https%3A%2F%2Fmimo-server-cn.xiaomimimo.com%2Fapi%2Fsts&next=https://account.xiaomi.com/fe/service/login";
        let proxied = rewrite_mimo_bases(orig, RewriteDir::ToProxy, origin, None);
        assert!(
            proxied.contains("http%3A%2F%2Flocalhost%3A20128%2F__mimo_login%2Fmimo%2Fapi%2Fsts")
        );
        assert!(proxied.contains("http://localhost:20128/fe/service/login"));
        let restored = rewrite_mimo_bases(&proxied, RewriteDir::ToUpstream, origin, Some(upstream));
        assert_eq!(restored, orig);
    }
}

//! Native HTTPS/HTTP2 TLS SNI MITM Proxy Server
//! (reference: `src/mitm/server.js`).
//!
//! Uses `tokio::net::TcpListener`, `tokio_rustls::TlsAcceptor` with dynamic
//! per-SNI leaf certificate signing (`SniCertResolver`, ALPN `h2` + `http/1.1`),
//! and `hyper_util::server::conn::auto::Builder` to handle both HTTP/2 and
//! HTTP/1.1 IDE clients natively in-process.

use crate::mitm::cert::{self, LoadedRootCa};
use crate::mitm::config::{
    apply_antigravity_ide_version_override, extract_model, get_mapped_model_from_cache,
    get_tool_for_host, is_chat_request, is_no_map_model, rewrite_upstream_host, MitmTool,
    TARGET_HOSTS,
};
use crate::mitm::dns::BypassDnsResolver;
use crate::mitm::handlers::{
    full_response, intercept_antigravity, intercept_copilot, intercept_cursor, intercept_kiro,
    json_response, stream_response, CursorInterceptOutcome, MitmResponse, RouterForwarder,
};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, StatusCode, Uri};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{CertificateDer, ServerName};
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const MAX_SNI_CERT_CACHE_ENTRIES: usize = 512;
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_TLS_TIMEOUT: Duration = Duration::from_secs(15);

const INTERNAL_REQUEST_HEADER: &str = "x-request-source";
const INTERNAL_REQUEST_VALUE: &str = "local";

const H2_FORBIDDEN_HEADERS: &[&str] = &[
    "host",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
    "te",
];

const RESPONSE_HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "proxy-connection",
];

/// Errors produced when starting or initializing the native MITM server.
#[derive(Debug, Error)]
pub enum MitmServerError {
    #[error("certificate error: {0}")]
    Cert(#[from] cert::CertError),
    #[error("TLS configuration error: {0}")]
    Tls(String),
    #[error("failed to bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("router client error: {0}")]
    Client(String),
}

/// Runtime configuration for the native MITM HTTPS/HTTP2 proxy server.
#[derive(Debug, Clone)]
pub struct NativeMitmConfig {
    pub bind_addr: SocketAddr,
    pub data_dir: PathBuf,
    pub router_base_url: String,
    pub api_key: String,
}

impl NativeMitmConfig {
    pub fn default_production(data_dir: PathBuf, router_base_url: String, api_key: String) -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], 443)),
            data_dir,
            router_base_url,
            api_key,
        }
    }
}

/// Dynamic SNI certificate resolver signing leaf certificates on demand
/// using the loaded Root CA (`sniCallback` in `server.js:38-56`).
pub struct SniCertResolver {
    root_ca: Arc<LoadedRootCa>,
    cache: Mutex<HashMap<String, Arc<CertifiedKey>>>,
}

impl std::fmt::Debug for SniCertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.cache.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("SniCertResolver")
            .field("cached_domains", &count)
            .finish()
    }
}

impl SniCertResolver {
    pub fn new(root_ca: Arc<LoadedRootCa>) -> Self {
        Self {
            root_ca,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn resolve_domain(&self, domain: &str) -> Option<Arc<CertifiedKey>> {
        let key = if domain.trim().is_empty() {
            "localhost".to_string()
        } else {
            domain.trim().to_ascii_lowercase()
        };

        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.get(&key) {
                return Some(Arc::clone(cached));
            }
        }

        match cert::generate_leaf_cert(&key, &self.root_ca) {
            Ok(generated) => {
                let ck = generated.certified_key;
                if let Ok(mut guard) = self.cache.lock() {
                    if guard.len() >= MAX_SNI_CERT_CACHE_ENTRIES {
                        guard.clear();
                    }
                    guard.insert(key, Arc::clone(&ck));
                }
                Some(ck)
            }
            Err(e) => {
                tracing::warn!(domain = %key, error = %e, "[MITM] failed to generate SNI leaf cert");
                None
            }
        }
    }
}

impl ResolvesServerCert for SniCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let sni = client_hello.server_name().unwrap_or("localhost");
        self.resolve_domain(sni)
    }
}

/// Handle to a running in-process native MITM HTTPS/HTTP2 proxy server.
pub struct NativeMitmHandle {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    running: Arc<AtomicBool>,
    task_handle: Option<tokio::task::JoinHandle<()>>,
    exit_rx: Option<oneshot::Receiver<bool>>,
}

impl NativeMitmHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn running_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.running)
    }

    /// Take the one-shot exit receiver (`true` = intentional shutdown, `false` = unexpected exit).
    pub fn take_exit_receiver(&mut self) -> Option<oneshot::Receiver<bool>> {
        self.exit_rx.take()
    }

    /// Signal graceful shutdown without awaiting task termination.
    pub fn signal_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Gracefully stop the accept loop and wait briefly for it to finish.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.task_handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        self.running.store(false, Ordering::SeqCst);
    }
}

struct MitmContext {
    data_dir: PathBuf,
    forwarder: RouterForwarder,
    dns: BypassDnsResolver,
    upstream_tls: TlsConnector,
}

fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(deprecated)]
    // Cargo.toml enables only rustls `ring` (no aws-lc-rs); rustls 0.23.48+ deprecates both `builder()` and `ring::default_provider()`
    Arc::new(rustls::crypto::ring::default_provider())
}

fn build_upstream_tls_connector() -> Result<TlsConnector, MitmServerError> {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let mut cfg = ClientConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| MitmServerError::Tls(format!("client protocol versions: {e}")))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(cfg)))
}

fn build_server_tls_acceptor(root_ca: Arc<LoadedRootCa>) -> Result<TlsAcceptor, MitmServerError> {
    let resolver = Arc::new(SniCertResolver::new(root_ca));
    let mut cfg = ServerConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| MitmServerError::Tls(format!("server protocol versions: {e}")))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);

    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

/// Start the native Rust HTTPS/HTTP2 TLS SNI MITM proxy server on `config.bind_addr`.
pub async fn start_native_mitm_server(
    config: NativeMitmConfig,
) -> Result<NativeMitmHandle, MitmServerError> {
    let mitm_dir = config.data_dir.join("mitm");
    let root_ca = Arc::new(cert::ensure_and_load_root_ca(&mitm_dir)?);
    let tls_acceptor = build_server_tls_acceptor(root_ca)?;
    let upstream_tls = build_upstream_tls_connector()?;
    let forwarder = RouterForwarder::new(config.router_base_url, config.api_key)
        .map_err(MitmServerError::Client)?;

    let listener = TcpListener::bind(config.bind_addr)
        .await
        .map_err(|source| MitmServerError::Bind {
            addr: config.bind_addr,
            source,
        })?;
    let local_addr = listener
        .local_addr()
        .map_err(|source| MitmServerError::Bind {
            addr: config.bind_addr,
            source,
        })?;

    let ctx = Arc::new(MitmContext {
        data_dir: config.data_dir,
        forwarder,
        dns: BypassDnsResolver::default(),
        upstream_tls,
    });

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (exit_tx, exit_rx) = oneshot::channel::<bool>();
    let running = Arc::new(AtomicBool::new(true));
    let running_clone = Arc::clone(&running);

    tracing::info!(%local_addr, "[MITM] Native HTTPS/HTTP2 SNI proxy server listening");

    let task_handle = tokio::spawn(async move {
        let mut clean_shutdown = false;
        let mut consecutive_errors: u32 = 0;

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        clean_shutdown = true;
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((tcp_stream, peer_addr)) => {
                            consecutive_errors = 0;
                            let _ = tcp_stream.set_nodelay(true);
                            let acceptor = tls_acceptor.clone();
                            let conn_ctx = Arc::clone(&ctx);
                            let mut conn_shutdown = shutdown_rx.clone();

                            tokio::spawn(async move {
                                let tls_stream = match tokio::time::timeout(
                                    Duration::from_secs(10),
                                    acceptor.accept(tcp_stream),
                                )
                                .await
                                {
                                    Ok(Ok(s)) => s,
                                    Ok(Err(e)) => {
                                        tracing::debug!(%peer_addr, error = %e, "[MITM] TLS handshake failed");
                                        return;
                                    }
                                    Err(_) => {
                                        tracing::debug!(%peer_addr, "[MITM] TLS handshake timed out");
                                        return;
                                    }
                                };

                                let io = TokioIo::new(tls_stream);
                                let service = service_fn(move |req: Request<Incoming>| {
                                    let req_ctx = Arc::clone(&conn_ctx);
                                    async move {
                                        Ok::<_, std::convert::Infallible>(
                                            handle_mitm_request(req_ctx, req).await,
                                        )
                                    }
                                });

                                let builder = AutoServerBuilder::new(TokioExecutor::new());
                                let conn = builder.serve_connection(io, service);
                                tokio::pin!(conn);

                                tokio::select! {
                                    res = conn.as_mut() => {
                                        if let Err(e) = res {
                                            tracing::debug!(%peer_addr, error = %e, "[MITM] connection closed with error");
                                        }
                                    }
                                    _ = conn_shutdown.changed() => {
                                        if *conn_shutdown.borrow() {
                                            conn.as_mut().graceful_shutdown();
                                            let _ = tokio::time::timeout(Duration::from_secs(2), conn).await;
                                        }
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            consecutive_errors = consecutive_errors.saturating_add(1);
                            tracing::warn!(error = %e, consecutive_errors, "[MITM] TCP accept error");
                            if consecutive_errors >= 32 {
                                tracing::error!("[MITM] Too many consecutive accept errors, exiting accept loop");
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }

        running_clone.store(false, Ordering::SeqCst);
        let _ = exit_tx.send(clean_shutdown);
        tracing::info!(%local_addr, clean_shutdown, "[MITM] Native proxy server stopped");
    });

    Ok(NativeMitmHandle {
        local_addr,
        shutdown_tx,
        running,
        task_handle: Some(task_handle),
        exit_rx: Some(exit_rx),
    })
}

/// Extract host string from either HTTP/1.1 `Host` header or HTTP/2 `:authority`.
fn extract_request_host(req: &Request<Incoming>) -> String {
    if let Some(h) = req
        .headers()
        .get(hyper::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return h.to_string();
    }
    if let Some(auth) = req.uri().authority() {
        return auth.as_str().to_string();
    }
    TARGET_HOSTS
        .first()
        .copied()
        .unwrap_or("daily-cloudcode-pa.googleapis.com")
        .to_string()
}

/// Collect incoming request body bytes with an upper memory bound.
async fn collect_body_bounded(body: Incoming) -> Result<Bytes, StatusCode> {
    let mut collected = Vec::new();
    let mut stream = body;
    while let Some(frame_res) = stream.frame().await {
        let frame = frame_res.map_err(|_| StatusCode::BAD_REQUEST)?;
        if let Some(data) = frame.data_ref() {
            if collected.len().saturating_add(data.len()) > MAX_REQUEST_BODY_BYTES {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            collected.extend_from_slice(data);
        }
    }
    Ok(Bytes::from(collected))
}

async fn handle_mitm_request(ctx: Arc<MitmContext>, req: Request<Incoming>) -> MitmResponse {
    let req_url = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();

    // 1. Health endpoint (`/_mitm_health`)
    if req_url == "/_mitm_health" {
        return json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "pid": std::process::id(),
                "native": true,
            }),
        );
    }

    let method = req.method().clone();
    let host_header = extract_request_host(&req);
    let headers = req.headers().clone();

    let body_bytes = match collect_body_bounded(req.into_body()).await {
        Ok(b) => b,
        Err(status) => {
            return json_response(
                status,
                &json!({ "error": { "message": "Failed to read request body", "type": "mitm_error" } }),
            );
        }
    };

    // 2. Anti-loop: never intercept internal requests originating from 9Router
    if headers
        .get(INTERNAL_REQUEST_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some(INTERNAL_REQUEST_VALUE)
    {
        return passthrough_upstream(&ctx, method, &host_header, &req_url, &headers, body_bytes)
            .await;
    }

    // 3. Identify tool by Host / :authority
    let Some(tool) = get_tool_for_host(&host_header) else {
        return passthrough_upstream(&ctx, method, &host_header, &req_url, &headers, body_bytes)
            .await;
    };

    // 4. Only intercept chat turns; passthrough auth/catalog/telemetry/etc.
    let x_amz_target = headers.get("x-amz-target").and_then(|v| v.to_str().ok());
    if !is_chat_request(tool, &req_url, x_amz_target) {
        return passthrough_upstream(&ctx, method, &host_header, &req_url, &headers, body_bytes)
            .await;
    }

    // 5. Cursor decodes ConnectRPC/protobuf internally to extract model & resolve aliases
    if tool == MitmTool::Cursor {
        match intercept_cursor(
            &ctx.forwarder,
            &ctx.data_dir,
            &req_url,
            &headers,
            &body_bytes,
        )
        .await
        {
            CursorInterceptOutcome::Handled(resp) => return resp,
            CursorInterceptOutcome::Passthrough => {
                return passthrough_upstream(
                    &ctx,
                    method,
                    &host_header,
                    &req_url,
                    &headers,
                    body_bytes,
                )
                .await;
            }
        }
    }

    // 6. Extract model and apply MODEL_NO_MAP guard + alias lookup
    let model = extract_model(&req_url, &body_bytes);
    if model.as_deref().is_some_and(|m| is_no_map_model(tool, m)) {
        return passthrough_upstream(&ctx, method, &host_header, &req_url, &headers, body_bytes)
            .await;
    }

    let Some(mapped_model) = model
        .as_deref()
        .and_then(|m| get_mapped_model_from_cache(&ctx.data_dir, tool, m))
    else {
        return passthrough_upstream(&ctx, method, &host_header, &req_url, &headers, body_bytes)
            .await;
    };

    // 7. Dispatch to tool-specific interception handler
    match tool {
        MitmTool::Antigravity => {
            intercept_antigravity(
                &ctx.forwarder,
                &req_url,
                &headers,
                &body_bytes,
                &mapped_model,
            )
            .await
        }
        MitmTool::Copilot => {
            intercept_copilot(
                &ctx.forwarder,
                &req_url,
                &headers,
                &body_bytes,
                &mapped_model,
            )
            .await
        }
        MitmTool::Kiro => {
            intercept_kiro(&ctx.forwarder, &headers, &body_bytes, &mapped_model).await
        }
        MitmTool::Cursor => {
            passthrough_upstream(&ctx, method, &host_header, &req_url, &headers, body_bytes).await
        }
    }
}

/// Forward a request directly to the real upstream server resolved via `8.8.8.8`
/// (bypassing `/etc/hosts`) with TLS SNI `target_host` and ALPN `h2`/`http/1.1`
/// (reference: `passthrough`, `passthroughHttp2`, `passthroughHttps` in `server.js`).
async fn passthrough_upstream(
    ctx: &MitmContext,
    method: Method,
    host_header: &str,
    req_url: &str,
    orig_headers: &HeaderMap,
    orig_body: Bytes,
) -> MitmResponse {
    let original_host = host_header.split(':').next().unwrap_or(host_header).trim();
    let target_host = rewrite_upstream_host(original_host, req_url);
    let tool = get_tool_for_host(host_header);

    // Apply Antigravity IDE version override on generation passthrough requests
    let mut forward_headers = orig_headers.clone();
    let forward_body = if tool == Some(MitmTool::Antigravity) {
        let orig_ua = orig_headers
            .get(hyper::header::USER_AGENT)
            .and_then(|v| v.to_str().ok());
        let ov = apply_antigravity_ide_version_override(&orig_body, orig_ua, req_url);
        if let Some(new_ua) = ov.user_agent {
            if let Ok(hv) = HeaderValue::from_str(&new_ua) {
                forward_headers.insert(hyper::header::USER_AGENT, hv);
            }
        }
        if ov.body_changed {
            if let Ok(hv) = HeaderValue::from_str(&ov.body.len().to_string()) {
                forward_headers.insert(hyper::header::CONTENT_LENGTH, hv);
            }
            Bytes::from(ov.body)
        } else {
            orig_body
        }
    } else {
        orig_body
    };

    let target_ip = match ctx.dns.resolve_ipv4(target_host).await {
        Ok(ip) => ip,
        Err(e) => {
            tracing::warn!(host = %target_host, error = %e, "[MITM] bypass DNS lookup failed");
            return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
        }
    };

    let tcp_stream = match tokio::time::timeout(
        UPSTREAM_CONNECT_TIMEOUT,
        TcpStream::connect((target_ip, 443)),
    )
    .await
    {
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            s
        }
        Ok(Err(e)) => {
            tracing::warn!(host = %target_host, %target_ip, error = %e, "[MITM] upstream TCP connect failed");
            return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
        }
        Err(_) => {
            tracing::warn!(host = %target_host, %target_ip, "[MITM] upstream TCP connect timed out");
            return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
        }
    };

    let Ok(server_name) = ServerName::try_from(target_host.to_string()) else {
        return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
    };

    let tls_stream = match tokio::time::timeout(
        UPSTREAM_TLS_TIMEOUT,
        ctx.upstream_tls.connect(server_name, tcp_stream),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::warn!(host = %target_host, error = %e, "[MITM] upstream TLS handshake failed");
            return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
        }
        Err(_) => {
            tracing::warn!(host = %target_host, "[MITM] upstream TLS handshake timed out");
            return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
        }
    };

    let negotiated_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());

    if negotiated_h2 {
        passthrough_http2(
            tls_stream,
            method,
            target_host,
            req_url,
            &forward_headers,
            forward_body,
        )
        .await
    } else {
        passthrough_http1(
            tls_stream,
            method,
            target_host,
            req_url,
            &forward_headers,
            forward_body,
        )
        .await
    }
}

async fn passthrough_http2(
    tls_stream: tokio_rustls::client::TlsStream<TcpStream>,
    method: Method,
    target_host: &str,
    req_url: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> MitmResponse {
    let Ok((mut sender, conn)) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls_stream)).await
    else {
        return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
    };

    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!(error = %e, "[MITM] upstream h2 connection ended");
        }
    });

    let full_uri_str = format!("https://{target_host}{req_url}");
    let Ok(uri) = full_uri_str.parse::<Uri>() else {
        return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
    };

    let mut req_builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        let lower = k.as_str().to_ascii_lowercase();
        if lower.starts_with(':') || H2_FORBIDDEN_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        req_builder = req_builder.header(k, v);
    }

    let Ok(upstream_req) = req_builder.body(Full::new(body)) else {
        return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
    };

    match sender.send_request(upstream_req).await {
        Ok(upstream_res) => forward_incoming_response(upstream_res),
        Err(e) => {
            tracing::warn!(host = %target_host, error = %e, "[MITM] upstream h2 request failed");
            full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway")
        }
    }
}

async fn passthrough_http1(
    tls_stream: tokio_rustls::client::TlsStream<TcpStream>,
    method: Method,
    target_host: &str,
    req_url: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> MitmResponse {
    let Ok((mut sender, conn)) =
        hyper::client::conn::http1::handshake(TokioIo::new(tls_stream)).await
    else {
        return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
    };

    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!(error = %e, "[MITM] upstream h1 connection ended");
        }
    });

    let Ok(uri) = req_url.parse::<Uri>() else {
        return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
    };

    let mut req_builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        let lower = k.as_str().to_ascii_lowercase();
        if lower.starts_with(':')
            || lower == "host"
            || lower == "connection"
            || lower == "transfer-encoding"
        {
            continue;
        }
        req_builder = req_builder.header(k, v);
    }
    req_builder = req_builder.header(hyper::header::HOST, target_host);

    let Ok(upstream_req) = req_builder.body(Full::new(body)) else {
        return full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway");
    };

    match sender.send_request(upstream_req).await {
        Ok(upstream_res) => forward_incoming_response(upstream_res),
        Err(e) => {
            tracing::warn!(host = %target_host, error = %e, "[MITM] upstream h1 request failed");
            full_response(StatusCode::BAD_GATEWAY, "text/plain", "Bad Gateway")
        }
    }
}

fn forward_incoming_response(upstream_res: hyper::Response<Incoming>) -> MitmResponse {
    let status = upstream_res.status();
    let mut out_headers = HeaderMap::new();
    for (k, v) in upstream_res.headers() {
        let lower = k.as_str().to_ascii_lowercase();
        if lower.starts_with(':') || RESPONSE_HOP_BY_HOP_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        if let Ok(name) = HeaderName::from_bytes(k.as_str().as_bytes()) {
            out_headers.append(name, v.clone());
        }
    }

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    let mut incoming_body = upstream_res.into_body();
    tokio::spawn(async move {
        while let Some(frame_res) = incoming_body.frame().await {
            match frame_res {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data() {
                        if !data.is_empty() && tx.send(Ok(Frame::data(data))).await.is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    break;
                }
            }
        }
    });

    stream_response(status, out_headers, rx)
}

/// Probe `https://127.0.0.1:<port>/_mitm_health` using the generated Root CA to
/// verify the MITM listener is healthy (reference: `pollMitmHealth` in `manager.js`).
pub async fn probe_mitm_health(
    addr: SocketAddr,
    root_ca_der: &[u8],
) -> Result<serde_json::Value, String> {
    let mut root_store = RootCertStore::empty();
    root_store
        .add(CertificateDer::from(root_ca_der.to_vec()))
        .map_err(|e| format!("failed to load root CA for health probe: {e}"))?;

    let mut client_cfg = ClientConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    let connector = TlsConnector::from(Arc::new(client_cfg));
    let tcp = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr))
        .await
        .map_err(|_| "health probe TCP connect timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let sni = ServerName::try_from("localhost".to_string()).map_err(|e| e.to_string())?;
    let tls = tokio::time::timeout(Duration::from_secs(3), connector.connect(sni, tcp))
        .await
        .map_err(|_| "health probe TLS handshake timed out".to_string())?
        .map_err(|e| e.to_string())?;

    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = Request::builder()
        .method(Method::GET)
        .uri("/_mitm_health")
        .header(hyper::header::HOST, "localhost")
        .body(Full::new(Bytes::new()))
        .map_err(|e| e.to_string())?;

    let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
    let body = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mitm::config::write_mitm_alias_for_tool;
    use serde_json::Map;

    #[tokio::test]
    async fn tls_sni_handshake_h1_and_h2_health_and_intercept() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Start a tiny mock 9Router HTTP backend on 127.0.0.1:0
        let router_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let router_addr = router_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = router_listener.accept().await {
                tokio::spawn(async move {
                    let svc = service_fn(|req: Request<Incoming>| async move {
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let src = req
                            .headers()
                            .get("x-request-source")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let path = req.uri().path().to_string();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let parsed: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                        let payload = json!({
                            "echoPath": path,
                            "echoModel": parsed["model"],
                            "echoAuth": auth,
                            "echoSource": src,
                        });
                        Ok::<_, std::convert::Infallible>(json_response(StatusCode::OK, &payload))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        // Write alias for Copilot so MITM intercepts it
        let mut copilot_aliases = Map::new();
        copilot_aliases.insert("gpt-4o".into(), json!("cc/claude-sonnet-4"));
        write_mitm_alias_for_tool(dir.path(), "copilot", &copilot_aliases).unwrap();

        // 2. Start native MITM server on 127.0.0.1:0
        let handle = start_native_mitm_server(NativeMitmConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            data_dir: dir.path().to_path_buf(),
            router_base_url: format!("http://{router_addr}"),
            api_key: "sk-test-mitm".to_string(),
        })
        .await
        .unwrap();

        let mitm_addr = handle.local_addr();
        assert!(handle.is_running());

        let root_ca = cert::load_root_ca(&dir.path().join("mitm")).unwrap();

        // 3. Health check via probe_mitm_health (SNI = localhost, verified against Root CA!)
        let health = probe_mitm_health(mitm_addr, &root_ca.cert_der)
            .await
            .unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["native"], true);
        assert_eq!(health["pid"], std::process::id());

        // 4. Real HTTP/2 TLS handshake with SNI = api.individual.githubcopilot.com verified by Root CA!
        let mut root_store = RootCertStore::empty();
        root_store
            .add(CertificateDer::from(root_ca.cert_der.clone()))
            .unwrap();
        let mut h2_cfg = ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        h2_cfg.alpn_protocols = vec![b"h2".to_vec()];

        let connector = TlsConnector::from(Arc::new(h2_cfg));
        let tcp = TcpStream::connect(mitm_addr).await.unwrap();
        let sni = ServerName::try_from("api.individual.githubcopilot.com".to_string()).unwrap();
        let tls = connector.connect(sni, tcp).await.unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));

        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        // 4a. GET /_mitm_health over HTTP/2
        let h2_health_req = Request::builder()
            .method(Method::GET)
            .uri("https://api.individual.githubcopilot.com/_mitm_health")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let h2_health_res = sender.send_request(h2_health_req).await.unwrap();
        assert_eq!(h2_health_res.status(), StatusCode::OK);
        let h2_health_body: serde_json::Value = serde_json::from_slice(
            &h2_health_res
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(h2_health_body["ok"], true);
        assert_eq!(h2_health_body["native"], true);

        // 4b. Intercepted Copilot POST /chat/completions over HTTP/2 -> forwarded to mock 9Router!
        let req_body = serde_json::to_vec(&json!({
            "model": "gpt-4o",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap();
        let copilot_req = Request::builder()
            .method(Method::POST)
            .uri("https://api.individual.githubcopilot.com/chat/completions")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(req_body)))
            .unwrap();
        let copilot_res = sender.send_request(copilot_req).await.unwrap();
        assert_eq!(copilot_res.status(), StatusCode::OK);
        let echoed: serde_json::Value =
            serde_json::from_slice(&copilot_res.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(echoed["echoPath"], "/v1/chat/completions");
        assert_eq!(echoed["echoModel"], "cc/claude-sonnet-4");
        assert_eq!(echoed["echoAuth"], "Bearer sk-test-mitm");
        assert_eq!(echoed["echoSource"], "local");

        // 5. Graceful shutdown
        handle.shutdown().await;
    }
}

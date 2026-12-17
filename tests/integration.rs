//! End-to-end integration test suite with real local mock `axum` upstream servers
//! (Milestone M15: CLI/config, security guard, management API CRUD, routing,
//! multi-account fallback, combo failover, cross-format translation, streaming fidelity,
//! stall timeout, HTML error blocking, embeddings, count_tokens, models & Gemini native).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // integration test suite

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use http_body_util::BodyExt;
use ninerouter::auth::machine_id::{MachineIdentity, CLI_TOKEN_HEADER};
use ninerouter::cli::Cli;
use ninerouter::config::RuntimeConfig;
use ninerouter::db::Db;
use ninerouter::executor::HttpClients;
use ninerouter::server::build_router;
use ninerouter::state::AppState;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

struct TestHarness {
    _dir: TempDir,
    router: Router,
    cli_token: String,
}

impl TestHarness {
    fn new() -> Self {
        Self::with_config(|_| {})
    }

    fn with_config(f: impl FnOnce(&mut RuntimeConfig)) -> Self {
        let dir = TempDir::new().unwrap();
        let mut cfg = RuntimeConfig::for_test(dir.path().to_path_buf());
        f(&mut cfg);
        let db = Db::open(&cfg.data_dir).unwrap();
        let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt).unwrap();
        let cli_token = machine.cli_token();
        let http = HttpClients::from_config(&cfg).unwrap();
        let state = AppState::new(cfg, db, http, machine);
        let router = build_router(state);
        Self {
            _dir: dir,
            router,
            cli_token,
        }
    }

    async fn send(&self, mut req: Request<Body>, peer: SocketAddr) -> axum::response::Response {
        req.extensions_mut().insert(ConnectInfo(peer));
        self.router.clone().oneshot(req).await.unwrap()
    }

    async fn send_local(&self, req: Request<Body>) -> axum::response::Response {
        self.send(req, SocketAddr::from(([127, 0, 0, 1], 40000)))
            .await
    }

    async fn send_remote(&self, req: Request<Body>) -> axum::response::Response {
        self.send(req, SocketAddr::from(([203, 0, 113, 42], 50000)))
            .await
    }

    async fn cli_json(
        &self,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(CLI_TOKEN_HEADER, &self.cli_token)
            .header(header::CONTENT_TYPE, "application/json");
        let req_body = match body {
            Some(v) => Body::from(v.to_string()),
            None => Body::empty(),
        };
        let resp = self.send_local(builder.body(req_body).unwrap()).await;
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    async fn disable_require_api_key(&self) {
        let (st, _) = self
            .cli_json(
                Method::PATCH,
                "/api/settings",
                Some(json!({ "requireApiKey": false })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    async fn register_openai_node(&self, prefix: &str, base_url: &str, api_key: &str) -> String {
        let (st, node) = self
            .cli_json(
                Method::POST,
                "/api/provider-nodes",
                Some(json!({
                    "name": format!("Node {prefix}"),
                    "prefix": prefix,
                    "type": "openai-compatible",
                    "apiType": "chat",
                    "baseUrl": base_url
                })),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "node create failed: {node}");
        let node_id = node["node"]["id"].as_str().unwrap().to_string();

        let (st, conn) = self
            .cli_json(
                Method::POST,
                "/api/providers",
                Some(json!({
                    "provider": node_id,
                    "name": format!("{prefix}-key-1"),
                    "apiKey": api_key
                })),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "conn create failed: {conn}");
        node_id
    }

    async fn register_anthropic_node(&self, prefix: &str, base_url: &str, api_key: &str) -> String {
        let (st, node) = self
            .cli_json(
                Method::POST,
                "/api/provider-nodes",
                Some(json!({
                    "name": format!("Anthropic {prefix}"),
                    "prefix": prefix,
                    "type": "anthropic-compatible",
                    "baseUrl": base_url
                })),
            )
            .await;
        assert_eq!(
            st,
            StatusCode::CREATED,
            "anthropic node create failed: {node}"
        );
        let node_id = node["node"]["id"].as_str().unwrap().to_string();

        let (st, conn) = self
            .cli_json(
                Method::POST,
                "/api/providers",
                Some(json!({
                    "provider": node_id,
                    "name": format!("{prefix}-key-1"),
                    "apiKey": api_key
                })),
            )
            .await;
        assert_eq!(
            st,
            StatusCode::CREATED,
            "anthropic conn create failed: {conn}"
        );
        node_id
    }
}

async fn spawn_mock_server(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

async fn read_text(resp: axum::response::Response) -> (StatusCode, String) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn cli_config_health_version_and_static_ui_fallback() {
    use clap::Parser;

    let static_dir = TempDir::new().unwrap();
    std::fs::write(
        static_dir.path().join("index.html"),
        "<html>SPA ROOT</html>",
    )
    .unwrap();
    std::fs::write(static_dir.path().join("app.js"), "console.log('ok');").unwrap();

    let data_dir = TempDir::new().unwrap();
    let cli = Cli::try_parse_from([
        "ninerouter",
        "--port",
        "29999",
        "--host",
        "127.0.0.1",
        "--data-dir",
        data_dir.path().to_str().unwrap(),
        "--static-dir",
        static_dir.path().to_str().unwrap(),
        "--log-level",
        "debug",
        "--log-json",
    ])
    .unwrap();
    let cfg = RuntimeConfig::from_cli(&cli).unwrap();
    assert_eq!(cfg.port, 29999);
    assert_eq!(cfg.host, "127.0.0.1");
    assert_eq!(cfg.log_level, "debug");
    assert!(cfg.log_json);
    assert!(data_dir.path().join("jwt-secret").exists());

    // Embedded fallback when static_dir is None
    let h_embed = TestHarness::new();
    let (st, health) = read_json(
        h_embed
            .send_local(Request::get("/api/health").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(health, json!({ "ok": true }));

    let (st, init_txt) = read_text(
        h_embed
            .send_local(Request::get("/api/init").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(init_txt, "Initialized");

    let (st, ver) = read_json(
        h_embed
            .send_local(Request::get("/api/version").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ver["currentVersion"], json!(env!("CARGO_PKG_VERSION")));

    let (st, html) = read_text(
        h_embed
            .send_local(Request::get("/").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(html.contains("9Router"));

    // Custom --static-dir + SPA fallback
    let sp = static_dir.path().to_path_buf();
    let h_static = TestHarness::with_config(|c| c.static_dir = Some(sp));
    let (st, js) = read_text(
        h_static
            .send_local(Request::get("/app.js").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(js, "console.log('ok');");

    let (st, spa) = read_text(
        h_static
            .send_local(Request::get("/settings/keys").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(spa, "<html>SPA ROOT</html>");
}

#[tokio::test]
async fn guard_peer_ip_hygiene_login_lockout_and_management_crud() {
    let h = TestHarness::new();

    // 1. Unauthenticated /api/settings rejected with 401
    let (st, body) = read_json(
        h.send_local(Request::get("/api/settings").body(Body::empty()).unwrap())
            .await,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], json!("Unauthorized"));

    // 2. Spoofed X-Forwarded-For from remote peer is ignored -> 401 on /v1/models
    let (st, body) = read_json(
        h.send_remote(
            Request::get("/v1/models")
                .header("x-forwarded-for", "127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(
        body["error"],
        json!("API key required for remote API access")
    );

    // 3. Loopback peer WITH X-Forwarded-For (reverse proxy hop) is NOT treated as local
    let (st, _) = read_json(
        h.send_local(
            Request::get("/v1/models")
                .header("x-forwarded-for", "198.51.100.7")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 4. Cross-origin browser request from loopback loses local privilege
    let (st, _) = read_json(
        h.send_local(
            Request::get("/v1/models")
                .header("origin", "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 5. Remote login with untouched default password ("123456") -> 403 mustChangePassword, no cookie
    let resp = h
        .send_remote(
            Request::post("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"password": "123456"}).to_string()))
                .unwrap(),
        )
        .await;
    assert!(resp.headers().get(header::SET_COOKIE).is_none());
    let (st, body) = read_json(resp).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["mustChangePassword"], json!(true));

    // 6. Progressive login lockout: 4 wrong attempts -> 401, 5th -> 429 + Retry-After
    let attacker = SocketAddr::from(([198, 51, 100, 99], 12345));
    for expected_rem in [4, 3, 2, 1] {
        let (st, body) = read_json(
            h.send(
                Request::post("/api/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({"password": "wrong"}).to_string()))
                    .unwrap(),
                attacker,
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(body["remainingBeforeLock"], json!(expected_rem));
    }
    let resp = h
        .send(
            Request::post("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"password": "wrong"}).to_string()))
                .unwrap(),
            attacker,
        )
        .await;
    assert!(resp.headers().get("retry-after").is_some());
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

    // 7. Local login with default password succeeds and issues JWT auth_token cookie
    let resp = h
        .send_local(
            Request::post("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"password": "123456"}).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("auth_token="));

    // 8. Authenticated /api/auth/status shows authenticated=true
    let (st, auth_st) = read_json(
        h.send_local(
            Request::get("/api/auth/status")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(auth_st["authenticated"], json!(true));

    // 9. Local-only route rejected for remote peer even with valid JWT -> 403
    let (st, body) = read_json(
        h.send_remote(
            Request::get("/api/mcp/status")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], json!("Local only: CLI token required"));

    // 10. Authenticated PATCH /api/settings rotates password and ignores mass-assigned secrets
    let (st, body) = read_json(
        h.send_local(
            Request::builder()
                .method(Method::PATCH)
                .uri("/api/settings")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "password": "INJECTED",
                        "newPassword": "new-strong-password",
                        "currentPassword": "123456"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.get("password").is_none());

    // 11. Full CRUD: API keys, combos, aliases, provider-nodes & providers (secrets redacted!)
    let (st, key_res) = h
        .cli_json(Method::POST, "/api/keys", Some(json!({"name": "prod-key"})))
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let created_key = key_res["key"].as_str().unwrap().to_string();
    let created_key_id = key_res["id"].as_str().unwrap().to_string();
    assert!(created_key.starts_with("sk-"));

    // Remote peer WITH valid API key can access /v1/models
    let (st, _) = read_json(
        h.send_remote(
            Request::get("/v1/models")
                .header(header::AUTHORIZATION, format!("Bearer {created_key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Provider CRUD redacts apiKey and enforces 409 conflict on duplicate name
    let (st, p1) = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({"provider": "openai", "name": "main", "apiKey": "sk-secret-12345"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(p1["connection"].get("apiKey").is_none());
    let conn_id = p1["connection"]["id"].as_str().unwrap().to_string();

    let (st, conflict) = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({"provider": "openai", "name": "main", "apiKey": "sk-other"})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], json!("PROVIDER_NAME_CONFLICT"));

    let (st, _) = h
        .cli_json(Method::DELETE, &format!("/api/providers/{conn_id}"), None)
        .await;
    assert_eq!(st, StatusCode::OK);

    // Combos CRUD + aliases CRUD
    let (st, combo) = h
        .cli_json(
            Method::POST,
            "/api/combos",
            Some(json!({"name": "fast-combo", "models": ["openai/gpt-4o", "openai/gpt-4o-mini"]})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let combo_id = combo["id"].as_str().unwrap().to_string();
    let (st, _) = h
        .cli_json(Method::DELETE, &format!("/api/combos/{combo_id}"), None)
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = h
        .cli_json(
            Method::PUT,
            "/api/models/alias",
            Some(json!({"alias": "fast", "model": "openai/gpt-4o-mini"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, aliases) = h.cli_json(Method::GET, "/api/models/alias", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(aliases["aliases"]["fast"], json!("openai/gpt-4o-mini"));

    let (st, _) = h
        .cli_json(Method::DELETE, &format!("/api/keys/{created_key_id}"), None)
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn openai_chat_nonstream_and_stream_with_rewrites_and_usage() {
    let seen_auth = Arc::new(std::sync::Mutex::new(String::new()));
    let seen_auth_c = Arc::clone(&seen_auth);

    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: Bytes| {
            let seen_auth_c = Arc::clone(&seen_auth_c);
            async move {
                if let Some(a) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
                    *seen_auth_c.lock().unwrap() = a.to_string();
                }
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let stream = parsed.get("stream").and_then(Value::as_bool) != Some(false);
                if stream {
                    let sse = concat!(
                        "data: {\"id\":\"chat\",\"prompt_filter_results\":[],\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chat\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo!\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    axum::response::Response::builder()
                        .status(200)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                } else {
                    let resp = json!({
                        "id": "chatcmpl-mock-1",
                        "object": "chat.completion",
                        "created": 1700000000,
                        "model": parsed["model"],
                        "prompt_filter_results": [],
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "Pong!",
                                "reasoning_content": "thought"
                            },
                            "finish_reason": "stop",
                            "content_filter_results": {}
                        }],
                        "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15}
                    });
                    axum::response::Response::builder()
                        .status(200)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(resp.to_string()))
                        .unwrap()
                }
            }
        }),
    );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::new();
    h.disable_require_api_key().await;
    h.register_openai_node("mocko", &format!("{base}/v1"), "sk-up-123")
        .await;

    // 1. Non-streaming via `/v1/chat/completions`
    let (st, body) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "mocko/test-model",
                        "stream": false,
                        "messages": [{"role": "user", "content": "Ping"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body: {body}");
    assert_eq!(*seen_auth.lock().unwrap(), "Bearer sk-up-123");
    assert_eq!(body["choices"][0]["message"]["content"], json!("Pong!"));
    // reasoning_content stripped when content is non-empty; Azure filters stripped; usage buffered +2000
    assert!(body["choices"][0]["message"]
        .get("reasoning_content")
        .is_none());
    assert!(body.get("prompt_filter_results").is_none());
    assert!(body["choices"][0].get("content_filter_results").is_none());
    assert_eq!(body["usage"]["prompt_tokens"], json!(2012));

    // 2. Streaming via `/v1/v1/chat/completions` rewrite
    let (st, sse_out) = read_text(
        h.send_local(
            Request::post("/v1/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "mocko/test-model",
                        "stream": true,
                        "messages": [{"role": "user", "content": "Say hello"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(sse_out.contains("chatcmpl-"), "id normalized: {sse_out}");
    assert!(!sse_out.contains("prompt_filter_results"), "{sse_out}");
    assert!(
        sse_out.contains("Hel") && sse_out.contains("lo!"),
        "{sse_out}"
    );
    assert!(sse_out.contains("data: [DONE]"), "{sse_out}");

    // 3. Usage persisted in SQLite (`GET /api/usage/history` returns `getUsageStats("all")`)
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (st, hist) = h.cli_json(Method::GET, "/api/usage/history", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        hist["totalRequests"].as_u64().unwrap_or(0) >= 1
            && !hist["recentRequests"].as_array().unwrap().is_empty(),
        "expected usage stats with recentRequests: {hist}"
    );
}

#[tokio::test]
async fn cross_format_translation_claude_and_openai_both_directions() {
    // Upstream 1: OpenAI mock (will receive translated Claude client request)
    let seen_openai_req = Arc::new(std::sync::Mutex::new(Value::Null));
    let seen_o_c = Arc::clone(&seen_openai_req);
    let openai_mock = Router::new().route(
        "/v1/chat/completions",
        post(move |body: Bytes| {
            let seen_o_c = Arc::clone(&seen_o_c);
            async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                *seen_o_c.lock().unwrap() = parsed;
                let sse = concat!(
                    "data: {\"id\":\"chatcmpl-x1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi from OpenAI\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-x1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":4,\"total_tokens\":12}}\n\n",
                    "data: [DONE]\n\n"
                );
                axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }
        }),
    );
    let openai_base = spawn_mock_server(openai_mock).await;

    // Upstream 2: Anthropic Claude mock (will receive translated OpenAI client request)
    let seen_claude_req = Arc::new(std::sync::Mutex::new(Value::Null));
    let seen_c_c = Arc::clone(&seen_claude_req);
    let claude_mock = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, body: Bytes| {
            let seen_c_c = Arc::clone(&seen_c_c);
            async move {
                assert!(headers.get("x-api-key").is_some());
                assert_eq!(
                    headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok()),
                    Some("2023-06-01")
                );
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                *seen_c_c.lock().unwrap() = parsed;
                let resp = json!({
                    "id": "msg_mock_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-mock",
                    "content": [{"type": "text", "text": "Hi from Claude"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 6, "output_tokens": 3}
                });
                axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(resp.to_string()))
                    .unwrap()
            }
        }),
    );
    let claude_base = spawn_mock_server(claude_mock).await;

    let h = TestHarness::new();
    h.disable_require_api_key().await;
    h.register_openai_node("oai", &format!("{openai_base}/v1"), "sk-oai")
        .await;
    h.register_anthropic_node("anth", &format!("{claude_base}/v1"), "sk-anth")
        .await;

    // A: Claude client -> OpenAI upstream (streaming)
    let (st, claude_sse) = read_text(
        h.send_local(
            Request::post("/v1/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "oai/gpt-test",
                        "max_tokens": 256,
                        "stream": true,
                        "system": "Be brief",
                        "messages": [{"role": "user", "content": [{"type": "text", "text": "Hello"}]}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "claude sse: {claude_sse}");
    assert!(claude_sse.contains("event: message_start"), "{claude_sse}");
    assert!(claude_sse.contains("Hi from OpenAI"), "{claude_sse}");
    assert!(claude_sse.contains("event: message_stop"), "{claude_sse}");
    let forwarded_oai = seen_openai_req.lock().unwrap().clone();
    assert_eq!(forwarded_oai["messages"][0]["role"], json!("system"));
    assert_eq!(forwarded_oai["messages"][0]["content"], json!("Be brief"));

    // B: OpenAI client -> Anthropic Claude upstream (non-streaming)
    let (st, openai_json) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "anth/claude-mock",
                        "stream": false,
                        "messages": [
                            {"role": "system", "content": "Sys prompt"},
                            {"role": "user", "content": "Hello Claude"}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "openai json: {openai_json}");
    assert_eq!(
        openai_json["choices"][0]["message"]["content"],
        json!("Hi from Claude")
    );
    assert_eq!(openai_json["choices"][0]["finish_reason"], json!("stop"));
    let forwarded_claude = seen_claude_req.lock().unwrap().clone();
    assert!(forwarded_claude.get("system").is_some());
    assert_eq!(forwarded_claude["messages"][0]["role"], json!("user"));
}

#[tokio::test]
async fn multi_account_fallback_model_lock_isolation_and_503() {
    let calls_k1 = Arc::new(AtomicUsize::new(0));
    let calls_k2 = Arc::new(AtomicUsize::new(0));
    let k1_c = Arc::clone(&calls_k1);
    let k2_c = Arc::clone(&calls_k2);

    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: Bytes| {
            let k1_c = Arc::clone(&k1_c);
            let k2_c = Arc::clone(&k2_c);
            async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let model = parsed["model"].as_str().unwrap_or("");
                if auth == "Bearer key-1" {
                    k1_c.fetch_add(1, Ordering::SeqCst);
                    if model == "limited-m" {
                        return axum::response::Response::builder()
                            .status(429)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(
                                json!({"error": {"message": "Rate limit exceeded"}}).to_string(),
                            ))
                            .unwrap();
                    }
                    // Other model on key-1 succeeds!
                    return axum::response::Response::builder()
                        .status(200)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "id": "chatcmpl-k1",
                                "object": "chat.completion",
                                "created": 1,
                                "model": model,
                                "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-k1"}, "finish_reason": "stop"}]
                            })
                            .to_string(),
                        ))
                        .unwrap();
                }
                k2_c.fetch_add(1, Ordering::SeqCst);
                if model == "both-limited" {
                    return axum::response::Response::builder()
                        .status(429)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({"error": {"message": "Quota exhausted"}}).to_string(),
                        ))
                        .unwrap();
                }
                axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "id": "chatcmpl-k2",
                            "object": "chat.completion",
                            "created": 1,
                            "model": model,
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "from-k2"}, "finish_reason": "stop"}]
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }
        }),
    );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::new();
    h.disable_require_api_key().await;
    let node_id = h
        .register_openai_node("fb", &format!("{base}/v1"), "key-1")
        .await;
    // Add second connection (priority 2)
    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({
                "provider": node_id,
                "name": "fb-key-2",
                "apiKey": "key-2",
                "priority": 2
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // 1. First request on limited-m: key-1 returns 429 -> falls back to key-2!
    let (st, body) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "fb/limited-m", "stream": false, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "fallback failed: {body}");
    assert_eq!(body["choices"][0]["message"]["content"], json!("from-k2"));
    assert_eq!(calls_k1.load(Ordering::SeqCst), 1);
    assert_eq!(calls_k2.load(Ordering::SeqCst), 1);

    // 2. Second request on limited-m skips locked key-1 and goes straight to key-2
    let (st, body) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "fb/limited-m", "stream": false, "messages": [{"role":"user","content":"hi2"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["choices"][0]["message"]["content"], json!("from-k2"));
    assert_eq!(calls_k1.load(Ordering::SeqCst), 1);
    assert_eq!(calls_k2.load(Ordering::SeqCst), 2);

    // 3. Different model ("other-m") is NOT locked on key-1 -> uses key-1!
    let (st, body) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "fb/other-m", "stream": false, "messages": [{"role":"user","content":"hi3"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["choices"][0]["message"]["content"], json!("from-k1"));
    assert_eq!(calls_k1.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn combo_fallback_and_zero_content_failover() {
    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(|body: Bytes| async move {
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let model = parsed["model"].as_str().unwrap_or("");
            match model {
                "fail-m" => axum::response::Response::builder()
                    .status(503)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"error": {"message": "Upstream overloaded"}}).to_string(),
                    ))
                    .unwrap(),
                "empty-m" => axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "id": "chatcmpl-empty",
                            "object": "chat.completion",
                            "created": 1,
                            "model": model,
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": ""}, "finish_reason": null}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
                _ => axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "id": "chatcmpl-ok",
                            "object": "chat.completion",
                            "created": 1,
                            "model": model,
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "combo-winner"}, "finish_reason": "stop"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            }
        }),
    );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::new();
    h.disable_require_api_key().await;
    h.register_openai_node("cmb", &format!("{base}/v1"), "sk-c")
        .await;

    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/combos",
            Some(json!({
                "name": "resilient",
                "models": ["cmb/fail-m", "cmb/empty-m", "cmb/ok-m"]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, body) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "resilient", "stream": false, "messages": [{"role":"user","content":"go"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "combo failed: {body}");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("combo-winner")
    );
}

#[tokio::test]
async fn streaming_html_block_and_stall_timeout_terminal_frame() {
    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(|body: Bytes| async move {
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let model = parsed["model"].as_str().unwrap_or("");
            if model == "html-error" {
                return axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .body(Body::from(
                        "<html><head><title>502 Bad Gateway | Cloudflare</title></head><body>oops</body></html>",
                    ))
                    .unwrap();
            }
            // Hang after sending first SSE chunk so stall timeout fires
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(Bytes::from(
                        "data: {\"id\":\"chatcmpl-stall1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"part1\"}}]}\n\n",
                    )))
                    .await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
            axum::response::Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)))
                .unwrap()
        }),
    );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::with_config(|c| {
        c.stream_stall_timeout = Duration::from_millis(150);
    });
    h.disable_require_api_key().await;
    h.register_openai_node("edge", &format!("{base}/v1"), "sk-e")
        .await;

    // 1. HTML error page masquerading as 200 is converted to sanitized JSON error
    let (st, body) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "edge/html-error", "stream": true, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let msg = body["error"]["message"].as_str().unwrap();
    assert!(msg.contains("502 Bad Gateway | Cloudflare"), "{msg}");
    assert!(!msg.contains('<'));

    // 2. Hanging SSE stream emits terminal error frame + [DONE] after stall timeout
    let (st, sse) = read_text(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "edge/hang-stream", "stream": true, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(sse.contains("part1"), "{sse}");
    assert!(sse.contains("stream stall timeout"), "{sse}");
    assert!(sse.contains("data: [DONE]"), "{sse}");
}

#[tokio::test]
async fn restricted_api_key_enforcement_count_tokens_embeddings_and_gemini_native() {
    let mock_app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|body: Bytes| async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let stream = parsed.get("stream").and_then(Value::as_bool) != Some(false);
                if stream {
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl-g1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"GemStream\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl-g1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    axum::response::Response::builder()
                        .status(200)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                } else {
                    axum::response::Response::builder()
                        .status(200)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "id": "chatcmpl-ok1",
                                "object": "chat.completion",
                                "created": 1,
                                "model": parsed["model"],
                                "choices": [{"index": 0, "message": {"role": "assistant", "content": "Authorized"}, "finish_reason": "stop"}],
                                "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
                            })
                            .to_string(),
                        ))
                        .unwrap()
                }
            }),
        )
        .route(
            "/v1/embeddings",
            post(|body: Bytes| async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "object": "list",
                            "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2, 0.3]}],
                            "model": parsed["model"],
                            "usage": {"prompt_tokens": 5, "total_tokens": 5}
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }),
        );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::new();
    // Keep requireApiKey = true (default!)
    h.register_openai_node("sec", &format!("{base}/v1"), "sk-sec")
        .await;

    // Create custom embedding node
    let (st, enode) = h
        .cli_json(
            Method::POST,
            "/api/provider-nodes",
            Some(json!({
                "name": "Embed Node",
                "prefix": "emb",
                "type": "custom-embedding",
                "baseUrl": format!("{base}/v1")
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let emb_id = enode["node"]["id"].as_str().unwrap().to_string();
    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({"provider": emb_id, "name": "emb-1", "apiKey": "sk-emb"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // Create restricted API key allowing only `sec/allowed` and `emb/e1`
    let (st, kres) = h
        .cli_json(Method::POST, "/api/keys", Some(json!({"name": "scoped"})))
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let key = kres["key"].as_str().unwrap().to_string();
    let key_id = kres["id"].as_str().unwrap().to_string();

    let (st, _) = h
        .cli_json(
            Method::PUT,
            &format!("/api/keys/{key_id}"),
            Some(json!({
                "access": { "restricted": true, "allow": ["sec/allowed", "emb/e1"] }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Missing API key rejected with 401 when requireApiKey=true
    let (st, _) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "sec/allowed", "stream": false, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. Disallowed model rejected with 403
    let (st, denied) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "sec/forbidden", "stream": false, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(denied["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not allowed"));

    // 3. Allowed model succeeds with 200
    let (st, ok) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "sec/allowed", "stream": false, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ok["choices"][0]["message"]["content"], json!("Authorized"));

    // 4. POST /v1/embeddings
    let (st, emb_out) = read_json(
        h.send_local(
            Request::post("/v1/embeddings")
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "emb/e1", "input": "hello world"}).to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "embed failed: {emb_out}");
    assert_eq!(emb_out["data"][0]["embedding"], json!([0.1, 0.2, 0.3]));

    // 5. POST /v1/messages/count_tokens
    let (st, cnt) = read_json(
        h.send_local(
            Request::post("/v1/messages/count_tokens")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"messages": [{"role": "user", "content": "12345678"}]}).to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cnt["input_tokens"], json!(2));

    // 6. Gemini native /v1beta/models/{provider}/{model}:generateContent & :streamGenerateContent
    let (st, gem_json) = read_json(
        h.send_local(
            Request::post("/v1beta/models/sec/allowed:generateContent")
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"contents": [{"role": "user", "parts": [{"text": "Hi Gemini"}]}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "gemini json: {gem_json}");
    assert_eq!(
        gem_json["candidates"][0]["content"]["parts"][0]["text"],
        json!("Authorized")
    );
    assert_eq!(gem_json["candidates"][0]["finishReason"], json!("STOP"));

    let (st, gem_sse) = read_text(
        h.send_local(
            Request::post("/v1beta/models/sec/allowed:streamGenerateContent?alt=sse")
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"contents": [{"role": "user", "parts": [{"text": "Hi stream"}]}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(gem_sse.contains("GemStream"), "{gem_sse}");
    assert!(!gem_sse.contains("[DONE]"), "Gemini SSE has no [DONE]");
}

#[tokio::test]
async fn upstream_502_retry_and_connect_timeout() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);

    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: Bytes| {
            let attempts_c = Arc::clone(&attempts_c);
            async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let model = parsed["model"].as_str().unwrap_or("");
                if model == "slow-headers" {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    return axum::response::Response::builder()
                        .status(200)
                        .body(Body::from("{}"))
                        .unwrap();
                }
                let n = attempts_c.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return axum::response::Response::builder()
                        .status(502)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({"error": {"message": "transient bad gateway"}}).to_string(),
                        ))
                        .unwrap();
                }
                axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "id": "chatcmpl-retry-ok",
                            "object": "chat.completion",
                            "created": 1,
                            "model": model,
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": "recovered-on-retry"}, "finish_reason": "stop"}]
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }
        }),
    );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::with_config(|c| {
        c.fetch_connect_timeout = Duration::from_millis(200);
    });
    h.disable_require_api_key().await;
    h.register_openai_node("rt", &format!("{base}/v1"), "sk-rt")
        .await;

    // 1. First attempt 502 is retried automatically by DefaultExecutor and succeeds on attempt 2
    let (st, body) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "rt/flaky", "stream": false, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "retry failed: {body}");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        json!("recovered-on-retry")
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    // 2. Slow-headers upstream exceeds fetch_connect_timeout -> 502 cools down sole account -> 503 + retry-after
    let resp = h
        .send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "rt/slow-headers", "stream": false, "messages": [{"role":"user","content":"hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert!(resp.headers().get("retry-after").is_some());
    let (st, body) = read_json(resp).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("did not send response headers"));
}

#[tokio::test]
async fn sticky_round_robin_combo_rotation() {
    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(|body: Bytes| async move {
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let model = parsed["model"].as_str().unwrap_or("?");
            axum::response::Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "id": "chatcmpl-rr",
                        "object": "chat.completion",
                        "created": 1,
                        "model": model,
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": model}, "finish_reason": "stop"}]
                    })
                    .to_string(),
                ))
                .unwrap()
        }),
    );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::new();
    h.disable_require_api_key().await;
    h.register_openai_node("rr", &format!("{base}/v1"), "sk-rr")
        .await;

    let (st, _) = h
        .cli_json(
            Method::PATCH,
            "/api/settings",
            Some(json!({
                "comboStrategy": "round-robin",
                "comboStickyRoundRobinLimit": 2
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/combos",
            Some(json!({"name": "rr-combo", "models": ["rr/m1", "rr/m2"]})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let mut served = Vec::new();
    for _ in 0..4 {
        let (st, body) = read_json(
            h.send_local(
                Request::post("/v1/chat/completions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"model": "rr-combo", "stream": false, "messages": [{"role":"user","content":"hi"}]})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        served.push(
            body["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    assert_eq!(served, vec!["m1", "m1", "m2", "m2"]);
}

#[tokio::test]
async fn responses_api_and_codex_rewrite_with_sse_to_json() {
    let mock_app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|body: Bytes| async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let stream = parsed.get("stream").and_then(Value::as_bool) != Some(false);
                if stream {
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl-r1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"RespText\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl-r1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    axum::response::Response::builder()
                        .status(200)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                } else {
                    axum::response::Response::builder()
                        .status(200)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "id": "chatcmpl-r2",
                                "object": "chat.completion",
                                "created": 1,
                                "model": "m",
                                "choices": [{"index": 0, "message": {"role": "assistant", "content": "CodexNonStream"}, "finish_reason": "stop"}],
                                "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
                            })
                            .to_string(),
                        ))
                        .unwrap()
                }
            }),
        )
        .route(
            "/v1/responses",
            post(|_body: Bytes| async move {
                let sse = concat!(
                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_up1\",\"model\":\"gpt-5\"}}\n\n",
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"FoldedSSE\"}\n\n",
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_up1\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"FoldedSSE\"}]}],\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"total_tokens\":6}}}\n\n"
                );
                axum::response::Response::builder()
                    .status(200)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            }),
        );
    let base = spawn_mock_server(mock_app).await;

    let h = TestHarness::new();
    h.disable_require_api_key().await;
    h.register_openai_node("oai", &format!("{base}/v1"), "sk-oai")
        .await;

    // Also register an openai-compatible-responses node
    let (st, rnode) = h
        .cli_json(
            Method::POST,
            "/api/provider-nodes",
            Some(json!({
                "name": "Resp Node",
                "prefix": "rsp",
                "type": "openai-compatible",
                "apiType": "responses",
                "baseUrl": format!("{base}/v1")
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let rnode_id = rnode["node"]["id"].as_str().unwrap().to_string();
    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({"provider": rnode_id, "name": "rsp-1", "apiKey": "sk-rsp"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // 1. Responses client streaming -> OpenAI chat upstream
    let (st, resp_sse) = read_text(
        h.send_local(
            Request::post("/v1/responses")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "oai/m", "stream": true, "input": "Hello"}).to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "resp sse: {resp_sse}");
    assert!(resp_sse.contains("response.created"), "{resp_sse}");
    assert!(resp_sse.contains("RespText"), "{resp_sse}");
    assert!(resp_sse.contains("response.completed"), "{resp_sse}");

    // 2. /codex/* rewrite non-streaming -> OpenAI chat upstream -> Responses JSON
    let (st, codex_json) = read_json(
        h.send_local(
            Request::post("/codex/responses")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "oai/m", "stream": false, "input": "Hi"}).to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "codex json: {codex_json}");
    assert_eq!(codex_json["object"], json!("response"));
    assert_eq!(codex_json["status"], json!("completed"));
    assert_eq!(
        codex_json["output"][0]["content"][0]["text"],
        json!("CodexNonStream")
    );

    // 3. Non-streaming OpenAI chat client -> Responses upstream returning SSE -> folded via sse_to_json
    let (st, folded) = read_json(
        h.send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "rsp/gpt-5", "stream": false, "messages": [{"role":"user","content":"Hi"}]})
                        .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "folded json: {folded}");
    assert_eq!(
        folded["choices"][0]["message"]["content"],
        json!("FoldedSSE")
    );
}

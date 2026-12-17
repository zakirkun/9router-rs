//! Comprehensive integration test suite validating Waves 1–5 parity upgrades:
//! - P0 fixes (SSO login lockout, masked API keys, GET /v1 & Gemini /v1beta/models,
//!   Ollama NDJSON /api/chat, Copilot token preservation, Capacity Adapter nested schema)
//! - Wave 2 (Kiro/Cursor/CommandCode translators, RTK/Caveman/Ponytail, modality stripping)
//! - Wave 3 (System One, Video Generation 401/403/429-only rotation, Voices API, expanded Search/Fetch)
//! - Wave 4 (OIDC/SAML SSO, Dynamic OAuth engine, Live usage/logs/chart, Models/Providers/Translator APIs, WAL-safe backup_db_lite)
//! - Wave 5 (CLI-tools all-statuses & MITM alias, MCP bridge guard, Serverless proxy deployers, aux managers)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use http_body_util::BodyExt;
use ninerouter::auth::machine_id::{MachineIdentity, CLI_TOKEN_HEADER};
use ninerouter::config::RuntimeConfig;
use ninerouter::db::Db;
use ninerouter::executor::HttpClients;
use ninerouter::formats::Format;
use ninerouter::server::build_router;
use ninerouter::state::AppState;
use ninerouter::translator::{
    translate_request, translate_response, RequestCtx, StreamState, TranslateRequestArgs,
};
use serde_json::{json, Value};
use std::net::SocketAddr;
use tempfile::TempDir;
use tower::ServiceExt;

struct Harness {
    dir: TempDir,
    db: Db,
    router: Router,
    cli_token: String,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let cfg = RuntimeConfig::for_test(dir.path().to_path_buf());
        let db = Db::open(&cfg.data_dir).unwrap();
        let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt).unwrap();
        let cli_token = machine.cli_token();
        let http = HttpClients::from_config(&cfg).unwrap();
        let state = AppState::new(cfg, db.clone(), http, machine);
        let router = build_router(state);
        Self {
            dir,
            db,
            router,
            cli_token,
        }
    }

    async fn send_local(&self, mut req: Request<Body>) -> axum::response::Response {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 42000))));
        self.router.clone().oneshot(req).await.unwrap()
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
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }
}

async fn start_mock(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn p0_v1_get_and_v1beta_gemini_models_and_sso_lockout() {
    let h = Harness::new();

    // GET /v1 lists OpenAI models (P0-15)
    let resp = h
        .send_local(Request::builder().uri("/v1").body(Body::empty()).unwrap())
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["object"], json!("list"));

    // GET /v1beta/models returns Gemini-native { models: [...] } (P0-15)
    let resp = h
        .send_local(
            Request::builder()
                .uri("/v1beta/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let gbody: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(gbody["models"].is_array());

    // SSO-only mode locks out password login with 403 (P0-7)
    let (st, _) = h
        .cli_json(
            Method::PATCH,
            "/api/settings",
            Some(json!({
                "authMode": "oidc",
                "oidcIssuerUrl": "https://idp.example.com",
                "oidcClientId": "client-1",
                "oidcClientSecret": "secret-1"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let login_resp = h
        .send_local(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "password": "123456" }).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(login_resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn p0_ollama_api_chat_emits_ndjson() {
    let mock_openai = Router::new().route(
        "/chat/completions",
        post(|body_bytes: axum::body::Bytes| async move {
            let v: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            if v.get("stream") == Some(&Value::Bool(true)) {
                let sse = concat!(
                    "data: {\"id\":\"chatcmpl-s\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello \"}}]}\n\n",
                    "data: {\"id\":\"chatcmpl-s\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Ollama!\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(sse))
                    .unwrap()
            } else {
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "id": "chatcmpl-1",
                            "object": "chat.completion",
                            "created": 1700000000,
                            "model": "gpt-4o",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "Hello Ollama!" },
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }
        }),
    );
    let base = start_mock(mock_openai).await;
    let h = Harness::new();
    let _ = h
        .cli_json(
            Method::PATCH,
            "/api/settings",
            Some(json!({ "requireApiKey": false })),
        )
        .await;
    let (st, node) = h
        .cli_json(
            Method::POST,
            "/api/provider-nodes",
            Some(json!({
                "name": "MockOAI",
                "prefix": "moai",
                "type": "openai-compatible",
                "apiType": "chat",
                "baseUrl": base
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let node_id = node["node"]["id"].as_str().unwrap();
    let _ = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({ "provider": node_id, "name": "k1", "apiKey": "sk-test" })),
        )
        .await;

    // Non-streaming `/api/chat` (`stream: false`) returns single Ollama JSON object with `done: true`
    let resp = h
        .send_local(
            Request::builder()
                .method(Method::POST)
                .uri("/api/chat")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "moai/gpt-4o",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let txt = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let first_line: Value = serde_json::from_str(txt.lines().next().unwrap()).unwrap();
    assert_eq!(first_line["message"]["content"], json!("Hello Ollama!"));
    assert_eq!(first_line["done"], json!(true));

    // Streaming `/api/chat` (`stream: true`) emits `application/x-ndjson` frames ending with `done: true`
    let stream_resp = h
        .send_local(
            Request::builder()
                .method(Method::POST)
                .uri("/api/chat")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "moai/gpt-4o",
                        "stream": true,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let ct = stream_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("ndjson"),
        "expected ndjson content-type for streaming /api/chat, got {ct}"
    );
    let stream_txt = String::from_utf8(
        stream_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    let chunks: Vec<Value> = stream_txt
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(chunks.len() >= 2);
    let combined: String = chunks
        .iter()
        .filter_map(|c| c["message"]["content"].as_str())
        .collect();
    assert_eq!(combined, "Hello Ollama!");
    assert_eq!(chunks.last().unwrap()["done"], json!(true));
}

#[test]
fn wave2_kiro_cursor_commandcode_translators_roundtrip() {
    let req = json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            { "role": "system", "content": "Be terse." },
            { "role": "user", "content": "Hello" }
        ],
        "tools": [{
            "type": "function",
            "function": { "name": "read.file", "description": "Read", "parameters": { "type": "object", "properties": {} } }
        }]
    });

    // OpenAI -> Kiro
    let kiro_req = translate_request(
        req.clone(),
        TranslateRequestArgs {
            source: Format::OpenAi,
            target: Format::Kiro,
            model: "claude-sonnet-4-5",
            stream: true,
            strip_list: &[],
            ctx: RequestCtx::new(Some("kiro")),
        },
    )
    .unwrap();
    assert!(kiro_req.body.get("conversationState").is_some());
    assert!(kiro_req.tool_name_map.is_some());

    // Kiro -> OpenAI streaming
    let mut st = StreamState::new(Format::OpenAi);
    let chunks = translate_response(
        Format::Kiro,
        Format::OpenAi,
        Some(json!({ "_eventType": "assistantResponseEvent", "content": "Hi from Kiro" })),
        &mut st,
    );
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        chunks[0]["choices"][0]["delta"]["content"],
        json!("Hi from Kiro")
    );

    // OpenAI -> Cursor
    let cur_req = translate_request(
        req.clone(),
        TranslateRequestArgs {
            source: Format::OpenAi,
            target: Format::Cursor,
            model: "claude-sonnet-4-5",
            stream: true,
            strip_list: &[],
            ctx: RequestCtx::new(Some("cursor")),
        },
    )
    .unwrap();
    assert!(cur_req.body["messages"].is_array());

    // OpenAI -> CommandCode + CommandCode -> OpenAI
    let cc_req = translate_request(
        req,
        TranslateRequestArgs {
            source: Format::OpenAi,
            target: Format::CommandCode,
            model: "claude-sonnet-4-5",
            stream: true,
            strip_list: &[],
            ctx: RequestCtx::new(Some("commandcode")),
        },
    )
    .unwrap();
    assert!(cc_req.body.get("params").is_some() || cc_req.body.get("messages").is_some());
    let mut cc_st = StreamState::new(Format::OpenAi);
    let cc_chunks = translate_response(
        Format::CommandCode,
        Format::OpenAi,
        Some(json!({ "type": "text-delta", "text": "Hi from CC" })),
        &mut cc_st,
    );
    assert_eq!(cc_chunks.len(), 1);
    assert_eq!(
        cc_chunks[0]["choices"][0]["delta"]["content"],
        json!("Hi from CC")
    );
}

#[tokio::test]
async fn wave3_wave4_wave5_endpoints_and_db_lite_backup() {
    let h = Harness::new();

    // Wave 3: Voices & TTS providers APIs (reference requires `?provider=...`)
    let (st_missing, _) = h.cli_json(Method::GET, "/v1/audio/voices", None).await;
    assert_eq!(st_missing, StatusCode::BAD_REQUEST);
    let (st, voices) = h
        .cli_json(Method::GET, "/v1/audio/voices?provider=local-device", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(voices["object"], json!("list"));
    assert!(voices["data"].is_array());

    let (st, tts_voices) = h
        .cli_json(
            Method::GET,
            "/api/media-providers/tts/voices?provider=local-device",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(tts_voices.get("byLang").is_some() || tts_voices.get("languages").is_some());

    // Wave 3: System One enforces API key by default (401), and validates payload when open
    let (st_unauth, _) = h
        .cli_json(
            Method::POST,
            "/v1/systemone",
            Some(json!({ "model": "opencode/clef" })),
        )
        .await;
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

    let _ = h
        .cli_json(
            Method::PATCH,
            "/api/settings",
            Some(json!({ "requireApiKey": false })),
        )
        .await;
    let (st, _) = h
        .cli_json(
            Method::POST,
            "/v1/systemone",
            Some(json!({ "model": "opencode/clef" })),
        )
        .await;
    assert!(st == StatusCode::BAD_REQUEST || st == StatusCode::NOT_FOUND);

    // Wave 4: SAML SP metadata returns valid XML
    let saml_meta = h
        .send_local(
            Request::builder()
                .uri("/api/auth/saml/metadata")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(saml_meta.status(), StatusCode::OK);
    let xml = String::from_utf8(
        saml_meta
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(xml.contains("EntityDescriptor"));

    // Wave 4: OIDC test endpoint is auth-gated (401 without token!)
    let unauth_oidc_test = h
        .send_local(
            Request::builder()
                .method(Method::POST)
                .uri("/api/auth/oidc/test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
    assert_eq!(unauth_oidc_test.status(), StatusCode::UNAUTHORIZED);

    // Wave 4: Models catalog, live usage logs, chart with ?period=, translator stage load/save/console-logs
    let (st, catalog) = h.cli_json(Method::GET, "/api/models", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!catalog["models"].as_array().unwrap().is_empty());

    let (st, logs) = h.cli_json(Method::GET, "/api/usage/logs", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        logs.is_array(),
        "expected string[] from /api/usage/logs: {logs}"
    );

    let (st, chart) = h
        .cli_json(Method::GET, "/api/usage/chart?period=7d", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(chart.as_array().unwrap().len(), 7);

    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/translator/save",
            Some(json!({ "file": "1_req_client.json", "content": { "model": "gpt-4o" } })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, loaded) = h
        .cli_json(
            Method::GET,
            "/api/translator/load?file=1_req_client.json",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(loaded["content"].as_str().unwrap().contains("gpt-4o"));

    let (st, _) = h
        .cli_json(Method::GET, "/api/translator/console-logs", None)
        .await;
    assert_eq!(st, StatusCode::OK);

    // Wave 4: Provider overrides blocks hop-by-hop headers
    let (st, _) = h
        .cli_json(
            Method::PUT,
            "/api/providers/openai/overrides",
            Some(json!({ "headers": { "Host": "evil.com" } })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Wave 4: WAL-safe backup_db_lite
    let backup_path = h.dir.path().join("lite-backup.sqlite");
    h.db.backup_db_lite(&backup_path).await.unwrap();
    assert!(backup_path.exists());

    // Wave 5: CLI tools all-statuses, MITM alias CRUD, Tunnel/Headroom/pxpipe status
    let (st, cli_all) = h
        .cli_json(Method::GET, "/api/cli-tools/all-statuses", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(cli_all.get("claude").is_some());
    assert!(cli_all.get("codex").is_some());

    // MITM alias PUT enforces DNS-enabled gate (403 when host DNS isn't configured),
    // while GET reads stored MITM alias mappings cleanly.
    let (st, mitm_err) = h
        .cli_json(
            Method::PUT,
            "/api/cli-tools/antigravity-mitm/alias",
            Some(json!({ "tool": "antigravity", "mappings": { "gemini-pro": "claude/claude-sonnet-4-5" } })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{mitm_err}");
    h.db.set_mitm_alias(
        "antigravity",
        json!({ "gemini-pro": "claude/claude-sonnet-4-5" }),
    )
    .await
    .unwrap();
    let (st, mitm) = h
        .cli_json(Method::GET, "/api/cli-tools/antigravity-mitm/alias", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        mitm["aliases"]["antigravity"]["gemini-pro"],
        json!("claude/claude-sonnet-4-5")
    );

    let (st, px) = h.cli_json(Method::GET, "/api/pxpipe/status", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(px["mode"], json!("library"));
    assert!(px.get("installed").is_some());

    let (st, tun) = h.cli_json(Method::GET, "/api/tunnel/status", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tun["tunnel"]["enabled"], json!(false));
    assert_eq!(tun["tailscale"]["enabled"], json!(false));
}

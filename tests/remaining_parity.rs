//! Integration tests for remaining production parity subsystems:
//! AWS Bedrock SigV4 + EventStream streaming, model availability & cooldown clearing,
//! 3-step translator inspector, multipart audio transcriptions, SSRF-hardened web fetch,
//! OAuth/Codex JWT token import, combo presets, Fusion & Smart combos, compaction routing,
//! and requestDetails observability capture.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use base64::Engine;
use http_body_util::BodyExt;
use indexmap::IndexMap;
use ninerouter::auth::machine_id::{MachineIdentity, CLI_TOKEN_HEADER};
use ninerouter::config::RuntimeConfig;
use ninerouter::db::usage::UsageEntry;
use ninerouter::db::Db;
use ninerouter::executor::bedrock::encode_event_frame;
use ninerouter::executor::HttpClients;
use ninerouter::server::build_router;
use ninerouter::state::AppState;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::Mutex;
use tower::ServiceExt;

struct Harness {
    _dir: TempDir,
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
            _dir: dir,
            db,
            router,
            cli_token,
        }
    }

    async fn send_local(&self, mut req: Request<Body>) -> axum::response::Response {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41000))));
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

    async fn disable_api_key(&self) {
        let (st, _) = self
            .cli_json(
                Method::PATCH,
                "/api/settings",
                Some(json!({ "requireApiKey": false })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    async fn register_openai_node(
        &self,
        prefix: &str,
        base_url: &str,
        key: &str,
    ) -> (String, String) {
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
        assert_eq!(st, StatusCode::CREATED, "{node}");
        let node_id = node["node"]["id"].as_str().unwrap().to_string();
        let (st, conn) = self
            .cli_json(
                Method::POST,
                "/api/providers",
                Some(json!({
                    "provider": node_id,
                    "name": format!("{prefix}-1"),
                    "apiKey": key
                })),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{conn}");
        let conn_id = conn["connection"]["id"].as_str().unwrap().to_string();
        (node_id, conn_id)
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
async fn bedrock_sigv4_eventstream_and_probe() {
    let captured_auth = Arc::new(Mutex::new(String::new()));
    let captured_body = Arc::new(Mutex::new(Value::Null));
    let auth_clone = Arc::clone(&captured_auth);
    let body_clone = Arc::clone(&captured_body);

    let mock_bedrock = Router::new()
        .route(
            "/foundation-models",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert!(auth.starts_with("AWS4-HMAC-SHA256 "));
                axum::response::Response::builder()
                    .status(403)
                    .header("x-amzn-errortype", "AccessDeniedException:http://internal")
                    .body(Body::from("{}"))
                    .unwrap()
            }),
        )
        .route(
            "/model/{model}/invoke-with-response-stream",
            post(move |headers: HeaderMap, body: axum::body::Bytes| {
                let auth_clone = Arc::clone(&auth_clone);
                let body_clone = Arc::clone(&body_clone);
                async move {
                    if let Some(a) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
                        *auth_clone.lock().await = a.to_string();
                    }
                    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                        *body_clone.lock().await = v;
                    }
                    let mut h = IndexMap::new();
                    h.insert(":event-type".into(), "chunk".into());
                    h.insert(":message-type".into(), "event".into());

                    let ev1 = json!({
                        "type": "message_start",
                        "message": { "id": "msg_br1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5", "usage": { "input_tokens": 5, "output_tokens": 0 } }
                    });
                    let ev2 = json!({
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": { "type": "text_delta", "text": "Hello from Bedrock" }
                    });
                    let ev3 = json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "end_turn" },
                        "usage": { "output_tokens": 4 }
                    });
                    let ev4 = json!({ "type": "message_stop" });

                    let mut raw = Vec::new();
                    for ev in [ev1, ev2, ev3, ev4] {
                        let b64 = base64::engine::general_purpose::STANDARD
                            .encode(ev.to_string().as_bytes());
                        raw.extend_from_slice(&encode_event_frame(&h, Some(&json!({ "bytes": b64 }))));
                    }
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "application/vnd.amazon.eventstream")
                        .body(Body::from(raw))
                        .unwrap()
                }
            }),
        );

    let base = start_mock(mock_bedrock).await;
    let h = Harness::new();
    h.disable_api_key().await;

    // 1. Validate Bedrock credentials (AccessDeniedException still proves valid SigV4 signature)
    let (st, val_res) = h
        .cli_json(
            Method::POST,
            "/api/providers/validate",
            Some(json!({
                "provider": "bedrock",
                "providerSpecificData": {
                    "accessKeyId": "AKIAIOSFODNN7EXAMPLE",
                    "secretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                    "region": "us-east-1",
                    "controlPlaneUrl": base
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{val_res}");
    assert_eq!(val_res["valid"], json!(true));

    // 2. Create Bedrock connection and stream through EventStream -> Claude SSE -> OpenAI SSE
    let (st, created) = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({
                "provider": "bedrock",
                "name": "aws-br",
                "apiKey": "AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "providerSpecificData": {
                    "region": "us-east-1",
                    "baseUrl": base,
                    "controlPlaneUrl": base
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");

    let resp = h
        .send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "bedrock/us.anthropic.claude-sonnet-4-5-20250929-v1:0",
                        "stream": true,
                        "messages": [{"role": "user", "content": "Say hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let sse = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(sse.contains("Hello from Bedrock"), "sse was: {sse}");
    assert!(captured_auth
        .lock()
        .await
        .starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/"));
    let sent_body = captured_body.lock().await.clone();
    assert_eq!(sent_body["anthropic_version"], json!("bedrock-2023-05-31"));
    assert!(sent_body.get("model").is_none());
    assert!(sent_body.get("stream").is_none());
}

#[tokio::test]
async fn availability_translator_oauth_import_media_ssrf_and_presets() {
    let mock = Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(|body: axum::body::Bytes| async move {
                let text = String::from_utf8_lossy(&body);
                assert!(text.contains("whisper-1"), "stripped model missing: {text}");
                assert!(!text.contains("aud/whisper-1"), "prefix was not stripped");
                axum::Json(json!({ "text": "transcribed hello" }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async {
                axum::Json(json!({
                    "id": "chatcmpl-ping",
                    "object": "chat.completion",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "pong" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3 }
                }))
            }),
        )
        .route(
            "/v1/models",
            get(|| async { axum::Json(json!({ "object": "list", "data": [] })) }),
        );
    let base = start_mock(mock).await;
    let h = Harness::new();
    h.disable_api_key().await;

    let (node_id, conn_id) = h
        .register_openai_node("aud", &format!("{base}/v1"), "sk-aud")
        .await;

    // 1. Validate custom node endpoint
    let (st, nv) = h
        .cli_json(
            Method::POST,
            "/api/provider-nodes/validate",
            Some(json!({ "baseUrl": format!("{base}/v1"), "apiKey": "sk-aud" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(nv["valid"], json!(true));

    // 2. Availability inspection & clearCooldown
    let (st, _) = h
        .cli_json(
            Method::PUT,
            &format!("/api/providers/{conn_id}"),
            Some(json!({ "testStatus": "unavailable", "lastError": "429 rate limited" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, avail) = h
        .cli_json(Method::GET, "/api/models/availability", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(avail["unavailableCount"], json!(1));

    let (st, cleared) = h
        .cli_json(
            Method::POST,
            "/api/models/availability",
            Some(json!({ "action": "clearCooldown", "provider": node_id, "model": "__all" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cleared["ok"], json!(true));

    let (st, avail2) = h
        .cli_json(Method::GET, "/api/models/availability", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(avail2["unavailableCount"], json!(0));

    // 3. Live model test + batch provider test + reorder
    let (st, ping) = h
        .cli_json(
            Method::POST,
            "/api/models/test",
            Some(json!({ "model": "aud/gpt-4o" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{ping}");
    assert_eq!(ping["ok"], json!(true));

    let (st, batch) = h
        .cli_json(
            Method::POST,
            "/api/providers/test-batch",
            Some(json!({ "mode": "provider", "providerId": node_id })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{batch}");
    assert_eq!(batch["summary"]["passed"], json!(1));

    let (st, reord) = h
        .cli_json(
            Method::POST,
            "/api/providers/reorder",
            Some(json!({ "ids": [conn_id] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reord["updated"], json!(1));

    // 4. 3-step Translator inspector (exact reference `{ success, result }` envelopes)
    let sample = json!({
        "model": "anthropic/claude-sonnet-4-5",
        "stream": true,
        "messages": [{"role": "user", "content": "Hello"}]
    });
    let (st1, r1) = h
        .cli_json(
            Method::POST,
            "/api/translator/translate",
            Some(json!({ "step": 1, "body": sample })),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(r1["success"], json!(true));
    assert_eq!(r1["result"]["sourceFormat"], json!("openai"));
    assert_eq!(r1["result"]["targetFormat"], json!("claude"));

    let (st3, r3) = h
        .cli_json(
            Method::POST,
            "/api/translator/translate",
            Some(json!({
                "step": 3,
                "provider": node_id,
                "model": "gpt-4o",
                "body": { "body": sample }
            })),
        )
        .await;
    assert_eq!(st3, StatusCode::OK, "{r3}");
    assert_eq!(r3["success"], json!(true));
    assert!(r3["result"]["url"]
        .as_str()
        .unwrap()
        .contains("chat/completions"));

    // 5. Multipart /v1/audio/transcriptions forwarding
    let boundary = "----9RouterTestBoundary";
    let multipart_body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\naud/whisper-1\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFFDATA\r\n--{boundary}--\r\n"
    );
    let resp = h
        .send_local(
            Request::post("/v1/audio/transcriptions")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(multipart_body))
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let tr: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(tr["text"], json!("transcribed hello"));

    // 6. Model info endpoint (exact reference `src/app/api/v1/models/info/route.js`)
    let resp = h
        .send_local(
            Request::get("/v1/models/info?id=openai/gpt-4o")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let info: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(info["id"], json!("openai/gpt-4o"));
    assert_eq!(info["owned_by"], json!("openai"));
    assert_eq!(info["kind"], json!("llm"));
    assert_eq!(info["endpoint"], json!("/v1/chat/completions"));

    let missing_resp = h
        .send_local(
            Request::get("/v1/models/info?id=anthropic/nonexistent-model-xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

    // 7. SSRF guard on /v1/web/fetch rejects loopback, link-local metadata, and file://
    for blocked in [
        "http://127.0.0.1:20128/api/health",
        "http://169.254.169.254/latest/meta-data/",
        "http://localhost/secret",
        "file:///etc/passwd",
    ] {
        let resp = h
            .send_local(
                Request::post("/v1/web/fetch")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "url": blocked }).to_string()))
                    .unwrap(),
            )
            .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "SSRF URL should be blocked: {blocked}"
        );
    }

    // 8. Codex JWT import decodes email/workspace/plan without leaking accessToken
    let jwt_hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let jwt_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({
            "email": "dev@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_123",
                "chatgpt_plan_type": "plus"
            },
            "exp": 4102444800_i64
        })
        .to_string(),
    );
    let fake_jwt = format!("{jwt_hdr}.{jwt_payload}.sig");
    let (st, imp) = h
        .cli_json(
            Method::POST,
            "/api/oauth/codex/import-token",
            Some(json!({ "accessToken": fake_jwt })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{imp}");
    assert_eq!(imp["connection"]["email"], json!("dev@example.com"));
    assert_eq!(imp["connection"]["workspace"], json!("acct_123"));
    assert_eq!(imp["connection"]["plan"], json!("plus"));
    assert!(imp["connection"].get("accessToken").is_none());

    // 9. Combo presets preview + create & locale persistence
    let (st, prev) = h
        .cli_json(Method::GET, "/api/combos/presets?source=claude", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(prev["toCreate"].as_u64().unwrap() > 0);

    let (st, loc) = h
        .cli_json(Method::POST, "/api/locale", Some(json!({ "locale": "ja" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(loc["locale"], json!("ja"));
}

#[tokio::test]
async fn fusion_smart_compaction_and_observability_capture() {
    let mock = Router::new().route(
        "/v1/chat/completions",
        post(|body: axum::body::Bytes| async move {
            let v: Value = serde_json::from_slice(&body).unwrap();
            let model = v["model"].as_str().unwrap_or("");
            let content = match model {
                "router-model" => r#"{"choice":"m2/fast","confidence":0.95}"#.to_string(),
                "panel-a" => "Panel A thinks 42".to_string(),
                "panel-b" => "Panel B agrees on 42".to_string(),
                "judge-m" => {
                    let msgs = v["messages"].as_array().unwrap();
                    let last = msgs.last().unwrap()["content"].as_str().unwrap();
                    assert!(last.contains("Panel A thinks 42"), "judge missing panel A");
                    assert!(
                        last.contains("Panel B agrees on 42"),
                        "judge missing panel B"
                    );
                    "Final Judge Answer: 42".to_string()
                }
                "fast" => "Smart routed to m2/fast".to_string(),
                "compact-m" => "Compacted summary".to_string(),
                other => format!("Echo {other}"),
            };
            axum::Json(json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": content },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
            }))
        }),
    );

    let base = start_mock(mock).await;
    let h = Harness::new();
    h.disable_api_key().await;

    h.register_openai_node("m1", &format!("{base}/v1"), "sk-1")
        .await;
    h.register_openai_node("m2", &format!("{base}/v1"), "sk-2")
        .await;

    // Enable observability + configure fusion & smart combo strategies
    let (st, _) = h
        .cli_json(
            Method::PATCH,
            "/api/settings",
            Some(json!({
                "enableObservability": true,
                "comboStrategies": {
                    "fuse-combo": {
                        "fallbackStrategy": "fusion",
                        "judgeModel": "m1/judge-m"
                    },
                    "smart-combo": {
                        "fallbackStrategy": "smart",
                        "routerModel": "m1/router-model",
                        "smartPolicy": "strict"
                    }
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/combos",
            Some(json!({ "name": "fuse-combo", "models": ["m1/panel-a", "m2/panel-b"] })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/combos",
            Some(json!({ "name": "smart-combo", "models": ["m1/slow", "m2/fast"] })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // 1. Fusion combo
    let resp = h
        .send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "fuse-combo",
                        "stream": false,
                        "messages": [{"role": "user", "content": "Meaning of life?"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let out: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        out["choices"][0]["message"]["content"],
        json!("Final Judge Answer: 42")
    );

    // 2. Smart combo routes to m2/fast
    let resp = h
        .send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-session-id", "sess-abc")
                .body(Body::from(
                    json!({
                        "model": "smart-combo",
                        "stream": false,
                        "messages": [{"role": "user", "content": "Quick math"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let out: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        out["choices"][0]["message"]["content"],
        json!("Smart routed to m2/fast")
    );

    // 3. Claude Code compaction header routing override
    let resp = h
        .send_local(
            Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-claude-code-compaction", "true")
                .header("x-9router-compact-model", "m2/compact-m")
                .body(Body::from(
                    json!({
                        "model": "m1/slow",
                        "stream": false,
                        "messages": [{"role": "user", "content": "Compact this"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let out: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        out["choices"][0]["message"]["content"],
        json!("Compacted summary")
    );

    // 4. Request details captured asynchronously in SQLite when enableObservability=true
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    let (st, details) = h
        .cli_json(
            Method::GET,
            "/api/usage/request-details?page=1&pageSize=10",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        details["pagination"]["totalItems"].as_u64().unwrap() >= 1,
        "expected observability rows: {details}"
    );
    assert_eq!(details["details"][0]["request"]["redacted"], json!(true));
}

#[tokio::test]
async fn public_status_board_is_unauthenticated_and_strictly_redacted() {
    let h = Harness::new();

    // 1. Fresh unconfigured instance returns 200 without auth even from a remote peer IP
    let mut remote_req = Request::get("/api/public/status")
        .body(Body::empty())
        .unwrap();
    remote_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 49152))));
    let resp = h.router.clone().oneshot(remote_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let initial: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(initial["ok"], json!(true));
    assert_eq!(initial["configured"], json!(false));
    assert_eq!(initial["gatewayStatus"], json!("unconfigured"));
    assert_eq!(initial["usage"]["totalRequests"], json!(0));
    assert_eq!(initial["usage"]["topApiKey"], Value::Null);
    assert!(initial["models"].as_array().is_some_and(|m| !m.is_empty()));

    // 2. Add provider connections containing sensitive fields, a model cooldown, and a combo
    let (st, created) = h
        .cli_json(
            Method::POST,
            "/api/providers",
            Some(json!({
                "provider": "openai",
                "name": "secret-account-name",
                "email": "alice@secret.test",
                "apiKey": "sk-super-secret-value-12345",
                "testStatus": "active"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let conn_id = created["connection"]["id"].as_str().unwrap().to_string();

    let future_iso = (chrono::Utc::now() + chrono::Duration::minutes(15)).to_rfc3339();
    let mut lock_patch = serde_json::Map::new();
    lock_patch.insert("modelLock_gpt-4o".into(), json!(future_iso));
    lock_patch.insert("lastError".into(), json!("top-secret-upstream-stack-trace"));
    h.db.update_provider_connection(&conn_id, lock_patch)
        .await
        .unwrap();

    let (st, _) = h
        .cli_json(
            Method::POST,
            "/api/combos",
            Some(json!({
                "name": "primary-route",
                "models": ["openai/gpt-4o", "openai/gpt-4o-mini"]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // 3. Re-query /api/public/status remotely without auth
    let mut remote_req = Request::get("/api/public/status")
        .body(Body::empty())
        .unwrap();
    remote_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 49153))));
    let resp = h.router.clone().oneshot(remote_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let raw_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let raw_text = String::from_utf8(raw_bytes.to_vec()).unwrap();
    let status: Value = serde_json::from_str(&raw_text).unwrap();

    // Must never leak credentials, PII, connection IDs, or upstream error traces
    for forbidden in [
        "sk-super-secret-value-12345",
        "alice@secret.test",
        "secret-account-name",
        conn_id.as_str(),
        "top-secret-upstream-stack-trace",
        "apiKey",
        "accessToken",
        "refreshToken",
    ] {
        assert!(
            !raw_text.contains(forbidden),
            "public status leaked sensitive value `{forbidden}`: {raw_text}"
        );
    }

    assert_eq!(status["configured"], json!(true));
    assert_eq!(status["summary"]["activeProviders"], json!(1));
    assert_eq!(status["summary"]["totalCombos"], json!(1));

    let models = status["models"].as_array().unwrap();
    let gpt4o = models
        .iter()
        .find(|m| m["id"] == json!("openai/gpt-4o"))
        .expect("openai/gpt-4o missing from public status");
    assert_eq!(gpt4o["status"], json!("cooldown"));
    assert!(gpt4o["remainingMs"].as_i64().unwrap_or(0) > 0);

    let combo = models
        .iter()
        .find(|m| m["id"] == json!("primary-route"))
        .expect("primary-route combo missing from public status");
    assert_eq!(combo["isCombo"], json!(true));
    assert_eq!(combo["status"], json!("operational"));

    // 4. `/status` SPA route is publicly reachable remotely without auth
    let mut status_page_req = Request::get("/status").body(Body::empty()).unwrap();
    status_page_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 42], 49154))));
    let status_page_resp = h.router.clone().oneshot(status_page_req).await.unwrap();
    assert_eq!(status_page_resp.status(), StatusCode::OK);
    let ct = status_page_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.starts_with("text/html"),
        "expected HTML SPA shell for /status, got `{ct}`"
    );
}

#[tokio::test]
async fn organizations_org_keys_and_usage_filters_work() {
    let h = Harness::new();

    // Organization CRUD + organization API key creation
    let (st, org_resp) = h
        .cli_json(
            Method::POST,
            "/api/organizations",
            Some(json!({ "name": "Acme", "note": "vip" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{org_resp}");
    let org = &org_resp["organization"];
    let org_id = org["id"].as_str().unwrap().to_string();
    assert_eq!(org["name"], json!("Acme"));
    assert_eq!(org["isActive"], json!(true));

    let (st, created) = h
        .cli_json(
            Method::POST,
            &format!("/api/organizations/{org_id}/keys"),
            Some(json!({ "name": "org-key" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let org_key = created["key"].as_str().unwrap().to_string();
    let org_key_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["organizationId"], json!(org_id));

    // Mismatched organizationId in body is rejected
    let (st, mismatch) = h
        .cli_json(
            Method::POST,
            &format!("/api/organizations/{org_id}/keys"),
            Some(json!({ "name": "bad", "organizationId": "other" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{mismatch}");

    let (st, listed) = h
        .cli_json(
            Method::GET,
            &format!("/api/organizations/{org_id}/keys"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["keys"].as_array().unwrap().len(), 1);
    assert_eq!(listed["keys"][0]["organizationId"], json!(org_id));

    // Assign an ordinary key to the org and verify /api/keys exposes organizationId
    let (st, beta) = h
        .cli_json(Method::POST, "/api/keys", Some(json!({ "name": "beta" })))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{beta}");
    let beta_id = beta["id"].as_str().unwrap().to_string();
    let (st, patched) = h
        .cli_json(
            Method::PUT,
            &format!("/api/keys/{beta_id}"),
            Some(json!({ "organizationId": org_id })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{patched}");
    assert_eq!(patched["key"]["organizationId"], json!(org_id));
    let (st, all_keys) = h.cli_json(Method::GET, "/api/keys", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(all_keys["keys"].as_array().unwrap().len(), 2);

    // Usage history for the org key
    let mut tokens = serde_json::Map::new();
    tokens.insert("prompt_tokens".into(), json!(10));
    tokens.insert("completion_tokens".into(), json!(5));
    h.db.save_request_usage(UsageEntry {
        provider: Some("openai".into()),
        model: Some("gpt-4o".into()),
        api_key: Some(org_key.clone()),
        endpoint: Some("/v1/chat/completions".into()),
        tokens,
        cost: 0.25,
        status: Some("ok".into()),
        ..Default::default()
    })
    .await
    .unwrap();

    // Per-key usage list keeps zero-usage keys and filters by keyId
    let (st, usage) = h
        .cli_json(Method::GET, "/api/usage/keys?period=7d", None)
        .await;
    assert_eq!(st, StatusCode::OK, "{usage}");
    assert_eq!(usage["period"], json!("7d"));
    let rows = usage["keys"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let org_row = rows
        .iter()
        .find(|r| r["keyId"] == json!(org_key_id))
        .unwrap();
    assert_eq!(org_row["keyName"], json!("org-key"));
    assert_eq!(org_row["requests"], json!(1));
    assert_eq!(org_row["promptTokens"], json!(10));
    assert_eq!(org_row["completionTokens"], json!(5));
    assert!((org_row["cost"].as_f64().unwrap() - 0.25).abs() < 1e-9);
    assert!(org_row["lastUsed"].as_str().is_some());
    let beta_row = rows.iter().find(|r| r["keyId"] == json!(beta_id)).unwrap();
    assert_eq!(beta_row["requests"], json!(0));
    assert_eq!(beta_row["lastUsed"], Value::Null);

    let (st, filtered) = h
        .cli_json(
            Method::GET,
            &format!("/api/usage/keys?period=7d&keyId={beta_id}"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(filtered["keys"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["keys"][0]["keyId"], json!(beta_id));

    // Query validation and unknown keys
    for (uri, code, msg) in [
        (
            "/api/usage/keys?period=bogus",
            StatusCode::BAD_REQUEST,
            "Invalid period",
        ),
        (
            "/api/usage/keys?keyId=",
            StatusCode::BAD_REQUEST,
            "Invalid keyId",
        ),
        (
            "/api/usage/keys?keyId=a&keyId=b",
            StatusCode::BAD_REQUEST,
            "Invalid keyId",
        ),
        (
            "/api/usage/keys?keyId=missing",
            StatusCode::NOT_FOUND,
            "Unknown keyId",
        ),
        (
            "/api/usage/stats?keyId=missing",
            StatusCode::NOT_FOUND,
            "Unknown keyId",
        ),
    ] {
        let (st, body) = h.cli_json(Method::GET, uri, None).await;
        assert_eq!(st, code, "{uri}: {body}");
        assert_eq!(body["error"], json!(msg), "{uri}");
    }

    // Stats scoped to keyId use the selected key bucket and suppress global pending/error
    let (st, stats) = h
        .cli_json(
            Method::GET,
            &format!("/api/usage/stats?period=7d&keyId={org_key_id}"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{stats}");
    assert_eq!(stats["totalRequests"], json!(1));
    assert!((stats["totalCost"].as_f64().unwrap() - 0.25).abs() < 1e-9);
    assert_eq!(stats["pending"]["byModel"], json!({}));
    assert_eq!(stats["errorProvider"], json!(""));
    let bucket = stats["byApiKey"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap();
    assert!(bucket.starts_with(&format!("{org_key_id}|")), "{bucket}");
    assert_eq!(stats["recentRequests"].as_array().unwrap().len(), 1);

    // Export/import round-trip keeps organizations and key assignment
    let payload = h.db.export_db().await.unwrap();
    assert_eq!(payload["organizations"].as_array().unwrap().len(), 1);
    let fresh = Db::open_in_memory().unwrap();
    fresh.import_db(payload).await.unwrap();
    let orgs = fresh.get_organizations().await.unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0].id, org_id);
    let restored = fresh.get_api_key_by_id(&org_key_id).await.unwrap().unwrap();
    assert_eq!(restored.organization_id.as_deref(), Some(org_id.as_str()));

    // Inactive org blocks its keys with a structured 401 (with requireApiKey off, the
    // per-key access check owns the denial instead of the early generic validation)
    h.disable_api_key().await;
    let (st, _) = h
        .cli_json(
            Method::PUT,
            &format!("/api/organizations/{org_id}"),
            Some(json!({ "isActive": false })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let chat_req = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {org_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "openai/gpt-4o",
                "messages": [{ "role": "user", "content": "hi" }]
            })
            .to_string(),
        ))
        .unwrap();
    let mut chat_req = chat_req;
    chat_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41001))));
    let resp = h.router.clone().oneshot(chat_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let err: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(err["error"]["type"], json!("authentication_error"));
    assert_eq!(err["error"]["code"], json!("org_disabled"));
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("disabled organization"),
        "{err}"
    );

    // Deleting the org untags keys instead of deleting them
    let (st, _) = h
        .cli_json(
            Method::DELETE,
            &format!("/api/organizations/{org_id}"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, after) = h.cli_json(Method::GET, "/api/keys", None).await;
    assert_eq!(st, StatusCode::OK);
    let keys = after["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().all(|k| k["organizationId"].is_null()));
}

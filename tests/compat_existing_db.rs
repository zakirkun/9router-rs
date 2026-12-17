//! Compatibility verification suite proving existing `decolua/9router`
//! configurations (`.env`, `jwt-secret`, `machine-id`, `auth/cli-secret`),
//! existing v1/v2 `db/data.sqlite` databases (built with the reference JS schema),
//! and legacy pre-SQLite JSON files (`db.json`, `usage.json`, `disabledModels.json`,
//! `request-details.json`) run seamlessly on `ninerouter` Rust with zero data loss.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // integration test crate

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use clap::Parser;
use http_body_util::BodyExt;
use ninerouter::auth::api_key::generate_api_key_with_machine;
use ninerouter::auth::machine_id::MachineIdentity;
use ninerouter::auth::session::{create_token, hash_password};
use ninerouter::cli::Cli;
use ninerouter::config::RuntimeConfig;
use ninerouter::db::Db;
use ninerouter::executor::{DefaultExecutor, HttpClients};
use ninerouter::secret::Secret;
use ninerouter::server::build_router;
use ninerouter::state::AppState;
use ninerouter::types::Credentials;
use rusqlite::{params, Connection as SqlConnection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn read_json(resp: axum::response::Response) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
    (status, v)
}

async fn send_local(router: &Router, mut req: Request<Body>) -> axum::response::Response {
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 44123))));
    router.clone().oneshot(req).await.unwrap()
}

/// Spawn a mock OpenAI-compatible upstream capturing incoming request headers & body.
async fn spawn_capture_upstream() -> (String, Arc<Mutex<Vec<(Value, String)>>>) {
    let captured: Arc<Mutex<Vec<(Value, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured);
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let cap = Arc::clone(&cap_clone);
                async move {
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let custom_hdr = headers
                        .get("x-existing-override")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    cap.lock().unwrap().push((parsed, custom_hdr));
                    axum::Json(json!({
                        "id": "chatcmpl-existing-1",
                        "object": "chat.completion",
                        "created": 1730000000,
                        "model": "existing-model",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "compat-ok" },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 1000,
                            "completion_tokens": 500,
                            "total_tokens": 1500
                        }
                    }))
                }
            }),
        )
        .route(
            "/v1/models",
            get(|| async { axum::Json(json!({ "object": "list", "data": [] })) }),
        )
        .route(
            "/v1/images/generations",
            post(|| async {
                axum::Json(json!({ "created": 1730000000, "data": [{ "url": "https://img.example/1.png" }] }))
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), captured)
}

#[tokio::test]
async fn existing_js_9router_sqlite_db_runs_seamlessly_in_rust() {
    let (mock_base, captured) = spawn_capture_upstream().await;
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path();
    let db_dir = data_dir.join("db");
    std::fs::create_dir_all(&db_dir).unwrap();
    std::fs::create_dir_all(data_dir.join("auth")).unwrap();

    // 1. Seed existing 9router identity & secret files on disk exactly as JS writes them.
    let existing_jwt_secret = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let existing_raw_machine_id = "1122334455667788";
    let existing_cli_secret = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    std::fs::write(data_dir.join("jwt-secret"), existing_jwt_secret).unwrap();
    std::fs::write(data_dir.join("machine-id"), existing_raw_machine_id).unwrap();
    std::fs::write(
        data_dir.join("auth").join("cli-secret"),
        existing_cli_secret,
    )
    .unwrap();

    // Compute exact JS `getConsistentMachineId()` + `getCliToken()` values
    let expected_consistent_id: String = hex::encode(Sha256::digest(
        format!("{existing_raw_machine_id}endpoint-proxy-salt").as_bytes(),
    ))
    .chars()
    .take(16)
    .collect();
    let expected_cli_token: String = hex::encode(Sha256::digest(
        format!("{existing_raw_machine_id}9r-cli-auth{existing_cli_secret}").as_bytes(),
    ))
    .chars()
    .take(16)
    .collect();

    // Generate a real JS-compatible API key & bcrypt hash & JWT cookie.
    let (existing_api_key, _) =
        generate_api_key_with_machine("endpoint-proxy-api-key-secret", &expected_consistent_id);
    let pw_hash = hash_password("existing-secret-pw".to_string())
        .await
        .unwrap();
    let existing_jwt = create_token(existing_jwt_secret).unwrap();

    // 2. Populate a real JS 9router v2 SQLite database directly using the exact schema from
    //    `_reference_9router/src/lib/db/schema.js`.
    let db_path = db_dir.join("data.sqlite");
    {
        let c = SqlConnection::open(&db_path).unwrap();
        c.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            CREATE TABLE _meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE settings (id INTEGER PRIMARY KEY CHECK (id = 1), data TEXT NOT NULL);
            CREATE TABLE providerConnections (
                id TEXT PRIMARY KEY, provider TEXT NOT NULL, authType TEXT NOT NULL,
                name TEXT, email TEXT, priority INTEGER, isActive INTEGER DEFAULT 1,
                data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE providerNodes (
                id TEXT PRIMARY KEY, type TEXT, name TEXT,
                data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE proxyPools (
                id TEXT PRIMARY KEY, isActive INTEGER DEFAULT 1, testStatus TEXT,
                data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE apiKeys (
                id TEXT PRIMARY KEY, key TEXT UNIQUE NOT NULL, name TEXT, machineId TEXT,
                isActive INTEGER DEFAULT 1, createdAt TEXT NOT NULL,
                accessRestricted INTEGER DEFAULT 0, accessAllow TEXT, note TEXT,
                limitType TEXT, limitValue REAL, limitReset TEXT, expiresAt TEXT
            );
            CREATE TABLE combos (
                id TEXT PRIMARY KEY, name TEXT UNIQUE NOT NULL, kind TEXT,
                models TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            CREATE TABLE kv (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key));
            CREATE TABLE usageHistory (
                id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp TEXT NOT NULL,
                provider TEXT, model TEXT, connectionId TEXT, apiKey TEXT, endpoint TEXT,
                promptTokens INTEGER DEFAULT 0, completionTokens INTEGER DEFAULT 0,
                cost REAL DEFAULT 0, status TEXT, tokens TEXT, meta TEXT
            );
            CREATE TABLE usageDaily (dateKey TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE requestDetails (
                id TEXT PRIMARY KEY, timestamp TEXT NOT NULL,
                provider TEXT, model TEXT, connectionId TEXT, status TEXT, data TEXT NOT NULL
            );
            ",
        )
        .unwrap();

        let now = "2026-12-16T10:00:00.000Z";
        c.execute(
            "INSERT INTO _meta(key, value) VALUES('schemaVersion', '1')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO _meta(key, value) VALUES('backupSchemaVersion', '2')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO _meta(key, value) VALUES('totalRequestsLifetime', '42')",
            [],
        )
        .unwrap();

        let settings_doc = json!({
            "password": pw_hash,
            "requireLogin": true,
            "requireApiKey": false,
            "outboundProxyEnabled": false,
            "outboundProxyUrl": "",
            "customPromptEnabled": true,
            "customPrompt": "EXISTING_9ROUTER_SYSTEM_PROMPT",
            "providerOverrides": {
                "openai-compatible-chat-existing": {
                    "headers": { "x-existing-override": "preserved-from-js" }
                }
            },
            "comboStrategy": "fallback"
        });
        c.execute(
            "INSERT INTO settings(id, data) VALUES(1, ?1)",
            [settings_doc.to_string()],
        )
        .unwrap();

        // Existing custom OpenAI-compatible provider node pointing at local mock upstream
        let node_id = "openai-compatible-chat-existing";
        c.execute(
            "INSERT INTO providerNodes(id, type, name, data, createdAt, updatedAt) VALUES(?1, 'openai-compatible', 'Existing Local Gateway', ?2, ?3, ?3)",
            params![
                node_id,
                json!({ "prefix": "ext", "apiType": "chat", "baseUrl": format!("{mock_base}/v1") }).to_string(),
                now
            ],
        )
        .unwrap();

        // Existing proxy pool (inactive, non-strict so direct request succeeds, and bound to conn to verify 409)
        c.execute(
            "INSERT INTO proxyPools(id, isActive, testStatus, data, createdAt, updatedAt) VALUES('pool-1', 0, 'unknown', ?1, ?2, ?2)",
            params![
                json!({ "name": "Corporate Pool", "proxyUrl": "http://127.0.0.1:9999", "noProxy": "127.0.0.1", "type": "http", "strictProxy": false }).to_string(),
                now
            ],
        )
        .unwrap();

        // Existing provider connections: custom node + Claude OAuth with extra fields + Azure
        c.execute(
            "INSERT INTO providerConnections(id, provider, authType, name, email, priority, isActive, data, createdAt, updatedAt) VALUES(?1, ?2, 'apikey', 'Existing Node Key', NULL, 1, 1, ?3, ?4, ?4)",
            params![
                "conn-ext-1",
                node_id,
                json!({
                    "apiKey": "sk-existing-upstream",
                    "providerSpecificData": {
                        "prefix": "ext",
                        "apiType": "chat",
                        "baseUrl": format!("{mock_base}/v1"),
                        "proxyPoolId": "pool-1",
                        "customLegacyField": "must-survive"
                    }
                })
                .to_string(),
                now
            ],
        )
        .unwrap();

        c.execute(
            "INSERT INTO providerConnections(id, provider, authType, name, email, priority, isActive, data, createdAt, updatedAt) VALUES(?1, 'claude', 'oauth', 'Claude Pro', 'user@example.com', 1, 1, ?2, ?3, ?3)",
            params![
                "conn-claude-1",
                json!({
                    "accessToken": "sk-ant-oat-existing",
                    "refreshToken": "rt-existing",
                    "expiresAt": "2027-01-01T00:00:00.000Z",
                    "modelLock_claude-opus-4-6": { "until": "2026-01-01T00:00:00.000Z", "reason": "expired-lock" }
                })
                .to_string(),
                now
            ],
        )
        .unwrap();

        // Existing API key with USD limit + restricted allow-list
        c.execute(
            "INSERT INTO apiKeys(id, key, name, machineId, isActive, createdAt, accessRestricted, accessAllow, note, limitType, limitValue, limitReset, expiresAt) VALUES(?1, ?2, 'Existing Client Key', ?3, 1, ?4, 1, ?5, 'migrated note', 'usd', 50.0, 'monthly', NULL)",
            params![
                "key-existing-1",
                &existing_api_key,
                &expected_consistent_id,
                now,
                json!(["ext/existing-model", "existing-alias", "existing-combo"]).to_string(),
            ],
        )
        .unwrap();

        // Existing combo
        c.execute(
            "INSERT INTO combos(id, name, kind, models, createdAt, updatedAt) VALUES('combo-1', 'existing-combo', 'llm', ?1, ?2, ?2)",
            params![json!(["ext/existing-model"]).to_string(), now],
        )
        .unwrap();

        // Existing kv scopes: modelAliases, customModels, disabledModels, pricing, mitmAlias
        c.execute(
            "INSERT INTO kv(scope, key, value) VALUES('modelAliases', 'existing-alias', ?1)",
            [json!("ext/existing-model").to_string()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO kv(scope, key, value) VALUES('customModels', 'ext|existing-model|llm', ?1)",
            [json!({ "providerAlias": "ext", "id": "existing-model", "type": "llm", "name": "Existing Custom Model" }).to_string()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO kv(scope, key, value) VALUES('disabledModels', 'claude', ?1)",
            [json!(["claude-haiku-4-5-20251001"]).to_string()],
        )
        .unwrap();
        // Custom pricing override: $10/1M input, $20/1M output → 1000 input ($0.01) + 500 output ($0.01) = $0.02
        c.execute(
            "INSERT INTO kv(scope, key, value) VALUES('pricing', ?1, ?2)",
            params![
                node_id,
                json!({ "existing-model": { "input": 10.0, "output": 20.0 } }).to_string(),
            ],
        )
        .unwrap();
        c.execute(
            "INSERT INTO kv(scope, key, value) VALUES('mitmAlias', 'cursor', ?1)",
            [json!({ "gpt-4": "ext/existing-model" }).to_string()],
        )
        .unwrap();

        // Existing usageHistory + usageDaily + requestDetails
        c.execute(
            "INSERT INTO usageHistory(timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status, tokens, meta) VALUES(?1, ?2, 'existing-model', 'conn-ext-1', ?3, '/v1/chat/completions', 200, 100, 0.004, 'ok', ?4, '{}')",
            params![now, node_id, &existing_api_key, json!({"prompt_tokens":200,"completion_tokens":100}).to_string()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO usageDaily(dateKey, data) VALUES('2026-12-16', ?1)",
            [json!({
                "requests": 1,
                "promptTokens": 200,
                "completionTokens": 100,
                "cachedTokens": 0,
                "cost": 0.004,
                "byProvider": {
                    node_id: {
                        "requests": 1,
                        "promptTokens": 200,
                        "completionTokens": 100,
                        "cachedTokens": 0,
                        "cost": 0.004
                    }
                },
                "byModel": {
                    format!("existing-model|{node_id}"): {
                        "requests": 1,
                        "promptTokens": 200,
                        "completionTokens": 100,
                        "cachedTokens": 0,
                        "cost": 0.004,
                        "rawModel": "existing-model",
                        "provider": node_id
                    }
                }
            })
            .to_string()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO requestDetails(id, timestamp, provider, model, connectionId, status, data) VALUES('rd-1', ?1, ?2, 'existing-model', 'conn-ext-1', '200', ?3)",
            params![
                now,
                node_id,
                json!({
                    "id": "rd-1",
                    "timestamp": now,
                    "provider": node_id,
                    "model": "existing-model",
                    "status": "200",
                    "request": { "messages": [{ "role": "user", "content": "secret prompt" }] },
                    "response": { "choices": [] }
                })
                .to_string(),
            ],
        )
        .unwrap();
    }

    // 3. Boot Rust ninerouter directly on the existing JS DATA_DIR!
    let cli = Cli::try_parse_from([
        "ninerouter",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--port",
        "0",
    ])
    .unwrap();
    let cfg = RuntimeConfig::from_cli(&cli).unwrap();
    assert_eq!(cfg.jwt_secret.expose(), existing_jwt_secret);

    let db = Db::open(&cfg.data_dir).unwrap();
    let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt).unwrap();
    assert_eq!(machine.consistent_id(None), expected_consistent_id);
    assert_eq!(machine.cli_token(), expected_cli_token);
    let http = HttpClients::from_config(&cfg).unwrap();
    let settings = db.get_settings().await.unwrap();
    http.apply_settings_proxy(&settings);

    let state = AppState::new(cfg, db.clone(), http, machine);
    let app = build_router(state);

    // 4. Verify existing JS JWT cookie authenticates without re-login!
    let (st, auth_status) = read_json(
        send_local(
            &app,
            Request::get("/api/auth/status")
                .header(header::COOKIE, format!("auth_token={existing_jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(auth_status["authenticated"], json!(true));
    assert_eq!(auth_status["hasPassword"], json!(true));

    // 5. Verify existing bcrypt password logs in cleanly!
    let (st, login_res) = read_json(
        send_local(
            &app,
            Request::post("/api/auth/login")
                .body(Body::from(
                    json!({"password": "existing-secret-pw"}).to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(login_res["success"], json!(true));

    let cookie_hdr = format!("auth_token={existing_jwt}");

    // 6. Verify existing providers preserve custom fields and redact secrets.
    let (st, provs) = read_json(
        send_local(
            &app,
            Request::get("/api/providers")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let conns = provs["connections"].as_array().unwrap();
    assert_eq!(conns.len(), 2);
    let ext_conn = conns.iter().find(|c| c["id"] == "conn-ext-1").unwrap();
    assert!(ext_conn.get("apiKey").is_none());
    assert_eq!(
        ext_conn["providerSpecificData"]["customLegacyField"],
        json!("must-survive")
    );

    // 7. Verify existing proxyPools + bound count + 409 conflict on delete while bound.
    let (st, pools) = read_json(
        send_local(
            &app,
            Request::get("/api/proxy-pools?includeUsage=true")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pools["proxyPools"][0]["id"], json!("pool-1"));
    assert_eq!(pools["proxyPools"][0]["boundConnectionCount"], json!(1));

    let (st, conflict) = read_json(
        send_local(
            &app,
            Request::delete("/api/proxy-pools/pool-1")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(conflict["boundConnectionCount"], json!(1));

    // 8. Verify live connection test against mock upstream updates SQLite testStatus.
    let (st, test_res) = read_json(
        send_local(
            &app,
            Request::post("/api/providers/conn-ext-1/test")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(test_res["valid"], json!(true));

    // 9. Verify existing /v1/models reflects customModels + aliases + combos + disabledModels!
    let (st, models_res) = read_json(
        send_local(
            &app,
            Request::get("/v1/models")
                .header(header::AUTHORIZATION, format!("Bearer {existing_api_key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ids: Vec<&str> = models_res["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&"ext/existing-model"), "ids={ids:?}");
    assert!(ids.contains(&"existing-combo"), "ids={ids:?}");
    assert!(!ids.contains(&"claude/claude-haiku-4-5-20251001"));

    // 10. Route a chat completion using existing API key + existing alias!
    //     Must inject existing settings.customPrompt, existing providerOverrides header,
    //     compute real USD cost from existing SQLite pricing override ($0.02), and bump totalRequestsLifetime!
    let (st, chat_res) = read_json(
        send_local(
            &app,
            Request::post("/v1/chat/completions")
                .header(header::AUTHORIZATION, format!("Bearer {existing_api_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "existing-alias",
                        "messages": [{ "role": "user", "content": "hello" }],
                        "stream": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "chat failed: {chat_res}");
    assert_eq!(
        chat_res["choices"][0]["message"]["content"],
        json!("compat-ok")
    );

    // Confirm upstream received injected customPrompt + providerOverrides header!
    {
        let cap = captured.lock().unwrap();
        assert_eq!(cap.len(), 1);
        assert_eq!(cap[0].1, "preserved-from-js");
        assert_eq!(
            cap[0].0["messages"][0]["content"],
            json!("EXISTING_9ROUTER_SYSTEM_PROMPT")
        );
    }

    // Give background usage task a moment to commit
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    // 11. Verify USD cost calculation ($0.02 + prior $0.004 = $0.024) & totalRequestsLifetime (42 → 43)!
    let (st, stats) = read_json(
        send_local(
            &app,
            Request::get("/api/usage/stats?period=all")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(stats["totalRequests"], json!(2));
    assert_eq!(
        db.get_meta("totalRequestsLifetime")
            .await
            .unwrap()
            .as_deref(),
        Some("43")
    );
    let total_cost = stats["totalCost"].as_f64().unwrap();
    assert!((total_cost - 0.024).abs() < 1e-6, "cost={total_cost}");

    // 12. Verify requestDetails redacts conversation payloads.
    let (st, rd) = read_json(
        send_local(
            &app,
            Request::get("/api/usage/request-details?page=1&pageSize=10")
                .header(header::COOKIE, &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rd["pagination"]["totalItems"], json!(1));
    assert_eq!(rd["details"][0]["request"], json!({ "redacted": true }));

    // 13. Verify Ollama /api/tags & /v1/images/generations work seamlessly.
    let (st, tags) =
        read_json(send_local(&app, Request::get("/api/tags").body(Body::empty()).unwrap()).await)
            .await;
    assert_eq!(st, StatusCode::OK);
    assert!(tags["models"].is_array());

    let (st, img) = read_json(
        send_local(
            &app,
            Request::post("/v1/images/generations")
                .header(header::AUTHORIZATION, format!("Bearer {existing_api_key}"))
                .body(Body::from(
                    json!({"model": "ext/existing-model", "prompt": "a rust crab"}).to_string(),
                ))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(img["data"][0]["url"], json!("https://img.example/1.png"));

    // 14. Verify GET/POST /api/settings/database round-trip preserves everything (including mitmAlias & pricing).
    let (st, exported) = read_json(
        send_local(
            &app,
            Request::get("/api/settings/database")
                .header(header::COOKIE, &cookie_hdr)
                .header("x-9r-password", "existing-secret-pw")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        exported["mitmAlias"]["cursor"]["gpt-4"],
        json!("ext/existing-model")
    );
    assert_eq!(exported["combos"][0]["name"], json!("existing-combo"));
    assert_eq!(exported["proxyPools"][0]["id"], json!("pool-1"));

    // Restore exported JSON into a brand-new DB and confirm parity!
    let fresh_db = Db::open_in_memory().unwrap();
    fresh_db.import_db(exported).await.unwrap();
    assert_eq!(fresh_db.get_combos().await.unwrap().len(), 1);
    assert_eq!(
        fresh_db
            .get_proxy_pools(Default::default())
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        fresh_db.get_model_aliases().await.unwrap()["existing-alias"],
        json!("ext/existing-model")
    );

    // 15. Verify _meta keys remain 100% compatible for JS 9router!
    assert_eq!(
        db.get_meta("schemaVersion").await.unwrap().as_deref(),
        Some("1")
    );
    assert_eq!(
        db.get_meta("backupSchemaVersion").await.unwrap().as_deref(),
        Some("2")
    );
}

#[tokio::test]
async fn legacy_json_files_and_v1_sqlite_and_dotenv_migrate_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    // 1. Write legacy .env + db.json + usage.json + disabledModels.json + request-details.json
    std::fs::write(
        dir.join(".env"),
        "# existing 9router .env\nINITIAL_PASSWORD=\"from-dotenv-pw\"\nFETCH_CONNECT_TIMEOUT_MS=12345\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("db.json"),
        serde_json::to_string_pretty(&json!({
            "settings": { "requireLogin": false, "comboStrategy": "round-robin" },
            "providerConnections": [{
                "id": "legacy-conn-1",
                "provider": "openai",
                "authType": "apikey",
                "name": "Legacy OpenAI",
                "apiKey": "sk-legacy-123",
                "priority": 1,
                "isActive": true
            }],
            "providerNodes": [{
                "id": "openai-compatible-chat-leg",
                "type": "openai-compatible",
                "name": "Legacy Node",
                "prefix": "leg",
                "apiType": "chat",
                "baseUrl": "https://legacy.example/v1"
            }],
            "proxyPools": [{
                "id": "legacy-pool-1",
                "name": "Legacy Pool",
                "proxyUrl": "http://127.0.0.1:8080",
                "isActive": true
            }],
            "apiKeys": [{
                "id": "legacy-key-1",
                "key": "sk-legacykey1",
                "name": "Legacy Key",
                "isActive": true
            }],
            "combos": [{
                "id": "legacy-combo-1",
                "name": "legacy-combo",
                "models": ["openai/gpt-4o"]
            }],
            "modelAliases": { "fast": "openai/gpt-4o-mini" },
            "customModels": [{ "providerAlias": "openai", "id": "my-ft", "type": "llm" }],
            "pricing": { "openai": { "my-ft": { "input": 1.0, "output": 2.0 } } }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("usage.json"),
        json!({
            "history": [{
                "timestamp": "2026-12-01T00:00:00.000Z",
                "provider": "openai",
                "model": "gpt-4o",
                "cost": 0.12,
                "tokens": { "prompt_tokens": 100, "completion_tokens": 50 }
            }],
            "dailySummary": {
                "2026-12-01": { "requests": 1, "promptTokens": 100, "completionTokens": 50, "cost": 0.12 }
            },
            "totalRequestsLifetime": 99
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("disabledModels.json"),
        json!({ "disabled": { "openai": ["gpt-3.5-turbo"] } }).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("request-details.json"),
        json!({ "records": [{ "id": "leg-rd-1", "timestamp": "2026-12-01T00:00:00.000Z", "provider": "openai", "model": "gpt-4o", "status": "200" }] }).to_string(),
    )
    .unwrap();

    // Load config + open DB → auto-migrates!
    let cli = Cli::try_parse_from(["ninerouter", "--data-dir", dir.to_str().unwrap()]).unwrap();
    let cfg = RuntimeConfig::from_cli(&cli).unwrap();
    assert_eq!(cfg.initial_password(), "from-dotenv-pw");
    assert_eq!(cfg.fetch_connect_timeout.as_millis(), 12345);

    let db = Db::open(&cfg.data_dir).unwrap();
    assert!(dir.join("db").join(".migrated-from-json").exists());
    assert!(!db.get_settings().await.unwrap().require_login());
    assert_eq!(
        db.get_provider_connections(Default::default())
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(db.get_provider_nodes(None).await.unwrap().len(), 1);
    assert_eq!(
        db.get_proxy_pools(Default::default()).await.unwrap().len(),
        1
    );
    assert_eq!(db.get_api_keys().await.unwrap().len(), 1);
    assert_eq!(db.get_combos().await.unwrap().len(), 1);
    assert_eq!(
        db.get_model_aliases().await.unwrap()["fast"],
        json!("openai/gpt-4o-mini")
    );
    assert_eq!(db.get_custom_models().await.unwrap().len(), 1);
    assert_eq!(
        db.get_disabled_models().await.unwrap()["openai"],
        json!(["gpt-3.5-turbo"])
    );
    assert_eq!(db.recent_usage(10).await.unwrap().len(), 1);
    assert_eq!(
        db.get_meta("totalRequestsLifetime")
            .await
            .unwrap()
            .as_deref(),
        Some("99")
    );
    assert!(db
        .get_request_detail_by_id("leg-rd-1")
        .await
        .unwrap()
        .is_some());

    // 2. Also verify upgrading an older v1 SQLite DB (missing newer columns on apiKeys/combos)
    let tmp_v1 = tempfile::tempdir().unwrap();
    let v1_db_dir = tmp_v1.path().join("db");
    std::fs::create_dir_all(&v1_db_dir).unwrap();
    let v1_path = v1_db_dir.join("data.sqlite");
    {
        let c = SqlConnection::open(&v1_path).unwrap();
        c.execute_batch(
            "
            CREATE TABLE _meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO _meta(key, value) VALUES('schemaVersion', '1');
            INSERT INTO _meta(key, value) VALUES('backupSchemaVersion', '1');
            CREATE TABLE apiKeys (
                id TEXT PRIMARY KEY, key TEXT UNIQUE NOT NULL, name TEXT, machineId TEXT,
                isActive INTEGER DEFAULT 1, createdAt TEXT NOT NULL
            );
            INSERT INTO apiKeys(id, key, name, isActive, createdAt) VALUES('k1', 'sk-old1', 'Old Key', 1, '2026-01-01T00:00:00.000Z');
            CREATE TABLE combos (
                id TEXT PRIMARY KEY, name TEXT UNIQUE NOT NULL, models TEXT NOT NULL,
                createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL
            );
            INSERT INTO combos(id, name, models, createdAt, updatedAt) VALUES('c1', 'old-combo', '[\"openai/gpt-4o\"]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            ",
        )
        .unwrap();
    }
    let upgraded = Db::open(tmp_v1.path()).unwrap();
    let keys = upgraded.get_api_keys().await.unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].key, "sk-old1");
    assert!(!keys[0].access.restricted);
    assert_eq!(upgraded.get_combos().await.unwrap().len(), 1);
    assert_eq!(
        upgraded
            .get_meta("backupSchemaVersion")
            .await
            .unwrap()
            .as_deref(),
        Some("2")
    );
    // Confirm pre-schema backup directory was created
    let backups: Vec<_> = std::fs::read_dir(v1_db_dir.join("backups"))
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("schema-1-to-2-")
        })
        .collect();
    assert!(!backups.is_empty(), "expected pre-schema backup directory");
}

#[test]
fn specialized_provider_executors_match_9router_wire_contracts() {
    // Azure OpenAI
    let mut az_creds = Credentials {
        api_key: Some(Secret::new("az-key-1")),
        ..Credentials::default()
    };
    az_creds.provider_specific_data.insert(
        "azureEndpoint".into(),
        json!("https://myorg.openai.azure.com/"),
    );
    az_creds
        .provider_specific_data
        .insert("deployment".into(), json!("prod-gpt4o"));
    az_creds
        .provider_specific_data
        .insert("apiVersion".into(), json!("2024-10-21"));
    az_creds
        .provider_specific_data
        .insert("organization".into(), json!("org-xyz"));
    let az = DefaultExecutor::new("azure");
    assert_eq!(
        az.build_url("gpt-4o", true, 0, &az_creds).unwrap(),
        "https://myorg.openai.azure.com/openai/deployments/prod-gpt4o/chat/completions?api-version=2024-10-21"
    );
    let az_h = az.build_headers(&az_creds, true, "gpt-4o", &json!({}), None);
    assert_eq!(az_h.get("api-key").map(String::as_str), Some("az-key-1"));
    assert_eq!(
        az_h.get("OpenAI-Organization").map(String::as_str),
        Some("org-xyz")
    );
    assert!(az_h.get("Authorization").is_none());

    // Vertex AI
    let mut vx_creds = Credentials {
        access_token: Some(Secret::new("ya29.tok")),
        project_id: Some("my-gcp-proj".to_string()),
        ..Credentials::default()
    };
    vx_creds
        .provider_specific_data
        .insert("location".into(), json!("europe-west4"));
    let vx = DefaultExecutor::new("vertex");
    assert_eq!(
        vx.build_url("gemini-2.5-pro", true, 0, &vx_creds).unwrap(),
        "https://aiplatform.googleapis.com/v1/projects/my-gcp-proj/locations/europe-west4/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );

    // Gemini CLI envelope wrapping
    let gcli = DefaultExecutor::new("gemini-cli");
    let wrapped = gcli.transform_request(
        "gemini-2.5-pro",
        json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
        true,
        &vx_creds,
        "https://cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse",
    );
    assert_eq!(wrapped["project"], json!("my-gcp-proj"));
    assert_eq!(wrapped["model"], json!("gemini-2.5-pro"));
    assert!(wrapped["request"]["contents"].is_array());

    // GitHub Copilot max_completion_tokens & Copilot headers
    let gh_creds = Credentials {
        copilot_token: Some(Secret::new("tid=copilot")),
        ..Credentials::default()
    };
    let gh = DefaultExecutor::new("github");
    let gh_body = gh.transform_request(
        "gpt-5-mini",
        json!({"max_tokens": 256, "reasoning_effort": "none", "messages": []}),
        false,
        &gh_creds,
        "https://api.githubcopilot.com/chat/completions",
    );
    assert_eq!(gh_body["max_completion_tokens"], json!(256));
    assert!(gh_body.get("max_tokens").is_none());
    assert!(gh_body.get("reasoning_effort").is_none());
    let gh_h = gh.build_headers(&gh_creds, true, "gpt-5-mini", &gh_body, None);
    assert_eq!(
        gh_h.get("Authorization").map(String::as_str),
        Some("Bearer tid=copilot")
    );
    assert_eq!(
        gh_h.get("copilot-integration-id").map(String::as_str),
        Some("vscode-chat")
    );

    // Codex normalization: system -> developer & strip rs_/msg_ IDs when store=false
    let cx = DefaultExecutor::new("codex");
    let cx_body = cx.transform_request(
        "gpt-5.3-codex",
        json!({
            "store": false,
            "input": [
                {"id": "msg_123", "role": "system", "content": "rules"},
                {"type": "item_reference", "id": "rs_999"},
                {"id": "fc_456", "role": "user", "content": "hi"}
            ]
        }),
        true,
        &Credentials::default(),
        "https://chatgpt.com/backend-api/codex/responses",
    );
    let inp = cx_body["input"].as_array().unwrap();
    assert_eq!(inp.len(), 2);
    assert_eq!(inp[0]["role"], json!("developer"));
    assert!(inp[0].get("id").is_none());
    assert!(inp[1].get("id").is_none());
}

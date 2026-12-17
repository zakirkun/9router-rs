//! Integration tests for the embedded reference assets (provider/model logos, favicon,
//! PWA icons, backgrounds, i18n literals, service worker, web manifest) and the Rust
//! icon resolver surfaced through `GET /api/public/status`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use ninerouter::auth::machine_id::{MachineIdentity, CLI_TOKEN_HEADER};
use ninerouter::config::RuntimeConfig;
use ninerouter::db::Db;
use ninerouter::executor::HttpClients;
use ninerouter::server::build_router;
use ninerouter::server::icons::{model_icon_url, provider_icon_url};
use ninerouter::state::AppState;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tower::ServiceExt;

fn router() -> (TempDir, Router) {
    let (dir, router, _) = router_with_token();
    (dir, router)
}

fn router_with_token() -> (TempDir, Router, String) {
    let dir = TempDir::new().unwrap();
    let cfg = RuntimeConfig::for_test(dir.path().to_path_buf());
    let db = Db::open(&cfg.data_dir).unwrap();
    let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt).unwrap();
    let token = machine.cli_token();
    let http = HttpClients::from_config(&cfg).unwrap();
    let state = AppState::new(cfg, db, http, machine);
    (dir, build_router(state), token)
}

async fn get(router: &Router, uri: &str) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
    let mut req = Request::get(uri).body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 42001))));
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let cc = resp
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, ct, cc, body)
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(root, &path, out);
        } else {
            out.push(path.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

#[tokio::test]
async fn every_reference_public_asset_is_embedded_byte_for_byte() {
    let (_dir, router) = router();
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let static_root = manifest_dir.join("web").join("static");
    let mut files = Vec::new();
    collect_files(&static_root, &static_root, &mut files);
    assert!(
        files.len() >= 218,
        "expected all reference public assets, found {}",
        files.len()
    );

    // When the reference checkout is present, every one of its public files must ship.
    let reference_public = manifest_dir.join("_reference_9router").join("public");
    if reference_public.is_dir() {
        let mut reference = Vec::new();
        collect_files(&reference_public, &reference_public, &mut reference);
        for rel in &reference {
            assert!(
                static_root.join(rel).is_file(),
                "reference asset not copied: {}",
                rel.display()
            );
        }
    }

    for rel in &files {
        let url = format!("/{}", rel.to_string_lossy().replace('\\', "/"));
        let (st, _, _, body) = get(&router, &url).await;
        assert_eq!(st, StatusCode::OK, "asset not served: {url}");
        assert_eq!(
            body,
            std::fs::read(static_root.join(rel)).unwrap(),
            "asset bytes differ: {url}"
        );
    }
}

#[tokio::test]
async fn brand_assets_have_correct_types_cache_and_404s() {
    let (_dir, router) = router();

    let (st, ct, cc, body) = get(&router, "/providers/openai.png").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert_eq!(cc.as_deref(), Some("public, max-age=86400"));
    assert_eq!(&body[..8], b"\x89PNG\r\n\x1a\n");

    let (st, ct, _, _) = get(&router, "/providers/codewhale.svg").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("image/svg+xml"));

    for (uri, ty) in [
        ("/favicon.svg", "image/svg+xml"),
        ("/favicon.ico", "image/x-icon"),
        ("/icons/icon-192.svg", "image/svg+xml"),
        ("/icons/icon-512.svg", "image/svg+xml"),
        ("/backgrounds/wallpaper-dark.svg", "image/svg+xml"),
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/i18n/literals/vi.json", "application/json"),
    ] {
        let (st, ct, _, _) = get(&router, uri).await;
        assert_eq!(st, StatusCode::OK, "{uri}");
        assert_eq!(ct.as_deref(), Some(ty), "{uri}");
    }

    let (_, _, _, manifest) = get(&router, "/manifest.webmanifest").await;
    let manifest: Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(manifest["short_name"], "9Router");
    assert_eq!(manifest["icons"][0]["src"], "/icons/icon-192.svg");

    // Missing asset paths are real 404s (no SPA HTML masquerading as an image)
    let (st, _, _, _) = get(&router, "/providers/definitely-missing.png").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // SPA routes still fall back to index.html
    let (st, ct, _, _) = get(&router, "/dashboard/providers").await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.unwrap_or_default().starts_with("text/html"));
}

#[test]
fn rust_icon_resolver_matches_reference_aliases() {
    assert_eq!(
        provider_icon_url("openai").as_deref(),
        Some("/providers/openai.png")
    );
    assert_eq!(
        provider_icon_url("chatgpt-web").as_deref(),
        Some("/providers/openai.png")
    );
    assert_eq!(
        provider_icon_url("opencode-zen").as_deref(),
        Some("/providers/opencode.png")
    );
    assert_eq!(
        provider_icon_url("openai-compatible-responses-x1").as_deref(),
        Some("/providers/oai-r.png")
    );
    assert_eq!(
        provider_icon_url("openai-compatible-chat-x1").as_deref(),
        Some("/providers/oai-cc.png")
    );
    assert_eq!(
        provider_icon_url("anthropic-compatible-x1").as_deref(),
        Some("/providers/anthropic-m.png")
    );
    assert_eq!(
        provider_icon_url("codewhale").as_deref(),
        Some("/providers/codewhale.svg")
    );
    assert_eq!(provider_icon_url("no-such-provider-zz"), None);

    // Model-family marks win for aggregators; provider mark otherwise.
    assert_eq!(
        model_icon_url("openrouter", "anthropic/claude-sonnet-4.5").as_deref(),
        Some("/providers/claude.png")
    );
    assert_eq!(
        model_icon_url("openrouter", "google/gemini-2.5-pro").as_deref(),
        Some("/providers/gemini.png")
    );
    assert_eq!(
        model_icon_url("github", "gpt-5").as_deref(),
        Some("/providers/openai.png")
    );
    assert_eq!(
        model_icon_url("groq", "some-unknown-model").as_deref(),
        Some("/providers/groq.png")
    );
}

#[tokio::test]
async fn public_status_exposes_resolved_icons() {
    let (_dir, router, token) = router_with_token();
    let mut seed = Request::post("/api/providers")
        .header(CLI_TOKEN_HEADER, &token)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "provider": "openai", "name": "k1", "apiKey": "sk-test" })
                .to_string(),
        ))
        .unwrap();
    seed.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 42001))));
    let seeded = router.clone().oneshot(seed).await.unwrap();
    assert!(
        seeded.status().is_success(),
        "seed failed: {}",
        seeded.status()
    );

    let (st, _, _, body) = get(&router, "/api/public/status").await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    let providers = v["providers"].as_array().unwrap();
    let openai = providers
        .iter()
        .find(|p| p["id"] == "openai")
        .expect("openai provider summary");
    assert_eq!(openai["icon"], "/providers/openai.png");
    for p in providers {
        assert!(
            p["icon"].is_null()
                || p["icon"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("/providers/")),
            "{p}"
        );
    }
    let models = v["models"].as_array().unwrap();
    let gpt = models
        .iter()
        .find(|m| m["provider"] == "openai" && m["isCombo"] == Value::Bool(false))
        .expect("openai model");
    assert_eq!(gpt["providerIcon"], "/providers/openai.png");
    assert!(gpt["icon"]
        .as_str()
        .is_some_and(|s| s.starts_with("/providers/")));
}

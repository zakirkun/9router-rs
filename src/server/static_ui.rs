//! Static dashboard UI serving (`--static-dir` with SPA fallback) and
//! embedded minimal status page (`rust-embed`).

use crate::state::AppState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::Response;
use rust_embed::Embed;
use std::path::PathBuf;

#[derive(Embed)]
#[folder = "ui/"]
struct EmbeddedUi;

/// Fallback handler serving either files from `--static-dir` (with `index.html`
/// SPA fallback) or the embedded status page from `ui/index.html`.
pub async fn serve_static_or_embedded(State(state): State<AppState>, uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');

    // 1. External static directory when configured
    if let Some(dir) = &state.config.static_dir {
        if let Some(resp) = try_serve_from_dir(dir, raw_path).await {
            return resp;
        }
    }

    // 2. Embedded fallback UI
    let asset_path = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };
    let file = EmbeddedUi::get(asset_path).or_else(|| EmbeddedUi::get("index.html"));
    match file {
        Some(content) => {
            let exact = EmbeddedUi::get(asset_path).is_some();
            let mime = mime_guess::from_path(asset_path).first_or_octet_stream();
            let ct = if exact {
                mime.as_ref().to_string()
            } else {
                "text/html; charset=utf-8".to_string()
            };
            let mut resp = Response::new(Body::from(content.data.into_owned()));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(hv) = HeaderValue::from_str(&ct) {
                resp.headers_mut().insert(header::CONTENT_TYPE, hv);
            }
            let cache_ctrl = if exact && asset_path.starts_with("_app/immutable/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_ctrl));
            resp
        }
        None => {
            let mut resp = Response::new(Body::from("Not Found"));
            *resp.status_mut() = StatusCode::NOT_FOUND;
            resp
        }
    }
}

async fn try_serve_from_dir(dir: &std::path::Path, rel: &str) -> Option<Response> {
    // Reject path traversal components
    let mut candidate = PathBuf::from(dir);
    for comp in std::path::Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(p) => candidate.push(p),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }

    let target = if candidate.is_file() {
        candidate
    } else {
        let index = dir.join("index.html");
        if index.is_file() {
            index
        } else {
            return None;
        }
    };

    let bytes = tokio::fs::read(&target).await.ok()?;
    let mime = mime_guess::from_path(&target).first_or_octet_stream();
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(hv) = HeaderValue::from_str(mime.as_ref()) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    Some(resp)
}

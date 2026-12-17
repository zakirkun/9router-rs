//! Static dashboard UI serving (`--static-dir` with SPA fallback) and the embedded
//! dashboard bundle (`rust-embed` over `ui/`).
//!
//! The bundle includes every reference `public/` asset (provider logos under
//! `/providers/*`, `/favicon.svg|ico`, PWA `/icons/*`, `/backgrounds/*`,
//! `/i18n/literals/*.json`, `/sw.js`) plus `/manifest.webmanifest` (reference
//! `src/app/manifest.js`). Like Next.js `public/`, a missing file-like path (one whose
//! last segment has an extension) is a real `404` instead of the SPA `index.html`.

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

/// True when `rel` (no leading slash) is a file in the embedded dashboard bundle.
pub fn embedded_asset_exists(rel: &str) -> bool {
    EmbeddedUi::get(rel.trim_start_matches('/')).is_some()
}

/// Paths whose last segment carries a file extension are asset requests, never SPA routes.
fn is_file_like(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|seg| {
        seg.rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
    })
}

fn cache_control_for(asset_path: &str) -> &'static str {
    if asset_path.starts_with("_app/immutable/") {
        "public, max-age=31536000, immutable"
    } else if asset_path.starts_with("providers/")
        || asset_path.starts_with("icons/")
        || asset_path.starts_with("backgrounds/")
        || asset_path.starts_with("favicon.")
    {
        "public, max-age=86400"
    } else {
        "no-cache"
    }
}

fn not_found() -> Response {
    let mut resp = Response::new(Body::from("Not Found"));
    *resp.status_mut() = StatusCode::NOT_FOUND;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

fn content_type_for(path: &str) -> String {
    if path.ends_with(".webmanifest") {
        return "application/manifest+json".to_string();
    }
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .as_ref()
        .to_string()
}

/// Fallback handler serving either files from `--static-dir` (with `index.html`
/// SPA fallback) or the embedded status page from `ui/index.html`.
pub async fn serve_static_or_embedded(State(state): State<AppState>, uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');

    // Never serve the SPA index.html for unmatched API endpoints.
    if raw_path == "api"
        || raw_path.starts_with("api/")
        || raw_path == "v1"
        || raw_path.starts_with("v1/")
        || raw_path == "v1beta"
        || raw_path.starts_with("v1beta/")
    {
        return not_found();
    }

    // 1. External static directory when configured
    if let Some(dir) = &state.config.static_dir {
        if let Some(resp) = try_serve_from_dir(dir, raw_path).await {
            return resp;
        }
    }

    // 2. Embedded dashboard bundle
    let asset_path = if raw_path.is_empty() {
        "index.html"
    } else {
        raw_path
    };
    if let Some(content) = EmbeddedUi::get(asset_path) {
        let mut resp = Response::new(Body::from(content.data.into_owned()));
        *resp.status_mut() = StatusCode::OK;
        if let Ok(hv) = HeaderValue::from_str(&content_type_for(asset_path)) {
            resp.headers_mut().insert(header::CONTENT_TYPE, hv);
        }
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control_for(asset_path)),
        );
        return resp;
    }
    if is_file_like(asset_path) {
        return not_found();
    }
    match EmbeddedUi::get("index.html") {
        Some(content) => {
            let mut resp = Response::new(Body::from(content.data.into_owned()));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            resp
        }
        None => not_found(),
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
    } else if is_file_like(rel) {
        // Let the embedded bundle answer (or 404) missing asset paths.
        return None;
    } else {
        let index = dir.join("index.html");
        if index.is_file() {
            index
        } else {
            return None;
        }
    };

    let bytes = tokio::fs::read(&target).await.ok()?;
    let ct = content_type_for(&target.to_string_lossy());
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(hv) = HeaderValue::from_str(&ct) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    Some(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_like_detection() {
        assert!(is_file_like("providers/openai.png"));
        assert!(is_file_like("favicon.svg"));
        assert!(!is_file_like("dashboard/providers"));
        assert!(!is_file_like(""));
        assert!(!is_file_like(".well-known"));
    }

    #[test]
    fn cache_policy_and_manifest_type() {
        assert_eq!(
            cache_control_for("_app/immutable/x.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            cache_control_for("providers/openai.png"),
            "public, max-age=86400"
        );
        assert_eq!(cache_control_for("index.html"), "no-cache");
        assert_eq!(
            content_type_for("manifest.webmanifest"),
            "application/manifest+json"
        );
        assert_eq!(content_type_for("providers/openai.png"), "image/png");
    }
}

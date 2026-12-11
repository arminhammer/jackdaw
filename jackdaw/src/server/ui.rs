//! The web UI, built from `web/` and embedded by the build script. See [`ui`].

use axum::Router;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

// `ASSETS: &[(&str, &[u8])]`: each file of the built UI, by its path.
include!(concat!(env!("OUT_DIR"), "/ui_assets.rs"));

/// The web UI, to merge with [`router`](super::router): the page at `/` and its files under `/_app/`. It reads and
/// changes runs through that router's JSON API on the same origin, so it can do whatever the API allows to whoever can
/// reach it.
///
/// The UI is embedded when the crate is built. A build from a source tree where `web/` has not been built serves a page
/// that says how to build it.
///
/// ```no_run
/// # fn app(control: std::sync::Arc<dyn jackdaw::server::Control>) -> axum::Router {
/// jackdaw::server::router(control).merge(jackdaw::server::ui())
/// # }
/// ```
pub fn ui() -> Router {
    // Only the UI's own paths, so that merging adds no fallback to the router it joins.
    Router::new()
        .route("/", get(|| async { file("index.html") }))
        .route("/favicon.svg", get(|| async { file("favicon.svg") }))
        .route(
            "/_app/{*path}",
            get(|uri: Uri| async move { file(uri.path().trim_start_matches('/')) }),
        )
}

fn file(path: &str) -> Response {
    let Some((_, body)) = ASSETS.iter().find(|(name, _)| *name == path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Files under `immutable/` have their content's hash in their name.
    let cache = if path.starts_with("_app/immutable/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        [
            (header::CONTENT_TYPE, content_type(path)),
            (header::CACHE_CONTROL, cache),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            // Nobody may frame a page with buttons that cancel and delete.
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        *body,
    )
        .into_response()
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    }
}

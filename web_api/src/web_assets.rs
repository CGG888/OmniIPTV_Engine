//! Embedded page assets for `/console`, `/status` and `/assets/*`.
//!
//! The two pages used to live as giant raw strings inside `console_page.rs`
//! (~2197 lines) and `status_page.rs` (~966 lines), which made every UI edit a
//! full-parse of a huge Rust string with no editor/lint support. Their markup,
//! CSS and JS now live as real source files under `assets/` (see
//! `assets/{console,status}/index.html`) and are embedded into the binary at
//! compile time through `rust-embed` — declared in the workspace since the
//! beginning but never actually used until now.

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

/// All files under `web_api/assets/` (relative to `CARGO_MANIFEST_DIR`).
#[derive(RustEmbed)]
#[folder = "assets/"]
pub struct Assets;

/// Serve one embedded asset, or 404 when the path does not exist.
///
/// `no-store` keeps parity with the previous inline pages so an upgraded
/// binary can never show stale CSS/JS from a browser cache.
pub fn file(path: &str) -> Response {
    match Assets::get(path) {
        Some(f) => Response::builder()
            .header("Content-Type", content_type(path))
            .header("Cache-Control", "no-store")
            .body(Body::from(f.data.into_owned()))
            .unwrap(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn content_type(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else {
        "application/octet-stream"
    }
}

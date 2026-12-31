//! Embedded page assets for `/console`, `/status` and `/assets/*`.
//!
//! The two pages used to live as giant raw strings inside `console_page.rs`
//! (~2197 lines) and `status_page.rs` (~966 lines), which made every UI edit a
//! full-parse of a huge Rust string with no editor/lint support. Their markup,
//! CSS and JS now live as real source files under `assets/` (see
//! `assets/{console,status}/index.html`) and are embedded into the binary at
//! compile time through `rust-embed` — declared in the workspace since the
//! beginning but never actually used until now.
//!
//! The console page logic (`/assets/console/console.js`) is additionally split
//! by view into per-feature source fragments under `ui/console/` (NOT part of
//! the embedded `assets/` folder) and reassembled here at compile time, so the
//! browser still receives a single JS file.

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

/// All files under `web_api/assets/` (relative to `CARGO_MANIFEST_DIR`).
#[derive(RustEmbed)]
#[folder = "assets/"]
pub struct Assets;

/// `/assets/console/console.js`, assembled from per-view source fragments under
/// `ui/console/`. File order mirrors the original single-file layout and must
/// not be changed casually — every fragment shares one script scope and the
/// IIFE opens in `00_core.js` and closes in `08_boot.js`.
pub const CONSOLE_JS: &str = concat!(
    include_str!("../ui/console/00_core.js"),
    include_str!("../ui/console/01_channels.js"),
    include_str!("../ui/console/02_settings.js"),
    include_str!("../ui/console/03_netconfig.js"),
    include_str!("../ui/console/04_configfile.js"),
    include_str!("../ui/console/05_import.js"),
    include_str!("../ui/console/06_refresh.js"),
    include_str!("../ui/console/07_player.js"),
    include_str!("../ui/console/08_boot.js"),
    // EPG/logos pane helpers - appended AFTER the IIFE (top-level global scope,
    // deliberately not inside the 00-08 closure).
    include_str!("../ui/console/09_epg.js"),
    // 对外接口 pane helpers - same top-level scope, after 09.
    include_str!("../ui/console/10_interfaces.js"),
    // IPTV interface capture (settings sub-tab) - same top-level scope, after 10.
    include_str!("../ui/console/11_iptv.js"),
    // Multi-operator data model management (settings sub-tab), after 11.
    include_str!("../ui/console/12_portal.js"),
);

/// Serve one embedded asset (or the assembled console script), or 404 when the
/// path does not exist.
///
/// `no-store` keeps parity with the previous inline pages so an upgraded
/// binary can never show stale CSS/JS from a browser cache.
pub fn file(path: &str) -> Response {
    if path == "console/console.js" {
        return response(CONSOLE_JS.as_bytes().to_vec(), path);
    }
    match Assets::get(path) {
        Some(f) => response(f.data.into_owned(), path),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn response(data: Vec<u8>, path: &str) -> Response {
    Response::builder()
        .header("Content-Type", content_type(path))
        .header("Cache-Control", "no-store")
        .body(Body::from(data))
        .unwrap()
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
    } else if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg"
    } else if path.ends_with(".ico") {
        "image/x-icon"
    } else {
        "application/octet-stream"
    }
}

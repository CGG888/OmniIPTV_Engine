//! Outward channel-list exports (console 对外接口 tab).
//!
//! Serves the engine's own channel list to IPTV clients:
//! - `GET /iptv.m3u` — full M3U (`#EXTM3U` with an EPG hint header,
//!   group-title / tvg-id / tvg-logo per channel, play URLs via the engine's
//!   `/stream/<channel-number>` gateway route). `?simple=1` switches to a
//!   minimal playlist (channel name + URL only).
//! - `GET /iptv.m3u8` — alias of `/iptv.m3u` (some players only trust .m3u8).
//! - `GET /iptv.json` — JSON channel list (`name` / `url` / `logo` / `group`
//!   / `tvg`), TVBox-style shells accept this shape.
//!
//! Every endpoint is individually toggleable from the console and returns 404
//! while disabled (settings rows `export_m3u_enabled` / `export_json_enabled`;
//! absent row = enabled). Channel data comes straight from SQLite so the list
//! always reflects what `/api/channels` reports, and stream URLs point at
//! `/stream/<number>` exactly like the built-in player entry points.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::Value;

use crate::m3u_exporter::M3uEntry;
use crate::state::{
    runtime_bool_setting, AppState, KEY_EXPORT_JSON_ENABLED, KEY_EXPORT_M3U_ENABLED,
};

/// One channel row resolved for playlist output.
struct OutChannel {
    number: i64,
    name: String,
    group: Option<String>,
    logo: Option<String>,
    tvg: Option<String>,
}

/// Pick the active source URL out of a stored `sources` JSON array. Prefers the
/// `active_source` index, falls back to the first entry that still has a URL.
fn resolve_active_url(sources_json: &str, active_index: i64) -> Option<String> {
    let arr: Value = serde_json::from_str(sources_json).unwrap_or(Value::Null);
    let arr = arr.as_array()?;
    let idx = if active_index >= 0 && (active_index as usize) < arr.len() {
        active_index as usize
    } else {
        0
    };
    for i in idx..arr.len() {
        if let Some(u) = arr[i].get("url").and_then(|v| v.as_str()) {
            let u = u.trim();
            if !u.is_empty() {
                return Some(u.to_string());
            }
        }
    }
    for item in arr.iter().take(idx) {
        if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
            let u = u.trim();
            if !u.is_empty() {
                return Some(u.to_string());
            }
        }
    }
    None
}

/// Load all logical channels (number order) that currently have an active URL.
async fn load_channels(state: &AppState) -> Vec<OutChannel> {
    let rows: Vec<(i64, String, Option<String>, Option<String>, Option<String>, String, i64)> =
        match sqlx::query_as(
            "SELECT number, name, group_name, logo, epg_channel_id,
                    COALESCE(sources, '[]'), COALESCE(active_source, 0)
             FROM logical_channels ORDER BY number",
        )
        .fetch_all(&state.db)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("playlist export: channel query failed: {}", e);
                return Vec::new();
            }
        };

    rows.into_iter()
        .filter_map(|(number, name, group, logo, tvg, sources, active)| {
            // Only channels with a resolvable active source are listed: the
            // generated URLs go through the engine gateway (`/stream/<number>`)
            // which 404s for channels without an active source.
            resolve_active_url(&sources, active)?;
            Some(OutChannel {
                number,
                name,
                group: group.filter(|g| !g.trim().is_empty()),
                logo: logo.filter(|l| !l.trim().is_empty()),
                tvg: tvg.filter(|t| !t.trim().is_empty()),
            })
        })
        .collect()
}

/// Base URL for absolute links: `?base=` wins, else the request Host header,
/// else the configured public address. Returns "" when nothing is usable
/// (rare; links then stay relative to the playlist location).
fn base_url(headers: &HeaderMap, query: &HashMap<String, String>, state: &AppState) -> String {
    if let Some(b) = query.get("base") {
        let b = b.trim().trim_end_matches('/');
        if !b.is_empty() {
            return b.to_string();
        }
    }
    if let Some(h) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let h = h.trim();
        if !h.is_empty() {
            return format!("http://{}", h);
        }
    }
    let pa = state.public_addr.trim().trim_end_matches('/');
    if pa.is_empty() {
        return String::new();
    }
    if pa.starts_with("http://") || pa.starts_with("https://") {
        pa.to_string()
    } else {
        format!("http://{}", pa)
    }
}

/// Absolute-ify a path/URL against `base` (already-absolute values pass through).
fn abs_url(base: &str, p: &str) -> String {
    if p.starts_with("http://") || p.starts_with("https://") || p.starts_with("//") {
        return p.to_string();
    }
    let p = if p.starts_with('/') { p.to_string() } else { format!("/{}", p) };
    if base.is_empty() {
        p
    } else {
        format!("{}{}", base, p)
    }
}

fn disabled(key: &str) -> Response {
    let body = format!("{{\"error\":\"{}\"}}", key);
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(body))
        .unwrap()
}

/// Build the M3U body (full with EPG-hint header, or minimal with `?simple=1`).
async fn build_m3u(
    state: &AppState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> String {
    let base = base_url(headers, query, state);
    let simple = query.get("simple").map(|s| s == "1").unwrap_or(false);
    let channels = load_channels(state).await;

    if simple {
        let mut out = String::from("#EXTM3U\n");
        for c in &channels {
            out.push_str(&format!(
                "#EXTINF:-1,{}\n{}\n",
                c.name,
                abs_url(&base, &format!("/stream/{}", c.number))
            ));
        }
        return out;
    }

    let epg_hint = abs_url(&base, "/epg.xml");
    let mut out = format!(
        "#EXTM3U url-tvg=\"{}\" x-tvg-url=\"{}\"\n\n",
        epg_hint, epg_hint
    );
    for c in &channels {
        let entry = M3uEntry {
            name: c.name.clone(),
            url: abs_url(&base, &format!("/stream/{}", c.number)),
            logo: c.logo.as_deref().map(|l| abs_url(&base, l)),
            group: c.group.clone(),
            tvg_id: Some(c.tvg.clone().unwrap_or_else(|| c.number.to_string())),
        };
        out.push_str(&entry.to_extinf());
        out.push('\n');
    }
    out
}

/// GET /iptv.m3u — full M3U export (`?simple=1` = minimal). Also mounted at
/// /iptv.m3u8 as an alias for players that only trust the .m3u8 extension.
pub async fn export_m3u(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !runtime_bool_setting(&state.db, KEY_EXPORT_M3U_ENABLED, true).await {
        return disabled("M3U export disabled");
    }
    let body = build_m3u(&state, &headers, &query).await;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/x-mpegurl; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(body))
        .unwrap()
}

/// GET /iptv.json — JSON channel list.
pub async fn export_json(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !runtime_bool_setting(&state.db, KEY_EXPORT_JSON_ENABLED, true).await {
        return disabled("JSON export disabled");
    }
    let base = base_url(&headers, &query, &state);
    let channels = load_channels(&state).await;
    let mut out = Vec::with_capacity(channels.len());
    for c in &channels {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), Value::String(c.name.clone()));
        m.insert(
            "url".into(),
            Value::String(abs_url(&base, &format!("/stream/{}", c.number))),
        );
        if let Some(l) = &c.logo {
            m.insert("logo".into(), Value::String(abs_url(&base, l)));
        }
        if let Some(g) = &c.group {
            m.insert("group".into(), Value::String(g.clone()));
        }
        m.insert(
            "tvg".into(),
            Value::String(c.tvg.clone().unwrap_or_else(|| c.number.to_string())),
        );
        out.push(Value::Object(m));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into())))
        .unwrap()
}

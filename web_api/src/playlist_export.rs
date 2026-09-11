//! Outward channel-list exports (console 对外接口 tab).
//!
//! Serves the engine's own channel list to IPTV clients:
//! - `GET /iptv.m3u` — full M3U (`#EXTM3U` with an EPG hint header,
//!   group-title / tvg-id / tvg-logo per channel entry, play URLs via the
//!   engine gateway). **Every source of a channel is exported as its own
//!   entry** (the current active source first). `?simple=1` switches to a
//!   minimal playlist (channel name + URL only). `?name=indexed` appends a
//!   `1/2/3…` suffix to duplicated channel names so players can tell sources
//!   apart.
//! - `GET /iptv.m3u8` — alias of `/iptv.m3u` (some players only trust .m3u8).
//! - `GET /iptv.json` — JSON channel list (`name` / `url` / `logo` / `group`
//!   / `tvg` / `sources[]`), TVBox-style shells accept this shape.
//!
//! Source URLs are mapped to their engine-equivalent outbound address so every
//! exported entry works from any client that can reach this gateway:
//! - `rtp://<ip:port>` → `http(s)://host/rtp/<ip:port>` (multicast proxy)
//! - `rtsp://…` → `/rtsp/<host:port>/path`, `http://…` → `/http/<host:port>/path`
//!   (existing unicast proxy routes; same mapping `/stream/:id` uses)
//! - `https://…` → handed through as-is (no TLS proxy in the engine)
//!
//! Every endpoint is individually toggleable from the console and returns 404
//! while disabled (settings rows `export_m3u_enabled` / `export_json_enabled`;
//! absent row = enabled). Channel data comes straight from SQLite so the list
//! always reflects what `/api/channels` reports.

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

/// One channel row resolved for playlist output (all its sources kept).
struct OutChannel {
    number: i64,
    name: String,
    group: Option<String>,
    logo: Option<String>,
    tvg: Option<String>,
    /// Raw upstream source URLs, current active source first (deduped).
    urls: Vec<String>,
}

/// Read the raw `url` of each entry in a stored `sources` JSON array.
fn raw_source_urls(sources_json: &str) -> Vec<String> {
    let arr: Value = serde_json::from_str(sources_json).unwrap_or(Value::Null);
    let arr = match arr.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };
    let mut seen: Vec<String> = Vec::new();
    for item in arr {
        if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
            let u = u.trim();
            if !u.is_empty() && !seen.iter().any(|s| s == u) {
                seen.push(u.to_string());
            }
        }
    }
    seen
}

/// Resolve the logo address to export for one channel.
///
/// `logical_channels.logo` always holds the *intent* URL (a remote http(s)
/// logo or a user custom reference such as `/logos/mine.png`) — downloads
/// never rewrite it. The exported value is decided here by mode:
/// - user custom reference (starts with `/`): exported as-is (their file);
/// - remote intent in `local` mode with a matching healthy registry row →
///   the locally hosted `/logos/<file>` address;
/// - anything else (透传 mode, not downloaded yet, registry no longer matches
///   the current intent) → the original remote/intent address.
fn out_logo(
    mode_local: bool,
    intent: Option<String>,
    reg_status: Option<&str>,
    reg_key: Option<&str>,
    reg_src: Option<&str>,
) -> Option<String> {
    let intent = intent?;
    let t = intent.trim();
    if t.is_empty() {
        return None;
    }
    if t.starts_with('/') {
        return Some(t.to_string()); // user custom local reference: passthrough
    }
    let is_http = t.starts_with("http://") || t.starts_with("https://");
    if is_http
        && mode_local
        && reg_status == Some("ok")
        && reg_key.map(|k| !k.is_empty()).unwrap_or(false)
        && reg_src.map(|s| s == t).unwrap_or(false)
    {
        if let Some(k) = reg_key {
            return Some(format!("/logos/{}", k));
        }
    }
    Some(t.to_string())
}

/// Load all logical channels (number order) with at least one source URL.
async fn load_channels(state: &AppState) -> Vec<OutChannel> {
    let mode_local = state.epg_runtime_cfg().logo.mode == "local";
    let rows: Vec<(
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = match sqlx::query_as(
        "SELECT c.number, c.name, c.group_name, c.logo, c.epg_channel_id,
                COALESCE(c.sources, '[]'), COALESCE(c.active_source, 0),
                r.status, r.std_key, r.src_url
         FROM logical_channels c
         LEFT JOIN logo_registry r ON r.channel_pk = c.number
         ORDER BY c.number",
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
        .filter_map(
            |(number, name, group, logo, tvg, sources, active, reg_status, reg_key, reg_src)| {
                let mut urls = raw_source_urls(&sources);
                if urls.is_empty() {
                    return None;
                }
                // Promote the current active source to the front of the playlist.
                let act = if active >= 0 && (active as usize) < urls.len() {
                    active as usize
                } else {
                    0
                };
                if act > 0 {
                    let first = urls.remove(act);
                    urls.insert(0, first);
                }
                let logo_abs = out_logo(
                    mode_local,
                    logo.clone(),
                    reg_status.as_deref(),
                    reg_key.as_deref(),
                    reg_src.as_deref(),
                );
                Some(OutChannel {
                    number,
                    name,
                    group: group.filter(|g| !g.trim().is_empty()),
                    logo: logo_abs.filter(|l| !l.trim().is_empty()),
                    tvg: tvg.filter(|t| !t.trim().is_empty()),
                    urls,
                })
            },
        )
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

fn ensure_host_port(host_part: &str, default_port: u16) -> String {
    if host_part.contains(':') {
        host_part.to_string()
    } else {
        format!("{}:{}", host_part, default_port)
    }
}

/// Lower-cased `host[:port]` authority of a URL (or of a bare `host:port`).
fn url_authority(u: &str) -> Option<String> {
    let t = u.trim();
    let rest = match t.find("://") {
        Some(i) => &t[i + 3..],
        None => t,
    };
    if rest.is_empty() {
        return None;
    }
    let end = rest
        .find(|c: char| c == '/' || c == '?' || c == ' ' || c == '\t')
        .unwrap_or(rest.len());
    let a = &rest[..end];
    if a.is_empty() {
        None
    } else {
        Some(a.to_ascii_lowercase())
    }
}

/// Path (starting with `/`) of a URL.
fn url_path(u: &str) -> String {
    let t = u.trim();
    let rest = match t.find("://") {
        Some(i) => &t[i + 3..],
        None => t,
    };
    match rest.find('/') {
        Some(i) => rest[i..].to_string(),
        None => String::new(),
    }
}

/// Map one raw upstream source URL to the engine-equivalent outbound URL that
/// any gateway-reachable client can play.
///
/// `rtp://` / `udp://` multicast sources become `/rtp/<ip:port>` (the engine
/// multicast proxy; the two schemes are synonyms and the engine also serves the
/// udpxy-compatible `/udp/<ip:port>` spelling). `http://` / `rtsp://` upstreams
/// are normally routed through the
/// engine's unicast proxy paths (`/http/…`, `/rtsp/…`, the same mapping
/// `/stream/:id` 302s to) so remote clients can reach LAN-only upstreams. A
/// source that is **already on this gateway** (same authority as the requested
/// base) or already points at an engine media route (`/rtp/`, `/http/`,
/// `/rtsp/`) is handed through unchanged — wrapping it would produce a doubled
/// `…/http/<host>/rtp/…` path. `https://` always passes through as-is (the
/// engine has no TLS proxy).
fn engine_url(raw: &str, base: &str) -> String {
    let t = raw.trim();
    let lower = t.to_ascii_lowercase();
    // `rtp://` and `udp://` are the same thing for the engine (udpxy/rtp2httpd
    // treat `/rtp/` and `/udp/` alike, and operator playlists use both
    // spellings), so both map to the `/rtp/<ip:port>` multicast proxy — the
    // encapsulation (RTP vs bare TS) is decided per datagram, not by the URL.
    if lower.starts_with("rtp://") || lower.starts_with("udp://") {
        // rtp://[iface@]ip:port[?fcc=<ip>:<port>] → /rtp/<ip:port>[?fcc=…]
        // multicast proxy. The query MUST survive: `?fcc=` is what tells the
        // engine which FCC server to ask for the unicast fast-start burst, and
        // dropping it here silently disabled FCC for every exported playlist.
        // A trailing `$name` (some Chinese playlist styles append the channel
        // name after a `$`) is not part of the URL and is cut off.
        let rest = &t[6..];
        let rest = rest.rsplit('@').next().unwrap_or(rest);
        let (rest, query) = match rest.split_once('?') {
            Some((a, q)) => (a, format!("?{}", q.split('$').next().unwrap_or("").trim())),
            None => (rest.split('$').next().unwrap_or(rest), String::new()),
        };
        let hp = rest
            .split(|c: char| c == '/' || c == '?' || c == ' ' || c == '\t')
            .next()
            .unwrap_or("")
            .trim();
        let has_ip = hp.split(':').next().map(|p| !p.is_empty()).unwrap_or(false);
        if hp.contains(':') && has_ip {
            return abs_url(base, &format!("/rtp/{}{}", hp, query));
        }
    } else if lower.starts_with("https://") {
        // No engine TLS proxy: hand the upstream URL to the client directly.
        return t.to_string();
    } else if lower.starts_with("rtsp://") || lower.starts_with("http://") {
        let same_origin = match (url_authority(base), url_authority(t)) {
            (Some(b), Some(r)) => b == r,
            _ => false,
        };
        let media_path = {
            let p = url_path(t);
            // `/udp/` is the udpxy-compatible alias of `/rtp/`, so an upstream
            // that already points at an engine/gateway media route must be
            // handed through instead of being wrapped again.
            p.starts_with("/rtp/")
                || p.starts_with("/udp/")
                || p.starts_with("/http/")
                || p.starts_with("/rtsp/")
        };
        if same_origin || media_path {
            return t.to_string();
        }
        // Same path shape /stream/:id 302s to (unicast_proxy_location).
        let rest = &t[7..];
        let default_port: u16 = if lower.starts_with("rtsp://") { 554 } else { 80 };
        let (host_part, path_part) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, "/"),
        };
        let host = ensure_host_port(host_part, default_port);
        let prefix = if lower.starts_with("rtsp://") { "/rtsp/" } else { "/http/" };
        return abs_url(base, &format!("{}{}{}", prefix, host, path_part));
    }
    // Unknown/odd shapes: keep the original URL rather than dropping the row.
    if t.starts_with('/') {
        abs_url(base, t)
    } else {
        t.to_string()
    }
}

/// One playlist entry label; with `indexed` a per-source suffix is appended so
/// players can tell duplicated channel names apart.
fn entry_name(name: &str, indexed: bool, pos: usize) -> String {
    if indexed && pos > 0 {
        format!("{} {}", name, pos + 1)
    } else {
        name.to_string()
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
    let indexed = query
        .get("name")
        .map(|s| s == "1" || s == "indexed")
        .unwrap_or(false);
    let channels = load_channels(state).await;

    if simple {
        let mut out = String::from("#EXTM3U\n");
        for c in &channels {
            for (i, url) in c.urls.iter().enumerate() {
                out.push_str(&format!(
                    "#EXTINF:-1,{}\n{}\n",
                    entry_name(&c.name, indexed, i),
                    engine_url(url, &base)
                ));
            }
        }
        return out;
    }

    let epg_hint = abs_url(&base, "/epg.xml");
    let mut out = format!(
        "#EXTM3U url-tvg=\"{}\" x-tvg-url=\"{}\"\n\n",
        epg_hint, epg_hint
    );
    for c in &channels {
        for (i, url) in c.urls.iter().enumerate() {
            let entry = M3uEntry {
                name: entry_name(&c.name, indexed, i),
                url: engine_url(url, &base),
                logo: c.logo.as_deref().map(|l| abs_url(&base, l)),
                group: c.group.clone(),
                tvg_id: Some(c.tvg.clone().unwrap_or_else(|| c.number.to_string())),
            };
            out.push_str(&entry.to_extinf());
            out.push('\n');
        }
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

/// GET /iptv.json — JSON channel list (active source first in `sources[]`).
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
        let mapped: Vec<String> = c.urls.iter().map(|u| engine_url(u, &base)).collect();
        m.insert(
            "url".into(),
            Value::String(mapped.first().cloned().unwrap_or_default()),
        );
        m.insert(
            "sources".into(),
            Value::Array(mapped.into_iter().map(Value::String).collect()),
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

#[cfg(test)]
mod tests {
    use super::engine_url;

    const BASE: &str = "http://192.168.1.1:8080";

    #[test]
    fn multicast_source_maps_to_the_engine_proxy() {
        assert_eq!(
            engine_url("rtp://239.76.253.150:9000", BASE),
            "http://192.168.1.1:8080/rtp/239.76.253.150:9000"
        );
        // udp:// is the udpxy-compatible synonym of rtp://.
        assert_eq!(
            engine_url("udp://239.76.253.150:9000", BASE),
            "http://192.168.1.1:8080/rtp/239.76.253.150:9000"
        );
    }

    #[test]
    fn fcc_parameter_survives_the_rewrite() {
        // 湖南电信: the exported URL must keep ?fcc= or players never get the
        // unicast fast-start burst (the engine does the FCC work).
        assert_eq!(
            engine_url("rtp://239.76.253.150:9000?fcc=124.232.149.47:15970", BASE),
            "http://192.168.1.1:8080/rtp/239.76.253.150:9000?fcc=124.232.149.47:15970"
        );
        // The interface prefix is engine-side configuration, so it is dropped —
        // but the query still travels with the address.
        assert_eq!(
            engine_url(
                "rtp://eth2@239.76.253.150:9000?fcc=124.232.149.47:15970",
                BASE
            ),
            "http://192.168.1.1:8080/rtp/239.76.253.150:9000?fcc=124.232.149.47:15970"
        );
        // A `$name` suffix is playlist decoration, not part of the URL.
        assert_eq!(
            engine_url("rtp://239.76.253.150:9000?fcc=1.2.3.4:9$组播超高清", BASE),
            "http://192.168.1.1:8080/rtp/239.76.253.150:9000?fcc=1.2.3.4:9"
        );
    }

    #[test]
    fn unicast_sources_keep_their_query() {
        assert_eq!(
            engine_url("http://10.0.0.5:8080/a.ts?playseek=1", BASE),
            "http://192.168.1.1:8080/http/10.0.0.5:8080/a.ts?playseek=1"
        );
    }

    #[test]
    fn already_engine_shaped_urls_pass_through() {
        let already = "http://192.168.1.1:8080/rtp/239.76.253.150:9000?fcc=1.2.3.4:9";
        assert_eq!(engine_url(already, BASE), already);
        let upstream_proxy = "http://12.12.12.254:8090/rtp/239.76.253.150:9000?fcc=1.2.3.4:9";
        assert_eq!(engine_url(upstream_proxy, BASE), upstream_proxy);
    }
}

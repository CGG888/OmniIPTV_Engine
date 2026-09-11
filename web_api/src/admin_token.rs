//! Admin-token gate (`[server] admin_token_mode`).
//!
//! Three modes (the value is validated by `Settings::validate`):
//!
//! | mode    | what needs the token                                                     |
//! |---------|--------------------------------------------------------------------------|
//! | `off`   | nothing (default; exactly the pre-existing behaviour)                     |
//! | `write` | every mutating method, plus the sensitive reads (`/api/config*`, `/api/logs*`, `/api/diag*`, `/api/status`, `/api/settings`, `/api/plugins*`) |
//! | `all`   | every route except the public set below                                   |
//!
//! The **public set** is never gated, whatever the mode: playback and export
//! routes a player, TV or M3U list depends on (`/stream/*`, `/rtp/*`, `/udp/*`,
//! `/live/*`, `/rtsp/*`, `/http/*`, `/iptv.m3u`, `/iptv.m3u8`, `/iptv.json`,
//! `/epg`, `/epg.xml`, `/epg.xml.gz`, `/logos/*`), the embedded assets
//! (`/assets/*`, `/favicon.ico`) and `/api/health` (deployment probes).
//!
//! The token may arrive in any of three places (first hit wins):
//!
//! 1. the query string: `?admin_token=<token>`,
//! 2. a cookie: `omniiptv_admin_token=<token>` — what the console sets, so its
//!    `fetch` calls and the `/ws` socket authenticate without extra plumbing,
//! 3. a user-agent marker: `OMNITOKEN/<token>` (rtp2httpd-compatible style).
//!
//! Every source is **stripped before anything is forwarded upstream** (see
//! `strip_query_token` / `strip_user_agent_token`), so an operator never sees
//! the engine's admin secret. Comparison is constant-time.

use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::json;

use crate::state::AppState;

/// Cookie carrying the token (set from the console).
pub const COOKIE_NAME: &str = "omniiptv_admin_token";
/// Query parameter carrying the token.
pub const QUERY_PARAM: &str = "admin_token";
/// User-Agent marker prefix carrying the token.
pub const UA_PREFIX: &str = "OMNITOKEN/";

/// Gate mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Write,
    All,
}

impl Mode {
    /// Unknown values fall back to `Off`; `Settings::validate` refuses them at
    /// startup, so this is only a defensive default.
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "write" => Mode::Write,
            "all" => Mode::All,
            _ => Mode::Off,
        }
    }
}

/// The live gate: mode + expected token.
#[derive(Debug, Clone)]
pub struct AdminToken {
    mode: Mode,
    token: String,
}

impl AdminToken {
    pub fn new(mode: Mode, token: &str) -> Self {
        Self {
            mode,
            token: token.to_string(),
        }
    }

    /// Does this request have to carry the token?
    pub fn gate(&self, method: &Method, path: &str) -> bool {
        if self.mode == Mode::Off || is_public(path) {
            return false;
        }
        match self.mode {
            Mode::Off => false,
            Mode::Write => is_mutating(method) || is_sensitive_read(path),
            Mode::All => true,
        }
    }

    /// Does the request carry the right token?
    ///
    /// A pure credential check: whether the token is *required* is
    /// [`AdminToken::gate`]'s decision (mode- and path-dependent), so this stays
    /// independent of the mode.
    pub fn authorize(&self, headers: &HeaderMap, query: Option<&str>) -> bool {
        if self.token.is_empty() {
            return false;
        }
        let presented = query
            .and_then(token_from_query)
            .or_else(|| {
                headers
                    .get(axum::http::header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(token_from_cookie)
            })
            .or_else(|| {
                headers
                    .get(axum::http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .and_then(token_from_user_agent)
            });
        match presented {
            Some(presented) => constant_time_eq(&self.token, &presented),
            None => false,
        }
    }
}

/// Build the gate described by the loaded settings.
pub fn from_settings(state: &AppState) -> AdminToken {
    AdminToken::new(
        Mode::parse(&state.settings.server.admin_token_mode),
        state.settings.server.admin_token.as_deref().unwrap_or(""),
    )
}

/// Middleware body: `Some(response)` when the request must be refused.
pub fn reject(state: &AppState, req: &axum::http::Request<axum::body::Body>) -> Option<axum::response::Response> {
    let gate = from_settings(state);
    let path = req.uri().path();
    if !gate.gate(req.method(), path) {
        return None;
    }
    if gate.authorize(req.headers(), req.uri().query()) {
        return None;
    }
    tracing::warn!("admin token refused for {} {}", req.method(), path);
    Some(unauthorized(path))
}

/// 401 answer: JSON for the API, plain text for pages.
fn unauthorized(path: &str) -> axum::response::Response {
    let hint = format!(
        "admin token required ({QUERY_PARAM}= query parameter, {COOKIE_NAME} cookie, or User-Agent: {UA_PREFIX}<token>)"
    );
    if path.starts_with("/api/") {
        let mut response = axum::response::Response::new(axum::body::Body::from(
            json!({ "success": false, "error": hint }).to_string(),
        ));
        *response.status_mut() = StatusCode::UNAUTHORIZED;
        response.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        response
    } else {
        let mut response = axum::response::Response::new(axum::body::Body::from(format!("{hint}\n")));
        *response.status_mut() = StatusCode::UNAUTHORIZED;
        response
    }
}

/// Routes that stay reachable without a token (players, exports, assets).
fn is_public(path: &str) -> bool {
    const PREFIXES: [&str; 12] = [
        "/stream/",
        "/rtp/",
        "/udp/",
        "/live/",
        "/rtsp/",
        "/http/",
        "/logos/",
        "/assets/",
        "/epg.xml",
        "/iptv.",
        "/api/health",
        "/favicon.ico",
    ];
    const EXACT: [&str; 3] = ["/epg", "/rtp", "/udp"];
    PREFIXES.iter().any(|p| path.starts_with(p)) || EXACT.contains(&path)
}

fn is_mutating(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// Reads that expose configuration, logs or live viewer data.
fn is_sensitive_read(path: &str) -> bool {
    const PREFIXES: [&str; 5] = [
        "/api/config",
        "/api/logs",
        "/api/diag",
        "/api/settings",
        "/api/plugins",
    ];
    PREFIXES.iter().any(|p| path.starts_with(p)) || path == "/api/status"
}

/// `?admin_token=<token>` (case-insensitive parameter name).
pub fn token_from_query(query: &str) -> Option<String> {
    let query = query.strip_prefix('?').unwrap_or(query);
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if key.eq_ignore_ascii_case(QUERY_PARAM) && !value.is_empty() {
            Some(percent_decode(value))
        } else {
            None
        }
    })
}

/// `Cookie: omniiptv_admin_token=<token>` (`Cookie` values are never
/// percent-encoded by browsers, but decode defensively).
pub fn token_from_cookie(cookie_header: &str) -> Option<String> {
    cookie_header.split(';').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        if name.trim() == COOKIE_NAME {
            let value = percent_decode(value.trim());
            if value.is_empty() {
                None
            } else {
                Some(value)
            }
        } else {
            None
        }
    })
}

/// `User-Agent: … OMNITOKEN/<token> …` — the token ends at the first space,
/// `;` or `/`.
pub fn token_from_user_agent(user_agent: &str) -> Option<String> {
    let idx = user_agent.find(UA_PREFIX)? + UA_PREFIX.len();
    let token: String = user_agent[idx..]
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != ';' && *c != '/')
        .collect();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Remove the engine's `admin_token` parameter from a query.
///
/// Returns `None` when there was nothing to remove (so the caller can keep the
/// original bytes), otherwise the rebuilt query without the parameter.
pub fn strip_query_token(query: &str) -> Option<String> {
    let (prefix, body) = match query.strip_prefix('?') {
        Some(body) => ("?", body),
        None => ("", query),
    };
    if !body
        .split('&')
        .any(|pair| pair.split_once('=').is_some_and(|(k, _)| k.eq_ignore_ascii_case(QUERY_PARAM)))
    {
        return None;
    }
    let kept: Vec<&str> = body
        .split('&')
        .filter(|pair| {
            !pair
                .split_once('=')
                .is_some_and(|(k, _)| k.eq_ignore_ascii_case(QUERY_PARAM))
        })
        .collect();
    Some(format!("{}{}", prefix, kept.join("&")))
}

/// Remove the `OMNITOKEN/<token>` marker from a `User-Agent` value.
pub fn strip_user_agent_token(user_agent: &str) -> String {
    let Some(idx) = user_agent.find(UA_PREFIX) else {
        return user_agent.to_string();
    };
    let end = idx
        + UA_PREFIX.len()
        + user_agent[idx + UA_PREFIX.len()..]
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != ';' && *c != '/')
            .count();
    let mut out = String::with_capacity(user_agent.len());
    out.push_str(user_agent[..idx].trim_end());
    out.push_str(&user_agent[end..]);
    out.trim().to_string()
}

/// Percent-decode `%XX` only (`+` stays a plus, like the seek rewrite).
fn percent_decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Compare two secrets without an early exit on the first differing byte.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            let name = axum::http::HeaderName::from_bytes(name.as_bytes()).expect("name");
            map.insert(name, axum::http::HeaderValue::from_str(value).expect("value"));
        }
        map
    }

    #[test]
    fn off_mode_gates_nothing() {
        let gate = AdminToken::new(Mode::Off, "s3cret");
        assert!(!gate.gate(&Method::POST, "/api/channels"));
        assert!(!gate.gate(&Method::GET, "/api/config"));
        // `authorize` is a pure credential check — it is only consulted for a
        // request that `gate` already flagged, so it stays mode-independent.
        assert!(gate.authorize(&headers(&[]), Some("admin_token=s3cret")));
        assert!(!gate.authorize(&headers(&[]), Some("admin_token=wrong")));
    }

    #[test]
    fn write_mode_gates_writes_and_sensitive_reads_only() {
        let gate = AdminToken::new(Mode::Write, "s3cret");
        for path in ["/api/channels", "/api/import/m3u", "/api/config/file"] {
            assert!(gate.gate(&Method::POST, path), "{path} must be gated");
        }
        assert!(gate.gate(&Method::DELETE, "/api/logs"));
        assert!(gate.gate(&Method::PATCH, "/api/channels/1"));
        assert!(gate.gate(&Method::GET, "/api/config"));
        assert!(gate.gate(&Method::GET, "/api/diag"));
        assert!(gate.gate(&Method::GET, "/api/status"));
        // Reads that a player or a monitor needs stay open.
        for path in ["/api/health", "/api/channels", "/api/epg/match", "/api/metrics"] {
            assert!(!gate.gate(&Method::GET, path), "{path} must stay open");
        }
        for path in ["/iptv.m3u", "/stream/1", "/rtp/239.1.1.1:1234", "/http/a/b.ts"] {
            assert!(!gate.gate(&Method::GET, path), "{path} must stay open");
        }
    }

    #[test]
    fn all_mode_gates_everything_but_the_public_set() {
        let gate = AdminToken::new(Mode::All, "s3cret");
        assert!(gate.gate(&Method::GET, "/api/channels"));
        assert!(gate.gate(&Method::GET, "/console"));
        assert!(gate.gate(&Method::GET, "/ws"));
        for path in [
            "/iptv.m3u8",
            "/iptv.json",
            "/epg",
            "/epg.xml.gz",
            "/logos/cctv1.png",
            "/assets/console/console.js",
            "/api/health",
        ] {
            assert!(!gate.gate(&Method::GET, path), "{path} must stay public");
        }
    }

    #[test]
    fn token_sources_are_all_accepted() {
        let gate = AdminToken::new(Mode::All, "s3cret");
        assert!(gate.authorize(&headers(&[]), Some("a=1&admin_token=s3cret")));
        assert!(gate.authorize(
            &headers(&[("cookie", "other=1; omniiptv_admin_token=s3cret")]),
            None
        ));
        assert!(gate.authorize(
            &headers(&[("user-agent", "VLC/3.0 OMNITOKEN/s3cret")]),
            None
        ));
        assert!(!gate.authorize(&headers(&[]), Some("admin_token=wrong")));
        assert!(!gate.authorize(&headers(&[]), None));
        // A token with a different length must not pass either.
        assert!(!gate.authorize(&headers(&[]), Some("admin_token=s3crets")));
    }

    #[test]
    fn token_never_travels_upstream() {
        assert_eq!(
            strip_query_token("?playseek=1&admin_token=s3cret&x=2").as_deref(),
            Some("?playseek=1&x=2")
        );
        assert_eq!(strip_query_token("a=1"), None);
        assert_eq!(
            strip_query_token("admin_token=s3cret").as_deref(),
            Some("")
        );
        assert_eq!(
            strip_user_agent_token("VLC/3.0 OMNITOKEN/s3cret TZ/UTC+8"),
            "VLC/3.0 TZ/UTC+8"
        );
        assert_eq!(strip_user_agent_token("VLC/3.0"), "VLC/3.0");
    }
}

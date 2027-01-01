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
//! - `GET /iptv.txt` — plain-text live list (`频道名,URL`; optional
//!   `分组名,#genre#` headers, `?group=0` disables them). TXT cannot carry
//!   catch-up/logo/EPG fields, so those are documented as M3U/JSON-only.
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

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::Value;

use crate::admin_token::{self, AdminToken};
use crate::m3u_exporter::M3uEntry;
use crate::playback_catalog::{CatalogSnapshot, PlaybackSource, SourceKind};
use crate::state::{
    runtime_bool_setting, runtime_string_setting, AppState, DEFAULT_EXPORT_LABEL_TEMPLATE,
    KEY_EXPORT_JSON_ENABLED, KEY_EXPORT_JSON_PLAY_ENABLED, KEY_EXPORT_LABEL_ENABLED,
    KEY_EXPORT_LABEL_TEMPLATE, KEY_EXPORT_M3U_ENABLED, KEY_EXPORT_M3U_PLAY_ENABLED,
    KEY_EXPORT_TXT_ENABLED, KEY_EXPORT_TXT_PLAY_ENABLED,
};
use omni_core_logic::channel_manager::SourceType;

/// One stored source resolved for playlist output: its URL plus the catch-up
/// metadata the playlist declared for it.
#[derive(Debug, Clone)]
struct OutSource {
    url: String,
    /// Resolved operator code (`telecom`/`mobile`/`unicast`/`cable`/`other`)
    /// used by the export quality label `{operator}` placeholder. Empty for
    /// manual/untagged sources.
    operator: String,
    /// Explicit source family (P1); legacy JSON without the key infers it from
    /// the URL in [`raw_sources`].
    source_type: SourceType,
    /// `$`-suffix the export appends to the URL line (`组播-HD-50fps`,
    /// `单播-UHD-50fps`, …). Written by the IPTV-interface capture; absent on
    /// manually imported sources, which therefore keep a bare URL.
    tag: Option<String>,
    catchup: Option<String>,
    catchup_source: Option<String>,
    catchup_days: Option<u32>,
    /// Explicit capability declaration (P1-4): `Some(false)` suppresses catch-up
    /// export/badge even when a template or fallback exists.
    catchup_supported: Option<bool>,
    /// Operator's own replay window in days (P1-4 diagnostics; export still
    /// advertises `catchup_days` with the weekly floor).
    catchup_window_days: Option<u32>,
    /// Unrecognised `#EXTINF` attributes preserved from the import (`tvg-source`,
    /// …); exported back so a round-trip does not drop them.
    extra: BTreeMap<String, String>,
}

/// One channel row resolved for playlist output (all its sources kept).
struct OutChannel {
    number: i64,
    name: String,
    group: Option<String>,
    logo: Option<String>,
    tvg: Option<String>,
    /// Sources, current active source first (deduped by URL).
    sources: Vec<OutSource>,
}

/// Can this source URL carry an operator catch-up request?
///
/// Only unicast HTTP/HTTPS/RTSP endpoints accept a time window — a multicast
/// (`rtp://` / `udp://`) live source cannot replay anything, so a catch-up tag
/// on it would advertise a capability that does not exist.
pub fn is_unicast_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("https://") || u.starts_with("rtsp://")
}

/// Is this live URL a multicast endpoint, whatever scheme it is written in?
///
/// Covers native `rtp://` / `udp://` and the gateway HTTP spelling
/// `http://host:port/rtp/<group>:<port>` (also `/udp/`, `/live/`). A replay
/// request must never be routed to such a source: the multicast front server
/// has no past window (it answers 409), so channel catch-up must come from the
/// channel's unicast source.
pub(crate) fn is_multicast_live_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("rtp://")
        || u.starts_with("udp://")
        || omni_core_network::parse_multicast_addr(url.trim()).is_some()
}

/// Can the engine actually put itself in the path of this live URL?
///
/// `http://` and `rtsp://` are proxied (`/http/<host:port>/…`, `/rtsp/…`), so a
/// catch-up window appended to them reaches the proxy and gets rewritten. An
/// `https://` source is handed to the player **as-is** (no TLS proxy): the
/// engine is not in the path, so it cannot rewrite the window, count the play
/// or show it on `/status` — a catch-up badge on it would be a promise nothing
/// fulfils (D2). Export and console badge both require this.
pub fn engine_proxies_source(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("http://") || u.starts_with("rtsp://")
}

/// Read each entry of a stored `sources` JSON array (URL + catch-up metadata).
fn raw_sources(sources_json: &str) -> Vec<OutSource> {
    let arr: Value = serde_json::from_str(sources_json).unwrap_or(Value::Null);
    let arr = match arr.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };
    let mut seen: Vec<OutSource> = Vec::new();
    for item in arr {
        if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
            let u = u.trim();
            if u.is_empty() || seen.iter().any(|s| s.url == u) {
                continue;
            }
            let text = |key: &str| {
                item.get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
            };
            seen.push(OutSource {
                operator: text("operator").unwrap_or_default(),
                url: u.to_string(),
                source_type: item
                    .get("source_type")
                    .and_then(|v| v.as_str())
                    .and_then(SourceType::parse)
                    .unwrap_or_else(|| SourceType::infer(u)),
                // The capture stores the quality tag under `extra.tag` (it
                // travels as a `tag=` EXTINF attribute through the importer);
                // accept a flat `tag` too so hand-written sources keep working.
                tag: item
                    .get("extra")
                    .and_then(|e| e.get("tag"))
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("tag").and_then(|v| v.as_str()))
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string),
                catchup: text("catchup"),
                catchup_source: text("catchup_source"),
                catchup_days: item
                    .get("catchup_days")
                    .and_then(|v| v.as_u64())
                    .map(|d| d.min(u32::MAX as u64) as u32),
                catchup_supported: item.get("catchup_supported").and_then(|v| v.as_bool()),
                catchup_window_days: item
                    .get("catchup_window_days")
                    .and_then(|v| v.as_u64())
                    .map(|d| d.min(u32::MAX as u64) as u32),
                extra: item
                    .get("extra")
                    .and_then(|e| e.as_object())
                    .map(|o| {
                        o.iter()
                            .filter_map(|(k, v)| {
                                // Probe/label fields are engine metadata, not
                                // EXTINF attributes: never export them inline.
                                if matches!(
                                    k.as_str(),
                                    "tag"
                                        | "quality"
                                        | "portal_tag"
                                        | "width"
                                        | "height"
                                        | "codec"
                                        | "fps"
                                ) {
                                    return None;
                                }
                                v.as_str().map(|s| (k.clone(), s.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            });
        }
    }
    seen
}

/// Resolve the logo address to export for one channel.
///
/// `logical_channels.logo` holds the *intent* URL (a remote http(s) logo or a
/// user custom reference such as `/logos/mine.png`) — downloads never rewrite
/// it. Index-matched channels store their winning upstream URL there as well
/// (adopted by the download pass); legacy rows that only have a healthy
/// registry row still export their downloaded logo. The exported value is:
/// - user custom reference (starts with `/`): exported as-is (their file);
/// - remote intent in `local` mode with a matching healthy registry row →
///   the locally hosted `/logos/<file>` address;
/// - no/empty intent but a registry row → `/logos/<file>` in local mode when
///   the download succeeded, otherwise the registry `src_url`;
/// - anything else (透传 mode, not downloaded yet, registry no longer matches
///   the current intent) → the original remote/intent address.
fn out_logo(
    mode_local: bool,
    intent: Option<String>,
    reg_status: Option<&str>,
    reg_key: Option<&str>,
    reg_src: Option<&str>,
) -> Option<String> {
    let t = intent.as_deref().unwrap_or("").trim();
    if !t.is_empty() {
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
        return Some(t.to_string());
    }
    let key = reg_key.filter(|k| !k.is_empty());
    if mode_local && reg_status == Some("ok") {
        if let Some(k) = key {
            return Some(format!("/logos/{}", k));
        }
    }
    reg_src
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string)
}

/// Group priority of the canonical playlist order (2026-12-24):
/// 央视 → 卫视 → 4K频道 → 央视网台 → 付费频道 → 少儿频道 → 教育频道 →
/// 体育频道 → 地方台. Legacy labels from earlier auto-group versions are
/// mapped into the nearest new block so hand-imported channels keep a sensible
/// position (the regional buckets 广州频道/深圳频道/地方频道 collapse to 地方台).
fn group_rank(group: Option<&str>) -> u8 {
    match group.unwrap_or("").trim() {
        "央视" => 0,
        "卫视" => 1,
        "4K频道" => 2,
        "央视网台" => 3,
        "付费频道" => 4,
        "少儿频道" | "少儿" => 5,
        "教育频道" => 6,
        "体育频道" => 7,
        "地方台" | "地方频道" | "广东本地" | "广州频道" | "深圳频道" => 8,
        _ => 9,
    }
}

/// `(channel number, sub order)` of a CCTV channel name. Accepts both
/// `CCTV-5`/`CCTV5` spellings and keeps `+` distinct from the base channel:
/// `CCTV-5` / `CCTV5体育` → `(5, 0)`, `CCTV-5+` / `CCTV5+体育高清-测试` →
/// `(5, 1)`, `CCTV-4K` / `CCTV4K` → `(4, 2)`; `None` for non-CCTV names.
/// The suffix after the number is ignored, so `CCTV-4中文国际欧洲` sorts as 4.
fn cctv_key(name: &str) -> Option<(u32, u8)> {
    let trimmed = name.trim();
    if trimmed.len() < 4 || !trimmed.is_char_boundary(4) {
        return None;
    }
    if !trimmed[..4].eq_ignore_ascii_case("CCTV") {
        return None;
    }
    let rest = trimmed[4..].trim_start_matches(['-', ' ', '\t']);
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let num: u32 = digits.parse().ok()?;
    let tail = rest[digits.len()..].trim_start();
    let is_uhd = tail
        .get(..2)
        .is_some_and(|p| p.eq_ignore_ascii_case("4K") || p.eq_ignore_ascii_case("8K"));
    let sub = if tail.starts_with(['+', '＋']) {
        1
    } else if tail.starts_with(['K', 'k']) || is_uhd {
        2
    } else {
        0
    };
    Some((num, sub))
}

/// Canonical playlist order: group rank first, then the CCTV channel number,
/// then the stored channel number (first-seen order, which keeps the operator's
/// ordering inside every other group stable).
fn sort_channels(channels: &mut [OutChannel]) {
    channels.sort_by(|a, b| {
        group_rank(a.group.as_deref())
            .cmp(&group_rank(b.group.as_deref()))
            .then_with(|| match (cctv_key(&a.name), cctv_key(&b.name)) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.number.cmp(&b.number),
            })
            .then_with(|| a.number.cmp(&b.number))
            .then_with(|| a.name.cmp(&b.name))
    });
}

/// Select the sources effective for one optional region.
///
/// Untagged sources are legacy/global and remain visible everywhere. Scoped
/// sources are selected by the service region of the account that supplied
/// them, not by the playlist's origin region; rows stored before service
/// regions existed fall back to `region`. When the stored active source
/// is unavailable for the requested region, the first surviving source (the
/// official one, given importer ordering) becomes active; another region's
/// source is never leaked as a fallback.
fn playlist_sources(sources_json: &str, active: i64, region: Option<&str>) -> Vec<OutSource> {
    let filter = ExportFilter {
        region: region.map(str::trim).filter(|r| !r.is_empty()).map(str::to_string),
        ..Default::default()
    };
    playlist_sources_filtered(sources_json, active, &filter, &HashMap::new())
}

/// Optional export filter. Empty fields mean "no restriction"; the legacy
/// `region` keeps its historical semantics (untagged sources stay visible),
/// while the newer operator/profile/province/city filters exclude sources that
/// carry no matching metadata unless `include_untagged` is set.
#[derive(Debug, Clone, Default)]
struct ExportFilter {
    region: Option<String>,
    operator: Option<String>,
    profile: Option<String>,
    province: Option<String>,
    city: Option<String>,
    line: Option<String>,
    include_untagged: bool,
}

impl ExportFilter {
    fn from_query(query: &HashMap<String, String>) -> Self {
        let get_upper = |key: &str| {
            query
                .get(key)
                .map(|s| s.trim().to_ascii_uppercase())
                .filter(|s| !s.is_empty())
        };
        let get_lower = |key: &str| {
            query
                .get(key)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
        };
        Self {
            region: get_upper("region"),
            operator: get_lower("operator"),
            profile: get_lower("profile").or_else(|| get_lower("portal")),
            province: get_upper("province"),
            city: get_upper("city"),
            line: query
                .get("line")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            include_untagged: query
                .get("include_untagged")
                .map(|s| matches!(s.trim(), "1" | "true" | "yes"))
                .unwrap_or(false),
        }
    }

    fn is_full(&self) -> bool {
        self.region.is_none()
            && self.operator.is_none()
            && self.profile.is_none()
            && self.province.is_none()
            && self.city.is_none()
            && self.line.is_none()
    }
}

#[derive(Debug, Clone, Default)]
struct IfaceMeta {
    profile: String,
    operator: String,
    province: String,
    city: String,
    service_region: String,
    line_id: i64,
    line_key: String,
}

fn iface_meta_from_item(item: &Value) -> IfaceMeta {
    let text = |key: &str| {
        item.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    IfaceMeta {
        profile: text("profile_id"),
        operator: text("operator"),
        province: text("province_code"),
        city: text("city_code"),
        service_region: text("service_region"),
        line_id: item.get("line_id").and_then(|v| v.as_i64()).unwrap_or(0),
        line_key: text("line_key"),
    }
}

fn playlist_sources_filtered(
    sources_json: &str,
    active: i64,
    filter: &ExportFilter,
    ifaces: &HashMap<i64, IfaceMeta>,
) -> Vec<OutSource> {
    if filter.is_full() {
        // Full export keeps every source (no metadata requirement), but still
        // resolves the owner interface's operator so the unified quality tag
        // can render `$电信-组播-HD` even for legacy sources without direct
        // operator metadata.
        let mut arr: Vec<Value> = serde_json::from_str(sources_json).unwrap_or_default();
        for item in &mut arr {
            let meta = iface_meta_from_item(item);
            let owner_iface = item
                .get("owner")
                .and_then(|v| v.as_str())
                .and_then(|s| s.strip_prefix("interface:"))
                .and_then(|s| s.parse::<i64>().ok())
                .and_then(|id| ifaces.get(&id));
            let direct = meta.operator.trim();
            let op = if !direct.is_empty() {
                direct.to_string()
            } else if let Some(m) = owner_iface {
                m.operator.clone()
            } else {
                String::new()
            };
            if !op.is_empty() {
                item["operator"] = serde_json::Value::String(op);
            }
        }
        let mut urls = raw_sources(&serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into()));
        if urls.is_empty() {
            return urls;
        }
        let act = if active >= 0 && (active as usize) < urls.len() {
            active as usize
        } else {
            0
        };
        if act > 0 {
            let first = urls.remove(act);
            urls.insert(0, first);
        }
        return urls;
    }
    let arr: Vec<Value> = serde_json::from_str(sources_json).unwrap_or_default();
    let active_id = arr
        .get(active.max(0) as usize)
        .and_then(|v| v.get("id"))
        .and_then(|v| v.as_u64());
    let region_req = filter.region.as_deref();
    let mut filtered: Vec<Value> = Vec::new();
    for item in &arr {
        let meta = iface_meta_from_item(item);
        // Resolve interface metadata through the durable owner (`interface:<id>`)
        // so sources imported before the new columns existed keep working.
        let owner_iface = item
            .get("owner")
            .and_then(|v| v.as_str())
            .and_then(|s| s.strip_prefix("interface:"))
            .and_then(|s| s.parse::<i64>().ok())
            .and_then(|id| ifaces.get(&id));
        let resolved = |direct: &str, fallback: fn(&IfaceMeta) -> &str| -> String {
            if !direct.is_empty() {
                direct.to_string()
            } else if let Some(m) = owner_iface {
                fallback(m).to_string()
            } else {
                String::new()
            }
        };
        let service_region = item
            .get("service_region")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .or_else(|| item.get("region").and_then(|v| v.as_str()).map(str::trim))
            .unwrap_or("");
        let effective_region = if !service_region.is_empty() {
            service_region.to_string()
        } else {
            resolved(&meta.service_region, |m| &m.service_region)
        };
        let src_operator = resolved(&meta.operator, |m| &m.operator);
        let src_profile = resolved(&meta.profile, |m| &m.profile);
        let src_province = resolved(&meta.province, |m| &m.province);
        let src_city = resolved(&meta.city, |m| &m.city);
        let src_line_key = resolved(&meta.line_key, |m| &m.line_key);
        let src_line_id = if meta.line_id > 0 {
            meta.line_id.to_string()
        } else if let Some(m) = owner_iface {
            if m.line_id > 0 { m.line_id.to_string() } else { String::new() }
        } else {
            String::new()
        };
        let src_line = if !src_line_key.is_empty() {
            src_line_key.clone()
        } else {
            src_line_id.clone()
        };

        if let Some(region) = region_req {
            // Historical region filter: untagged sources remain visible.
            if !effective_region.is_empty() && !effective_region.eq_ignore_ascii_case(region) {
                continue;
            }
        }
        let mut ok = true;
        let mut has_requested_meta = true;
        if let Some(op) = filter.operator.as_deref() {
            if src_operator.is_empty() {
                has_requested_meta = false;
            } else if !src_operator.eq_ignore_ascii_case(op) {
                ok = false;
            }
        }
        if let Some(profile) = filter.profile.as_deref() {
            if src_profile.is_empty() {
                has_requested_meta = false;
            } else if !src_profile.eq_ignore_ascii_case(profile) {
                ok = false;
            }
        }
        if let Some(province) = filter.province.as_deref() {
            if src_province.is_empty() {
                has_requested_meta = false;
            } else if !src_province.eq_ignore_ascii_case(province) {
                ok = false;
            }
        }
        if let Some(city) = filter.city.as_deref() {
            if src_city.is_empty() {
                has_requested_meta = false;
            } else if !src_city.eq_ignore_ascii_case(city) {
                ok = false;
            }
        }
        if let Some(line) = filter.line.as_deref() {
            if src_line.is_empty() {
                has_requested_meta = false;
            } else if !src_line_key.eq_ignore_ascii_case(line)
                && !src_line_id.eq_ignore_ascii_case(line)
            {
                ok = false;
            }
        }
        if !ok {
            continue;
        }
        if !has_requested_meta && !filter.include_untagged {
            continue;
        }
        let mut item = item.clone();
        if !src_operator.is_empty() {
            item["operator"] = serde_json::Value::String(src_operator);
        }
        if !src_line.is_empty() {
            item["line_key"] = serde_json::Value::String(src_line);
        }
        filtered.push(item);
    }
    let role_rank = |v: &Value| match v
        .get("role")
        .and_then(|r| r.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "official" => 0u8,
        "supplement" => 1,
        _ => 2,
    };
    filtered.sort_by_key(role_rank);
    let mut urls = raw_sources(&serde_json::to_string(&filtered).unwrap_or_else(|_| "[]".into()));
    let act = if role_rank(&filtered.first().cloned().unwrap_or(Value::Null)) == 0 {
        0
    } else {
        active_id
            .and_then(|id| {
                filtered
                    .iter()
                    .position(|v| v.get("id").and_then(|x| x.as_u64()) == Some(id))
            })
            .unwrap_or(0)
    };
    if act > 0 {
        let first = urls.remove(act);
        urls.insert(0, first);
    }
    urls
}

/// Load all logical channels (number order) with at least one source URL.
/// `region = None` is the unfiltered full export; otherwise only untagged or
/// matching service-region sources are effective.
async fn load_channels(state: &AppState, region: Option<&str>) -> Vec<OutChannel> {
    let filter = ExportFilter {
        region: region.map(str::trim).filter(|r| !r.is_empty()).map(str::to_string),
        ..Default::default()
    };
    load_channels_filtered(state, &filter).await
}

async fn load_channels_filtered(state: &AppState, filter: &ExportFilter) -> Vec<OutChannel> {
    let mut ifaces: HashMap<i64, IfaceMeta> = HashMap::new();
    if let Ok(rows) = sqlx::query_as::<_, (i64, String, String, String, String, String, i64)>(
        "SELECT id, COALESCE(portal_region,''), COALESCE(operator,''), COALESCE(province_code,''), COALESCE(city_code,''), COALESCE(service_region,''), COALESCE(line_id,0) FROM iptv_interfaces",
    )
    .fetch_all(&state.db)
    .await
    {
        // Legacy interface rows created before province/city/operator existed
        // have blank columns: derive the operator/province from the portal
        // profile and the city from service_region when possible.
        let profiles: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT id, operator, province_code FROM portal_profiles",
        )
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        let regions: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT profile_id, city_code, city_alias, province_code FROM portal_regions",
        )
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        let line_keys: HashMap<i64, String> = sqlx::query_as::<_, (i64, String)>(
            "SELECT id, COALESCE(line_key,'') FROM line_bindings",
        )
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
        for (id, profile, operator, province, city, service_region, line_id) in rows {
            let mut operator = operator;
            let mut province = province;
            let mut city = city;
            if let Some((_, pop, pprov)) = profiles.iter().find(|(pid, _, _)| pid.eq_ignore_ascii_case(&profile)) {
                if operator.trim().is_empty() {
                    operator = pop.clone();
                }
                if province.trim().is_empty() {
                    province = pprov.clone();
                }
            }
            if city.trim().is_empty() && !service_region.trim().is_empty() {
                if let Some((_, ccode, _, _)) = regions.iter().find(|(pid, _, alias, pprov)| {
                    pid.eq_ignore_ascii_case(&profile)
                        && pprov.eq_ignore_ascii_case(&province)
                        && alias.eq_ignore_ascii_case(service_region.trim())
                }) {
                    city = ccode.clone();
                }
            }
            ifaces.insert(
                id,
                IfaceMeta {
                    profile,
                    operator,
                    province,
                    city,
                    service_region,
                    line_id,
                    line_key: line_keys.get(&line_id).cloned().unwrap_or_default(),
                },
            );
        }
    }
    // Local hosting is only advertised while the logo pipeline is switched on:
    // with the logo master switch off `/logos/*` returns 404, so playlists fall
    // back to the upstream logo URL kept in the registry instead of a dead link.
    let mode_local = state.logos_enabled() && state.epg_runtime_cfg().logo.mode == "local";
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

    let mut channels: Vec<OutChannel> = rows
        .into_iter()
        .filter_map(
            |(number, name, group, logo, tvg, sources, active, reg_status, reg_key, reg_src)| {
                let urls = playlist_sources_filtered(&sources, active, filter, &ifaces);
                if urls.is_empty() {
                    return None;
                }
                let logo_abs = out_logo(
                    mode_local,
                    logo.clone(),
                    reg_status.as_deref(),
                    reg_key.as_deref(),
                    reg_src.as_deref(),
                );
                // Public export `tvg-id` is always the canonical channel key;
                // stored `epg_channel_id` keeps the operator/feed id for EPG
                // matching and is never emitted as tvg-id.
                let canonical = crate::handlers::canonical_channel_key(&name);
                let out_tvg = if canonical.trim().is_empty() {
                    tvg.filter(|t| !t.trim().is_empty())
                } else {
                    Some(canonical)
                };
                Some(OutChannel {
                    number,
                    name,
                    group: group.filter(|g| !g.trim().is_empty()),
                    logo: logo_abs.filter(|l| !l.trim().is_empty()),
                    tvg: out_tvg,
                    sources: urls,
                })
            },
        )
        .collect();
    sort_channels(&mut channels);
    channels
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
    let p = if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/{}", p)
    };
    if base.is_empty() {
        p
    } else {
        format!("{}{}", base, p)
    }
}

/// EPG hint advertised in the M3U header (`url-tvg` / `x-tvg-url`).
///
/// The query carries an hour-resolution build stamp in China time (the
/// timezone our exported programme times use). Players cache XMLTV documents by
/// URL and do not revalidate (SrcBox: 12 h temp cache), so a static
/// `/epg.xml` kept serving yesterday's one-day window after the export learned
/// to cover a whole past week. A stamp that changes every hour makes every
/// player pick the fresh document up within an hour, while playback URLs stay
/// untouched.
fn epg_hint_url(base: &str) -> String {
    let stamp = (chrono::Utc::now() + chrono::Duration::hours(8)).format("%Y%m%d%H");
    abs_url(base, &format!("/epg.xml?v={}", stamp))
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
        // Preserve an explicit `iface@` prefix: the front server uses it to
        // join on that line's multicast NIC.
        let rest = &t[6..];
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
        let default_port: u16 = if lower.starts_with("rtsp://") {
            554
        } else {
            80
        };
        let (host_part, path_part) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, "/"),
        };
        let host = ensure_host_port(host_part, default_port);
        let prefix = if lower.starts_with("rtsp://") {
            "/rtsp/"
        } else {
            "/http/"
        };
        return abs_url(base, &format!("{}{}{}", prefix, host, path_part));
    }
    // Unknown/odd shapes: keep the original URL rather than dropping the row.
    if t.starts_with('/') {
        abs_url(base, t)
    } else {
        t.to_string()
    }
}

/// Map one **catch-up** template onto this engine, placeholders left intact.
///
/// Unlike [`engine_url`], this never passes a URL through just because its path
/// looks engine-shaped. Operator lists write
/// `catchup-source="http://gw/http/<host>:<port>/<id>/index.m3u8?starttime=…"`,
/// where that `/http/` prefix belongs to the *operator's* gateway: handing it
/// through unchanged would take this engine out of the path entirely (no
/// statistics, no `[timeshift]` rewrite), so the template is wrapped on purpose
/// — the engine fetches the gateway, the gateway fetches the operator. Only a
/// template already pointing at this engine's own authority is left alone, and
/// `https://` passes through as it does everywhere else (no TLS proxy).
pub(crate) fn engine_catchup_url(raw: &str, base: &str) -> String {
    let t = raw.trim();
    let lower = t.to_ascii_lowercase();
    if t.is_empty() || lower.starts_with("https://") {
        return t.to_string();
    }
    let (scheme_len, default_port, prefix) = if lower.starts_with("rtsp://") {
        (7usize, 554u16, "/rtsp/")
    } else if lower.starts_with("http://") {
        (7usize, 80u16, "/http/")
    } else {
        return t.to_string();
    };
    if url_authority(base) == url_authority(t) {
        return t.to_string(); // already this engine's own address
    }
    let rest = &t[scheme_len..];
    let (host_part, path_part) = match rest.find('/') {
        Some(pos) => (&rest[..pos], &rest[pos..]),
        None => (rest, "/"),
    };
    let host = ensure_host_port(host_part, default_port);
    abs_url(base, &format!("{}{}{}", prefix, host, path_part))
}

/// A template that carries no host: `?playseek=…` / `&playseek=…`, or a bare
/// `playseek=…`. Such a value is **appended to the live URL** instead of being
/// used as a URL (SrcBox's `ArchiveUrlBuilder.IsParameterOnly` / `appendOnly`).
pub(crate) fn is_parameter_only(template: &str) -> bool {
    let t = template.trim();
    t.starts_with('?') || t.starts_with('&') || !t.contains("://")
}

/// The `[timeshift]` knobs the export needs to synthesize a catch-up template for
/// a unicast source that carries none.
#[derive(Debug, Clone, Copy)]
pub struct CatchupCfg<'a> {
    /// `[timeshift] catchup_fallback` — off by default.
    pub fallback: bool,
    /// `[timeshift] seek_name` (`None` = auto-detect `playseek`, then `tvdr`).
    pub seek_name: Option<&'a str>,
    /// `[timeshift] seek_end_name` (two-parameter operators such as ZTE).
    pub seek_end_name: Option<&'a str>,
    /// `[timeshift] default_timezone` — decides whether the placeholder asks the
    /// player for UTC or for its local time.
    pub default_timezone: Option<&'a str>,
}

impl<'a> CatchupCfg<'a> {
    /// Read the knobs off the live settings.
    pub fn from_settings(s: &'a omni_core_logic::settings::TimeshiftSettings) -> Self {
        Self {
            fallback: s.catchup_fallback,
            seek_name: s.seek_name.as_deref(),
            seek_end_name: s.seek_end_name.as_deref(),
            default_timezone: s.default_timezone.as_deref(),
        }
    }

    /// Everything off — the pre-fallback behaviour (unit tests' default).
    pub fn off() -> Self {
        Self {
            fallback: false,
            seek_name: None,
            seek_end_name: None,
            default_timezone: None,
        }
    }
}

/// Parameter segment synthesized for a unicast source without a playlist
/// template: `?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}` by default, or
/// the configured `seek_name` (+ `seek_end_name`) form.
///
/// The placeholder asks for UTC (`|UTC`) whenever this engine would also read a
/// bare time as UTC — i.e. when `default_timezone` is unset or `UTC` — so the
/// player's local clock and the proxy path's interpretation cannot disagree.
/// A configured `default_timezone` (say `UTC+8`) switches the placeholder to
/// local time, which the same setting then re-interprets on the way back.
pub fn synth_catchup_segment(cfg: &CatchupCfg<'_>) -> String {
    let utc = cfg
        .default_timezone
        .map(|t| {
            let t = t.trim();
            t.is_empty() || t.eq_ignore_ascii_case("utc")
        })
        .unwrap_or(true);
    let fmt = if utc {
        "yyyyMMddHHmmss|UTC"
    } else {
        "yyyyMMddHHmmss"
    };
    let name = cfg
        .seek_name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("playseek");
    match cfg.seek_end_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(end) => format!("?{name}=${{(b){fmt}}}&{end}=${{(e){fmt}}}"),
        None => format!("?{name}=${{(b){fmt}}}-${{(e){fmt}}}"),
    }
}

/// Would the exported playlist carry catch-up tags for this source?
///
/// The single source of truth for **both** the export and the console badge:
/// the engine has to be in the path ([`engine_proxies_source`]: `http://` /
/// `rtsp://`; an `https://` source bypasses the engine so it never gets a
/// badge), and it needs a template — either the playlist's `catchup-source` or
/// one synthesized by `[timeshift] catchup_fallback`.
pub fn source_exports_catchup(
    url: &str,
    catchup_source: Option<&str>,
    supported: Option<bool>,
    cfg: &CatchupCfg<'_>,
) -> bool {
    engine_proxies_source(url)
        && !is_multicast_live_url(url)
        // P1: catch-up only ever hangs off unicast sources.
        && is_unicast_url(url)
        // P1-4: an explicit `catchup_supported = false` (portal TimeShift="0")
        // suppresses catch-up even if a stale template or the fallback exists.
        && supported != Some(false)
        && (catchup_source
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
            || cfg.fallback)
}

/// Same rule as [`source_exports_catchup`] but honouring the explicit
/// `sources[].source_type` (a source marked multicast never advertises replay).
pub fn source_exports_catchup_typed(
    url: &str,
    source_type: SourceType,
    catchup_source: Option<&str>,
    supported: Option<bool>,
    cfg: &CatchupCfg<'_>,
) -> bool {
    source_type == SourceType::Unicast
        && source_exports_catchup(url, catchup_source, supported, cfg)
}

/// Catch-up metadata to export for one source: `(mode, engine template, days)`.
///
/// `None` when the live URL is not proxied by the engine (multicast has no past
/// window; `https://` bypasses the engine), or when there is neither a playlist
/// template nor (with `catchup_fallback`) a synthesized one.
///
/// The mode word follows SrcBox (`github.com/CGG888/SrcBox`,
/// `Services/ArchiveUrlBuilder.cs`): a parameter-only value is appended to the
/// channel's live URL whatever the playlist declared, and `catchup="append"` is
/// how that intent is stated for every player; an absolute template is used
/// as-is, so it keeps the operator's word (`default`/`shift`) or defaults to
/// `default`.
pub fn catchup_out_cfg(
    src: &OutSource,
    base: &str,
    cfg: &CatchupCfg<'_>,
) -> Option<(String, String, Option<u32>)> {
    if src.source_type != SourceType::Unicast
        || !engine_proxies_source(&src.url)
        || is_multicast_live_url(&src.url)
        || src.catchup_supported == Some(false)
    {
        return None;
    }
    let stored = src
        .catchup_source
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let template = match stored {
        Some(t) => t.to_string(),
        None if cfg.fallback => synth_catchup_segment(cfg),
        None => return None,
    };
    let mode = if is_parameter_only(&template) {
        "append".to_string()
    } else {
        src.catchup
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("default")
            .to_string()
    };
    Some((mode, engine_catchup_url(&template, base), src.catchup_days))
}

/// [`catchup_out_cfg`] with the fallback off — what the tests that only care
/// about playlist-declared templates call.
#[cfg(test)]
fn catchup_out(src: &OutSource, base: &str) -> Option<(String, String, Option<u32>)> {
    catchup_out_cfg(src, base, &CatchupCfg::off())
}

/// Quality tier of an exported source: 3 = UHD, 2 = HD, 1 = SD, 0 = unknown.
///
/// The tag word is written by the IPTV-interface capture (`组播-HD-50fps`), so the
/// tier is read from it; a source without a tag never outranks a tagged one.
pub(crate) fn quality_rank_tag(tag: Option<&str>) -> u8 {
    let tag = tag.unwrap_or("");
    let lower = tag.to_ascii_lowercase();
    if tag.contains("超高清")
        || tag.contains("4K")
        || tag.contains("4k")
        || lower.contains("uhd")
        || lower.contains("4k")
        || lower.contains("hdr")
        || lower.contains("超高清")
    {
        3
    } else if tag.contains("高清") || lower.contains("hd") {
        2
    } else if tag.contains("标清") || lower.contains("sd") {
        1
    } else {
        0
    }
}

fn source_quality_rank(src: &OutSource) -> u8 {
    quality_rank_tag(src.tag.as_deref())
}

/// Merge a parameter-only catch-up segment (`?playseek=…`, `&starttime=…`, or a
/// bare `playseek=…`) into an absolute live URL without disturbing its existing
/// query: a URL that already carries `?token=…` gets `&`, not a second `?`.
fn append_catchup_segment(live_url: &str, segment: &str) -> String {
    let t = segment.trim();
    let rest = t
        .strip_prefix('?')
        .or_else(|| t.strip_prefix('&'))
        .unwrap_or(t);
    let sep = if live_url.contains('?') { '&' } else { '?' };
    format!("{}{}{}", live_url, sep, rest)
}

/// The channel-level catch-up projection: one replay-capable unicast source,
/// plus what is needed to resolve its template for entries that cannot carry
/// an appended parameter segment.
///
/// A parameter-only template (`?playseek=…`) has `append` semantics: the player
/// appends it to **the entry's own live URL**. That is only valid while that
/// entry is the very same unicast source. Written onto a multicast entry
/// (`/rtp/<ip>:<port>`), the appended window lands on the multicast front
/// server, which has no past window at all and used to drop the query and
/// silently play live; written onto a different unicast entry it would point
/// the archive request at the wrong source. For those entries the replay
/// request is resolved to an absolute template pointing at the selected
/// replay-capable unicast archive URL instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelReplay {
    /// Raw source URL this replay was selected from (match an M3U entry).
    source_url: String,
    /// Engine-mapped live URL of the replay-capable unicast source (no `$tag`).
    unicast_url: String,
    /// Mode word for the unicast entry (`append` when parameter-only).
    mode: String,
    /// Engine-mapped template as stored (`?…` stays parameter-only).
    template: String,
    /// `catchup-days` of the replay-capable source — the advertised window.
    days: Option<u32>,
}

impl ChannelReplay {
    fn plain(&self) -> (String, String, Option<u32>) {
        (self.mode.clone(), self.template.clone(), self.days)
    }

    /// Parameter-only template resolved against the channel's unicast archive
    /// URL: an absolute URL opened directly by the player (`catchup="default"`),
    /// independent of the live entry it hangs off.
    fn absolute(&self) -> (String, String, Option<u32>) {
        (
            "default".to_string(),
            append_catchup_segment(&self.unicast_url, &self.template),
            self.days,
        )
    }

    /// Catch-up trio for one M3U entry. A parameter-only template is kept as
    /// `append` only when this entry is the same proxied unicast source the
    /// template came from. A multicast entry, a different unicast source, or
    /// an `https://` entry the engine cannot rewrite gets the absolute archive
    /// URL instead, so the replay request reaches `/http/*` or `/rtsp/*`
    /// (`seek.rs`), never `/rtp/*`, the wrong source, or the operator directly.
    pub fn for_entry(&self, entry_url: &str) -> (String, String, Option<u32>) {
        if is_parameter_only(&self.template)
            && (!engine_proxies_source(entry_url) || entry_url.trim() != self.source_url.as_str())
        {
            self.absolute()
        } else {
            self.plain()
        }
    }

    /// Catch-up trio for the channel-level JSON export, where one tuple applies
    /// to every URL in `sources[]`: a parameter-only template is only safe when
    /// every listed source is the same proxied unicast source.
    fn for_channel(&self, sources: &[OutSource]) -> (String, String, Option<u32>) {
        if is_parameter_only(&self.template)
            && sources
                .iter()
                .any(|s| !engine_proxies_source(&s.url) || s.url.trim() != self.source_url.as_str())
        {
            self.absolute()
        } else {
            self.plain()
        }
    }
}

/// All replay-capable unicast sources of a channel, each with its quality tier
/// and replay projection, in stored source order. The single source of truth
/// for both the legacy and keyed catch-up selection.
fn replay_candidates(c: &OutChannel, base: &str, cfg: &CatchupCfg<'_>) -> Vec<(u8, ChannelReplay)> {
    let mut out = Vec::new();
    for src in &c.sources {
        if src.source_type != SourceType::Unicast
            || !engine_proxies_source(&src.url)
            || is_multicast_live_url(&src.url)
        {
            continue;
        }
        if let Some((mode, template, days)) = catchup_out_cfg(src, base, cfg) {
            out.push((
                source_quality_rank(src),
                ChannelReplay {
                    source_url: src.url.trim().to_string(),
                    unicast_url: engine_url(&src.url, base),
                    mode,
                    template,
                    days,
                },
            ));
        }
    }
    out
}

/// Pick a replay candidate for a target quality tier:
/// same quality > highest quality > any replay-capable unicast.
/// `target_rank == 0` (unknown) skips the same-quality step and picks highest
/// (ties keep stored source order).
fn pick_ranked<T: Clone>(cands: &[(u8, T)], target_rank: u8) -> Option<T> {
    if cands.is_empty() {
        return None;
    }
    if target_rank > 0 {
        if let Some((_, v)) = cands.iter().find(|(rank, _)| *rank == target_rank) {
            return Some(v.clone());
        }
    }
    let max_rank = cands.iter().map(|(rank, _)| *rank).max().unwrap_or(0);
    cands
        .iter()
        .find(|(rank, _)| *rank == max_rank)
        .map(|(_, v)| v.clone())
}

/// Catch-up metadata to export for **every entry of one channel**: the channel's
/// best replay-capable unicast source (highest quality; ties keep stored order)
/// supplies the replay URL. This is the channel-level projection used by JSON
/// export and by callers that do not have an entry to match against.
///
/// Players read `catchup*` per EXTINF entry and keep the first entry of a
/// channel, so a multicast-first list (our ordering) would otherwise lose
/// replay entirely: every entry of a channel gets a catch-up trio, so replay
/// survives whichever entry the player picks. The multicast stream itself
/// cannot be time-shifted — only the replay request resolves to the unicast
/// archive URL.
///
/// SrcBox is one such client: its parser creates one channel per EXTINF and
/// stores `catchup-source` on that channel; `ArchiveUrlBuilder.ResolveArchiveUrl`
/// opens an absolute template directly, independently of the live entry's URL,
/// and only falls back to appending when the template is parameter-only.
pub fn channel_catchup(c: &OutChannel, base: &str, cfg: &CatchupCfg<'_>) -> Option<ChannelReplay> {
    pick_ranked(&replay_candidates(c, base, cfg), 0)
}

/// Per-entry catch-up selection (P3): match the entry's own quality tier first;
/// fall back to the highest-quality replay-capable unicast source, then to any.
pub fn entry_channel_catchup(
    c: &OutChannel,
    entry: &OutSource,
    base: &str,
    cfg: &CatchupCfg<'_>,
) -> Option<ChannelReplay> {
    pick_ranked(&replay_candidates(c, base, cfg), source_quality_rank(entry))
}

/// One full M3U entry. Replay attributes are channel-level metadata chosen once
/// by [`channel_catchup`]; how they are stated depends on this entry's own live
/// URL (see [`ChannelReplay::for_entry`]).
fn m3u_entry_for_source(
    c: &OutChannel,
    src: &OutSource,
    pos: usize,
    indexed: bool,
    base: &str,
    channel_replay: Option<&ChannelReplay>,
) -> M3uEntry {
    let (catchup, catchup_source, catchup_days) = match channel_replay {
        Some(replay) => {
            let (mode, template, days) = replay.for_entry(&src.url);
            (Some(mode), Some(template), days)
        }
        None => (None, None, None),
    };
    M3uEntry {
        name: entry_name(&c.name, indexed, pos),
        url: url_with_tag(&engine_url(&src.url, base), src.tag.as_deref()),
        logo: c.logo.as_deref().map(|l| abs_url(base, l)),
        group: c.group.clone(),
        tvg_id: Some(c.tvg.clone().unwrap_or_else(|| c.number.to_string())),
        catchup,
        catchup_source,
        catchup_days,
        extra: src.extra.clone(),
    }
}

/// Export-time quality-label rule (console 对外接口 → 频道播放列表).
///
/// The stored `extra.tag` remains the source of truth for probing/catch-up
/// ranking; this only shapes what the exported URL line carries. Default
/// template `{tag}` preserves legacy output byte-for-byte.
#[derive(Debug, Clone)]
struct ExportLabelCfg {
    enabled: bool,
    template: String,
}

impl Default for ExportLabelCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            template: DEFAULT_EXPORT_LABEL_TEMPLATE.to_string(),
        }
    }
}

/// Validate/normalize a user-supplied export label template.
///
/// Supported placeholders: `{tag}` (stored label), `{mode}` (组播/单播),
/// `{quality}` (UHD/HD/SD), `{qname}` (超高清/高清/标清). Literal text,
/// separators and ordering are free-form; unmatched braces are rejected so a
/// typo never silently exports a broken suffix.
pub fn normalize_export_label_template(raw: &str) -> Result<String, String> {
    let tpl = raw.trim();
    if tpl.is_empty() {
        return Err(
            "导出标签模板不能为空（可用 {tag} / {operator} / {mode} / {quality} / {qname}）".to_string(),
        );
    }
    if tpl.chars().count() > 80 {
        return Err("导出标签模板过长（最多 80 字符）".to_string());
    }
    if tpl.chars().any(|c| c.is_control()) {
        return Err("导出标签模板不能包含换行或控制字符".to_string());
    }
    if tpl.contains('$') {
        return Err("导出标签模板不能包含 $（URL 行尾以 $ 分隔标签）".to_string());
    }
    let mut rest = tpl.to_string();
    for p in ["{tag}", "{operator}", "{mode}", "{quality}", "{qname}"] {
        rest = rest.replace(p, "");
    }
    if rest.contains('{') || rest.contains('}') {
        return Err(
            "导出标签模板含不支持的占位符（仅支持 {tag} / {operator} / {mode} / {quality} / {qname}）"
                .to_string(),
        );
    }
    Ok(tpl.to_string())
}

fn source_quality_label(src: &OutSource) -> Option<&'static str> {
    let tag = src.tag.as_deref()?.trim();
    let upper = tag.to_ascii_uppercase();
    if upper.contains("UHD") || tag.contains("超高清") || upper.contains("4K") {
        Some("UHD")
    } else if upper.contains("HD") || tag.contains("高清") || tag.contains("超清") {
        Some("HD")
    } else if upper.contains("SD") || tag.contains("标清") {
        Some("SD")
    } else {
        None
    }
}

fn quality_chinese_name(q: &str) -> &'static str {
    match q {
        "UHD" => "超高清",
        "HD" => "高清",
        "SD" => "标清",
        _ => "",
    }
}

/// Map canonical operator codes to the Chinese label shown in quality tags.
fn operator_label(code: &str) -> &'static str {
    match code.trim().to_ascii_lowercase().as_str() {
        "telecom" => "电信",
        "mobile" => "移动",
        "unicast" | "unicom" => "联通",
        "cable" => "广电",
        "other" => "其他",
        _ => "",
    }
}

/// Render one source's export tag from the configured template. Returns `None`
/// when the rendered text is empty (no `$` suffix is appended).
fn render_export_label(src: &OutSource, template: &str) -> Option<String> {
    let stored = src.tag.as_deref().map(str::trim).unwrap_or("");
    let mode = if src.source_type.is_multicast() {
        "组播"
    } else {
        "单播"
    };
    let quality = source_quality_label(src).unwrap_or("");
    let qname = quality_chinese_name(quality);
    let operator = operator_label(&src.operator);
    let rendered = template
        .replace("{tag}", stored)
        .replace("{operator}", operator)
        .replace("{mode}", mode)
        .replace("{quality}", quality)
        .replace("{qname}", qname);
    // Collapse empty segments (missing operator/quality) so the canonical
    // `{operator}-{mode}-{quality}` never emits leading/trailing/double `-`.
    let collapsed = rendered
        .split('-')
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let cleaned = collapsed
        .trim()
        .trim_matches(|c: char| matches!(c, '-' | '_' | '/' | '|' | '·' | ',' | ':' | ' ' | '　'))
        .trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn output_tag(src: &OutSource, cfg: &ExportLabelCfg) -> Option<String> {
    if !cfg.enabled {
        return None;
    }
    render_export_label(src, &cfg.template)
}

async fn export_label_cfg(state: &AppState) -> ExportLabelCfg {
    let enabled = runtime_bool_setting(&state.db, KEY_EXPORT_LABEL_ENABLED, true).await;
    let stored = runtime_string_setting(&state.db, KEY_EXPORT_LABEL_TEMPLATE)
        .await
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    // Legacy default `{tag}` carried the old capture-side label (no operator,
    // sometimes with fps). Normalize it to the unified canonical template while
    // preserving any explicit custom template.
    let template = match stored.as_deref() {
        None | Some("") | Some("{tag}") => DEFAULT_EXPORT_LABEL_TEMPLATE.to_string(),
        Some(other) => other.to_string(),
    };
    ExportLabelCfg { enabled, template }
}

/// Append the quality tag (`$组播-HD-50fps`) to an exported URL line. The tag is
/// player-side metadata only — every player strips everything after `$` — so a
/// bare URL never carries it into the engine's own request path.
fn url_with_tag(url: &str, tag: Option<&str>) -> String {
    match tag.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("{}${}", url, t),
        None => url.to_string(),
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
/// Symbolic URL for one source record (`/play/<channelKey>[/<sourceKey>]`).
///
/// A single-source channel omits the source segment (the channel-only form
/// resolves to its quality-first default). HLS manifests keep their basename as
/// a sub-path so relative segment references resolve back under the key prefix.
fn keyed_url_for_source(
    base: &str,
    channel_key: &str,
    src: &PlaybackSource,
    single_source: bool,
) -> Option<String> {
    let path = match src.kind {
        SourceKind::Multicast | SourceKind::Rtsp => {
            if single_source {
                format!("/play/{}", channel_key)
            } else {
                format!("/play/{}/{}", channel_key, src.source_key)
            }
        }
        SourceKind::Http => {
            // Keep the source's basename as a sub-path: an HLS playlist
            // (detected by suffix or upstream Content-Type) resolves its
            // relative segment references against this URL, and they must stay
            // under `/play/<channel>/<source>/` (mapped back onto the source
            // directory by the keyed handler). Because that sub-path adds a
            // third segment, an HTTP URL always carries the source key —
            // otherwise `/play/<channel>/index.m3u8` would be ambiguous with
            // the `<channel>/<sourceKey>` form.
            let prefix = format!("/play/{}/{}", channel_key, src.source_key);
            let name = src.path.rsplit('/').next().unwrap_or("");
            if name.is_empty() {
                if single_source {
                    format!("/play/{}", channel_key)
                } else {
                    prefix
                }
            } else {
                format!("{}/{}", prefix, name)
            }
        }
        SourceKind::HttpsDirect => return Some(src.url.clone()),
        _ => return None,
    };
    Some(abs_url(base, &path))
}

/// Channel-level catch-up tuple for the keyed export.
///
/// Same selection rules as the legacy [`channel_catchup`] (replay-capable
/// proxied unicast sources only, `catchup_supported=false` suppresses, fallback
/// may synthesize), but the template is a short absolute `/play` URL carrying
/// only the dynamic seek params; operator credentials/query stay server-side.
fn keyed_replay_candidates(
    c: &OutChannel,
    base: &str,
    snapshot: &CatalogSnapshot,
    channel_key: &str,
    cfg: &CatchupCfg<'_>,
) -> Vec<(u8, (String, String, Option<u32>))> {
    let mut out = Vec::new();
    for src in &c.sources {
        if src.source_type != SourceType::Unicast
            || !engine_proxies_source(&src.url)
            || src.catchup_supported == Some(false)
            || is_multicast_live_url(&src.url)
        {
            continue;
        }
        let Some(rec) = snapshot.source_for_url(c.number as u32, &src.url) else {
            continue;
        };
        if rec.kind == SourceKind::Multicast {
            // Never build a replay template on the multicast source key: that
            // route has no past window and answers 409.
            continue;
        }
        let dynamic = if let Some(r) = &rec.replay {
            Some(r.dynamic_template.clone())
        } else if src
            .catchup_source
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .is_none()
            && cfg.fallback
        {
            Some(
                synth_catchup_segment(cfg)
                    .trim_start_matches('?')
                    .trim_start_matches('&')
                    .to_string(),
            )
        } else {
            None
        };
        let Some(dynamic) = dynamic.filter(|d| !d.trim().is_empty()) else {
            continue;
        };
        let template = abs_url(
            base,
            &format!("/play/{}/{}?{}", channel_key, rec.source_key, dynamic),
        );
        out.push((
            source_quality_rank(src),
            ("default".to_string(), template, src.catchup_days),
        ));
    }
    out
}

/// Highest-quality keyed replay candidate (channel-level JSON export and tests).
fn keyed_channel_catchup(
    c: &OutChannel,
    base: &str,
    snapshot: &CatalogSnapshot,
    channel_key: &str,
    cfg: &CatchupCfg<'_>,
) -> Option<(String, String, Option<u32>)> {
    let cands = keyed_replay_candidates(c, base, snapshot, channel_key, cfg);
    pick_ranked(&cands, 0)
}

/// Per-entry keyed replay candidate (P3): same quality > highest > any unicast.
fn keyed_channel_catchup_for(
    c: &OutChannel,
    target: &OutSource,
    base: &str,
    snapshot: &CatalogSnapshot,
    channel_key: &str,
    cfg: &CatchupCfg<'_>,
) -> Option<(String, String, Option<u32>)> {
    let cands = keyed_replay_candidates(c, base, snapshot, channel_key, cfg);
    pick_ranked(&cands, source_quality_rank(target))
}

/// Order the channel's exported sources quality-first for the keyed style.
/// Ties keep the existing exported order (active-first / stored order).
fn keyed_ordered_sources<'a>(
    c: &'a OutChannel,
    snapshot: &CatalogSnapshot,
) -> Vec<(usize, &'a OutSource, Option<Arc<PlaybackSource>>)> {
    let mut rows: Vec<(usize, &OutSource, Option<Arc<PlaybackSource>>)> = c
        .sources
        .iter()
        .enumerate()
        .map(|(i, src)| {
            let rec = snapshot.source_for_url(c.number as u32, &src.url);
            (i, src, rec)
        })
        .collect();
    rows.sort_by(|(ia, a, ra), (ib, b, rb)| {
        let qa = ra
            .as_ref()
            .map(|r| r.quality_rank)
            .unwrap_or_else(|| source_quality_rank(a));
        let qb = rb
            .as_ref()
            .map(|r| r.quality_rank)
            .unwrap_or_else(|| source_quality_rank(b));
        let roa = ra.as_ref().map(|r| r.role_rank).unwrap_or(2);
        let rob = rb.as_ref().map(|r| r.role_rank).unwrap_or(2);
        qb.cmp(&qa)
            .then_with(|| roa.cmp(&rob))
            .then_with(|| ia.cmp(ib))
    });
    rows
}

/// Resolve the export style for this request: `?style=legacy|play` when the
/// symbolic feature is on, else the configured default (`legacy` when off).
fn resolved_export_style(state: &AppState, query: &HashMap<String, String>) -> &'static str {
    if !state.settings.playback.symbolic_enabled {
        return "legacy";
    }
    if let Some(s) = query.get("style") {
        match s.trim().to_ascii_lowercase().as_str() {
            "play" => return "play",
            "legacy" => return "legacy",
            _ => {}
        }
    }
    state.settings.playback.effective_export_style()
}

/// Both export styles are kept forever, but the raw operator-address `legacy`
/// style is only anonymous when the operator explicitly confirmed it:
/// `[playback] export_style = "legacy"` (or `symbolic_enabled = false`, which
/// forces legacy). With the safe default `play`, requesting
/// `?style=legacy` anonymously is refused; an authenticated admin console or
/// script can still preview it with the admin token.
fn legacy_export_permitted(
    settings: &omni_core_logic::settings::PlaybackSettings,
    admin: &AdminToken,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> bool {
    if !settings.symbolic_enabled || settings.effective_export_style() == "legacy" {
        return true;
    }
    admin.authorize(headers, raw_query)
}

/// 403 answer for an anonymous `?style=legacy` request while defaults are safe.
fn legacy_forbidden() -> Response {
    let body = r#"{"success":false,"error":"legacy export is opt-in: set [playback] export_style = "legacy" in config.toml, or add the admin token to preview it"}"#;
    Response::builder()
        .status(StatusCode::FORBIDDEN)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(body))
        .unwrap()
}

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
    let filter = ExportFilter::from_query(query);
    let channels = load_channels_filtered(state, &filter).await;
    let catchup_cfg = CatchupCfg::from_settings(&state.settings.timeshift);
    let label_cfg = export_label_cfg(state).await;
    let keyed = resolved_export_style(state, query) == "play";
    let snapshot = state.playback_catalog.snapshot();

    if simple {
        let mut out = String::from("#EXTM3U\n");
        for c in &channels {
            if keyed {
                if let Some(ch_key) = snapshot.by_channel_id.get(&(c.number as u32)).cloned() {
                    let ordered = keyed_ordered_sources(c, &snapshot);
                    let emitted: Vec<_> = ordered
                        .into_iter()
                        .filter(|(_, _, rec)| {
                            !(matches!(rec.as_ref().map(|r| r.kind), Some(SourceKind::HttpsDirect))
                                && !state.settings.playback.include_https)
                        })
                        .collect();
                    let single = emitted.len() == 1;
                    for (pos, (_, src, rec)) in emitted.iter().enumerate() {
                        let Some(r) = rec else { continue };
                        let Some(url) = keyed_url_for_source(&base, &ch_key, r, single) else {
                            continue;
                        };
                        out.push_str(&format!(
                            "#EXTINF:-1,{}\n{}\n",
                            entry_name(&c.name, indexed, pos),
                            url_with_tag(&url, output_tag(src, &label_cfg).as_deref())
                        ));
                    }
                    continue;
                }
            }
            for (i, src) in c.sources.iter().enumerate() {
                out.push_str(&format!(
                    "#EXTINF:-1,{}\n{}\n",
                    entry_name(&c.name, indexed, i),
                    engine_url(&src.url, &base)
                ));
            }
        }
        return out;
    }

    let epg_hint = epg_hint_url(&base);
    let mut out = format!(
        "#EXTM3U url-tvg=\"{}\" x-tvg-url=\"{}\"\n\n",
        epg_hint, epg_hint
    );
    for c in &channels {
        if keyed {
            if let Some(ch_key) = snapshot.by_channel_id.get(&(c.number as u32)).cloned() {
                let ordered = keyed_ordered_sources(c, &snapshot);
                let emitted: Vec<_> = ordered
                    .into_iter()
                    .filter(|(_, _, rec)| {
                        !(matches!(rec.as_ref().map(|r| r.kind), Some(SourceKind::HttpsDirect))
                            && !state.settings.playback.include_https)
                    })
                    .collect();
                let single = emitted.len() == 1;
                for (pos, (_, src, rec)) in emitted.iter().enumerate() {
                    let Some(r) = rec else { continue };
                    let Some(url) = keyed_url_for_source(&base, &ch_key, r, single) else {
                        continue;
                    };
                    // Per-entry quality match: same quality > highest > any.
                    let replay =
                        keyed_channel_catchup_for(c, src, &base, &snapshot, &ch_key, &catchup_cfg);
                    let (catchup, catchup_source, catchup_days) = match &replay {
                        Some((mode, template, days)) => {
                            (Some(mode.clone()), Some(template.clone()), *days)
                        }
                        None => (None, None, None),
                    };
                    let entry = M3uEntry {
                        name: entry_name(&c.name, indexed, pos),
                        url: url_with_tag(&url, output_tag(src, &label_cfg).as_deref()),
                        logo: c.logo.as_deref().map(|l| abs_url(&base, l)),
                        group: c.group.clone(),
                        tvg_id: Some(c.tvg.clone().unwrap_or_else(|| c.number.to_string())),
                        catchup,
                        catchup_source,
                        catchup_days,
                        extra: src.extra.clone(),
                    };
                    out.push_str(&entry.to_extinf());
                    out.push('\n');
                }
                continue;
            }
        }
        // Legacy (and fallback for a channel missing from the catalog): the
        // pre-existing behaviour, with per-entry quality matching.
        for (i, src) in c.sources.iter().enumerate() {
            let channel_replay = entry_channel_catchup(c, src, &base, &catchup_cfg);
            // Keep the stored tag for catch-up/quality decisions; only the
            // emitted URL suffix follows the export label rule.
            let mut emitted = src.clone();
            emitted.tag = output_tag(src, &label_cfg);
            let entry =
                m3u_entry_for_source(c, &emitted, i, indexed, &base, channel_replay.as_ref());
            out.push_str(&entry.to_extinf());
            out.push('\n');
        }
    }
    out
}

/// Switch key that gates one endpoint+resolved-style pair.
fn export_gate_key(endpoint: &str, style: &str) -> &'static str {
    let play = style == "play";
    match (endpoint, play) {
        ("m3u", false) => KEY_EXPORT_M3U_ENABLED,
        ("m3u", true) => KEY_EXPORT_M3U_PLAY_ENABLED,
        ("json", false) => KEY_EXPORT_JSON_ENABLED,
        ("json", true) => KEY_EXPORT_JSON_PLAY_ENABLED,
        ("txt", false) => KEY_EXPORT_TXT_ENABLED,
        ("txt", true) => KEY_EXPORT_TXT_PLAY_ENABLED,
        _ => KEY_EXPORT_M3U_ENABLED,
    }
}

/// TXT is line/comma based: a channel or group name containing a comma would
/// shift the fields, so fold commas (and line breaks) into full-width forms.
fn txt_label(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ")
        .replace(',', "，")
        .trim()
        .to_string()
}

/// Build the plain-text export (`频道名,URL`). Both styles are supported:
/// legacy uses the engine proxy URLs, `play` uses the symbolic `/play` URLs
/// (quality-first, HLS basename sub-path), never with the M3U-only `$tag`.
/// Group headers (`组名,#genre#`) are emitted unless `?group=0`.
async fn build_txt(
    state: &AppState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    style: &str,
) -> String {
    let base = base_url(headers, query, state);
    let indexed = query
        .get("name")
        .map(|s| s == "1" || s == "indexed")
        .unwrap_or(false);
    let grouped = query
        .get("group")
        .map(|s| !matches!(s.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    let filter = ExportFilter::from_query(query);
    let channels = load_channels_filtered(state, &filter).await;
    let keyed = style == "play";
    let snapshot = state.playback_catalog.snapshot();
    let mut out = String::new();
    let mut last_group: Option<String> = None;

    for c in &channels {
        let mut lines: Vec<(String, String)> = Vec::new();
        if keyed {
            if let Some(ch_key) = snapshot.by_channel_id.get(&(c.number as u32)).cloned() {
                let ordered = keyed_ordered_sources(c, &snapshot);
                let emitted: Vec<_> = ordered
                    .into_iter()
                    .filter(|(_, _, rec)| {
                        !(matches!(rec.as_ref().map(|r| r.kind), Some(SourceKind::HttpsDirect))
                            && !state.settings.playback.include_https)
                    })
                    .collect();
                let single = emitted.len() == 1;
                for (pos, (_, _src, rec)) in emitted.iter().enumerate() {
                    let Some(r) = rec else { continue };
                    let Some(url) = keyed_url_for_source(&base, &ch_key, r, single) else {
                        continue;
                    };
                    lines.push((entry_name(&c.name, indexed, pos), url));
                }
            }
        }
        if lines.is_empty() {
            for (i, src) in c.sources.iter().enumerate() {
                lines.push((entry_name(&c.name, indexed, i), engine_url(&src.url, &base)));
            }
        }
        if lines.is_empty() {
            continue;
        }
        if grouped {
            let group = c.group.as_deref().map(txt_label).unwrap_or_default();
            if !group.is_empty() && last_group.as_deref() != Some(group.as_str()) {
                out.push_str(&format!("{},#genre#\n", group));
                last_group = Some(group);
            }
        }
        for (name, url) in lines {
            out.push_str(&format!("{},{}\n", txt_label(&name), url));
        }
    }
    out
}

/// GET /iptv.m3u — full M3U export (`?simple=1` = minimal). Also mounted at
/// /iptv.m3u8 as an alias for players that only trust the .m3u8 extension.
pub async fn export_m3u(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let style = resolved_export_style(&state, &query);
    if style == "legacy"
        && !legacy_export_permitted(
            &state.settings.playback,
            &admin_token::from_settings(&state),
            &headers,
            raw_query.as_deref(),
        )
    {
        return legacy_forbidden();
    }
    let gate = export_gate_key("m3u", style);
    if !runtime_bool_setting(&state.db, gate, true).await {
        return disabled(gate);
    }
    let body = build_m3u(&state, &headers, &query).await;
    // Content negotiation: browsers get raw text (like raw.githubusercontent.com)
    // while media players get the playlist MIME type they recognise. A player
    // such as PotPlayer refuses a playlist served as `text/plain`.
    let content_type = if wants_raw_playlist_text(&headers, &query) {
        "text/plain; charset=utf-8"
    } else {
        "audio/x-mpegurl; charset=utf-8"
    };
    // One INFO line per playlist fetch: makes "the player cannot open the
    // network URL" diagnosable from the device log (did the request arrive,
    // with which UA/Accept, and which MIME type was returned).
    let hdr = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-")
    };
    tracing::info!(
        target: "omni_web_api::playlist_export",
        user_agent = %hdr("user-agent"),
        accept = %hdr("accept"),
        sec_fetch_mode = %hdr("sec-fetch-mode"),
        host = %hdr("host"),
        query = ?query,
        content_type,
        "m3u export request"
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_DISPOSITION, "inline; filename=\"iptv.m3u\"")
        .body(axum::body::Body::from(body))
        .unwrap()
}

/// Whether the caller wants the playlist body as plain text.
///
/// `?raw=1` forces it. Otherwise a browser navigation (`Sec-Fetch-Mode:
/// navigate`, or an `Accept` header mentioning `text/html`) is treated as a
/// request to read the M3U source in the page; media players send `Accept:
/// */*` (or nothing) and keep the playlist MIME type.
fn wants_raw_playlist_text(headers: &HeaderMap, query: &HashMap<String, String>) -> bool {
    if let Some(raw) = query.get("raw") {
        return matches!(raw.trim(), "1" | "true" | "yes");
    }
    // Known media players always get the playlist MIME type, even if their
    // HTTP stack happens to advertise text/html in `Accept`.
    const PLAYER_UA_MARKERS: [&str; 8] = [
        "potplayer", "vlc", "kodi", "ffmpeg", "lavf", "tvbox", "diyp", "mpv",
    ];
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if PLAYER_UA_MARKERS.iter().any(|m| ua.contains(m)) {
        return false;
    }
    if let Some(mode) = headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok()) {
        if mode.eq_ignore_ascii_case("navigate") {
            return true;
        }
    }
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|accept| accept.contains("text/html"))
        .unwrap_or(false)
}

/// GET /iptv.json — JSON channel list (active source first in `sources[]`).
pub async fn export_json(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let style = resolved_export_style(&state, &query);
    if style == "legacy"
        && !legacy_export_permitted(
            &state.settings.playback,
            &admin_token::from_settings(&state),
            &headers,
            raw_query.as_deref(),
        )
    {
        return legacy_forbidden();
    }
    let gate = export_gate_key("json", style);
    if !runtime_bool_setting(&state.db, gate, true).await {
        return disabled(gate);
    }
    let base = base_url(&headers, &query, &state);
    let filter = ExportFilter::from_query(&query);
    let channels = load_channels_filtered(&state, &filter).await;
    let catchup_cfg = CatchupCfg::from_settings(&state.settings.timeshift);
    let label_cfg = export_label_cfg(&state).await;
    let keyed = resolved_export_style(&state, &query) == "play";
    let snapshot = state.playback_catalog.snapshot();
    let mut out = Vec::with_capacity(channels.len());
    for c in &channels {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), Value::String(c.name.clone()));
        if keyed {
            if let Some(ch_key) = snapshot.by_channel_id.get(&(c.number as u32)).cloned() {
                let ordered = keyed_ordered_sources(c, &snapshot);
                let emitted: Vec<_> = ordered
                    .into_iter()
                    .filter(|(_, _, rec)| {
                        !(matches!(rec.as_ref().map(|r| r.kind), Some(SourceKind::HttpsDirect))
                            && !state.settings.playback.include_https)
                    })
                    .filter_map(|(_, src, rec)| rec.map(|r| (src, r)))
                    .collect();
                let single = emitted.len() == 1;
                let mut mapped: Vec<String> = Vec::new();
                let mut details: Vec<Value> = Vec::new();
                for (src, rec) in &emitted {
                    let Some(url) = keyed_url_for_source(&base, &ch_key, rec, single) else {
                        continue;
                    };
                    let full = url_with_tag(&url, output_tag(src, &label_cfg).as_deref());
                    mapped.push(url.clone());
                    details.push(serde_json::json!({
                        "key": rec.source_key,
                        "kind": rec.kind.as_str(),
                        "url": full,
                    }));
                }
                m.insert(
                    "url".into(),
                    Value::String(mapped.first().cloned().unwrap_or_default()),
                );
                m.insert(
                    "sources".into(),
                    Value::Array(mapped.into_iter().map(Value::String).collect()),
                );
                m.insert("key".into(), Value::String(ch_key.clone()));
                m.insert("sources_detail".into(), Value::Array(details));
                if let Some(target) = emitted.first().map(|(src, _)| *src) {
                    if let Some((mode, template, days)) = keyed_channel_catchup_for(
                        c,
                        target,
                        &base,
                        &snapshot,
                        &ch_key,
                        &catchup_cfg,
                    ) {
                        m.insert("catchup".into(), Value::String(mode));
                        m.insert("catchup_source".into(), Value::String(template));
                        if let Some(d) = days {
                            m.insert(
                                "catchup_days".into(),
                                Value::Number(serde_json::Number::from(d)),
                            );
                        }
                    }
                }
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
                continue;
            }
        }
        let mapped: Vec<String> = c
            .sources
            .iter()
            .map(|s| engine_url(&s.url, &base))
            .collect();
        m.insert(
            "url".into(),
            Value::String(mapped.first().cloned().unwrap_or_default()),
        );
        m.insert(
            "sources".into(),
            Value::Array(mapped.into_iter().map(Value::String).collect()),
        );
        // Catch-up of the channel's primary entry source under the same
        // quality-matching rule as the M3U export: one tuple covers every URL
        // in `sources[]`, so a parameter-only template is resolved to an
        // absolute archive URL unless every source is that same unicast source.
        if let Some(target) = c.sources.first() {
            if let Some(replay) = entry_channel_catchup(c, target, &base, &catchup_cfg) {
                let (mode, template, days) = replay.for_channel(&c.sources);
                m.insert("catchup".into(), Value::String(mode));
                m.insert("catchup_source".into(), Value::String(template));
                if let Some(d) = days {
                    m.insert(
                        "catchup_days".into(),
                        Value::Number(serde_json::Number::from(d)),
                    );
                }
            }
        }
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
        .body(axum::body::Body::from(
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into()),
        ))
        .unwrap()
}

/// GET /iptv.txt — plain-text live list. Two styles (`?style=legacy|play`),
/// same channel/source ordering and style rules as the M3U export.
pub async fn export_txt(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let style = resolved_export_style(&state, &query);
    if style == "legacy"
        && !legacy_export_permitted(
            &state.settings.playback,
            &admin_token::from_settings(&state),
            &headers,
            raw_query.as_deref(),
        )
    {
        return legacy_forbidden();
    }
    let gate = export_gate_key("txt", style);
    if !runtime_bool_setting(&state.db, gate, true).await {
        return disabled(gate);
    }
    let body = build_txt(&state, &headers, &query, style).await;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(body))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::{
        catchup_out, catchup_out_cfg, cctv_key, channel_catchup, engine_catchup_url,
        engine_proxies_source, engine_url, entry_channel_catchup, epg_hint_url, group_rank,
        is_multicast_live_url, is_unicast_url, legacy_export_permitted, m3u_entry_for_source,
        playlist_sources, raw_sources, sort_channels, source_exports_catchup,
        synth_catchup_segment, url_with_tag, CatchupCfg, OutChannel, OutSource, SourceType,
    };

    use std::collections::BTreeMap;

    const BASE: &str = "http://192.168.1.1:8080";

    fn ch(name: &str, group: &str, number: i64) -> OutChannel {
        OutChannel {
            number,
            name: name.to_string(),
            group: Some(group.to_string()),
            logo: None,
            tvg: None,
            sources: vec![OutSource {
                operator: String::new(),
                extra: Default::default(),
                url: "rtp://239.1.1.1:1234".to_string(),
                source_type: SourceType::Multicast,
                tag: None,
                catchup: None,
                catchup_source: None,
                catchup_days: None,
                catchup_supported: None,
                catchup_window_days: None,
            }],
        }
    }

    /// Exported order: group rank first (央视（CGTN 收尾）→ 卫视 → 4K频道 → 地方频道
    /// → 付费频道 → 少儿频道 → 广州频道 → 深圳频道), then the CCTV channel number
    /// inside 央视, then the stored number. CCTV-5 and CCTV-5+ stay separate.
    #[test]
    fn channels_sort_by_group_then_cctv_number() {
        let mut list = vec![
            ch("CCTV-13新闻", "央视", 4),
            ch("4K测试频道", "4K频道", 1),
            ch("广东卫视", "卫视", 2),
            ch("CCTV-1综合", "央视", 9),
            ch("湖南卫视", "卫视", 3),
            ch("CCTV-5+体育", "央视", 7),
            ch("CCTV-5体育", "央视", 8),
            ch("广东珠江", "地方频道", 5),
            ch("CGTN英语", "央视", 12),
            ch("CGTN", "央视", 11),
            ch("卡酷少儿", "少儿频道", 13),
            ch("CCTV-14少儿", "央视", 14),
            ch("百度付费", "付费频道", 15),
            ch("央视精品", "央视网台", 18),
            ch("教育测试", "教育频道", 19),
            ch("广东体育", "体育频道", 20),
            ch("广州综合", "地方台", 16),
            ch("深圳都市", "地方台", 17),
        ];
        sort_channels(&mut list);
        let order: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            order,
            vec![
                "CCTV-1综合",
                "CCTV-5体育",
                "CCTV-5+体育",
                "CCTV-13新闻",
                "CCTV-14少儿",
                "CGTN",
                "CGTN英语",
                "广东卫视",
                "湖南卫视",
                "4K测试频道",
                "央视精品",
                "百度付费",
                "卡酷少儿",
                "教育测试",
                "广东体育",
                "广东珠江",
                "广州综合",
                "深圳都市",
            ]
        );
        assert_eq!(group_rank(Some("央视")), 0);
        assert_eq!(group_rank(Some("卫视")), 1);
        assert_eq!(group_rank(Some("4K频道")), 2);
        assert_eq!(group_rank(Some("央视网台")), 3);
        assert_eq!(group_rank(Some("付费频道")), 4);
        assert_eq!(group_rank(Some("少儿频道")), 5);
        assert_eq!(group_rank(Some("教育频道")), 6);
        assert_eq!(group_rank(Some("体育频道")), 7);
        assert_eq!(group_rank(Some("地方台")), 8);
        // Legacy regional labels collapse into 地方台's rank.
        assert_eq!(group_rank(Some("地方频道")), group_rank(Some("地方台")));
        assert_eq!(group_rank(Some("广州频道")), group_rank(Some("地方台")));
        assert_eq!(group_rank(Some("深圳频道")), group_rank(Some("地方台")));
        assert_eq!(group_rank(Some("广东本地")), group_rank(Some("地方台")));
        assert_eq!(group_rank(Some("少儿")), group_rank(Some("少儿频道")));
        assert!(group_rank(Some("其他")) > group_rank(Some("地方台")));
        assert_eq!(cctv_key("CCTV-5+体育"), Some((5, 1)));
        assert_eq!(cctv_key("CCTV-5体育"), Some((5, 0)));
        assert_ne!(cctv_key("CCTV-5+体育"), cctv_key("CCTV-5体育"));
        // Portal/supplement spellings without a hyphen parse the same way.
        assert_eq!(cctv_key("CCTV5+体育高清-测试"), Some((5, 1)));
        assert_eq!(cctv_key("CCTV-5＋体育高清-测试"), Some((5, 1)));
        assert_eq!(cctv_key("CCTV5体育"), Some((5, 0)));
        assert_ne!(cctv_key("CCTV5+体育高清-测试"), cctv_key("CCTV-5体育"));
        assert_eq!(cctv_key("CCTV-4K超高清"), Some((4, 2)));
        assert_eq!(cctv_key("CCTV4K"), Some((4, 2)));
        assert_eq!(cctv_key("CCTV-16 4K"), Some((16, 2)));
        assert_eq!(cctv_key("CCTV-4中文国际欧洲"), Some((4, 0)));
        assert_eq!(cctv_key("广东卫视"), None);
        assert_eq!(cctv_key("CGTN"), None);

        // `CCTV5+体育高清-测试` must sort adjacent to `CCTV-5体育`.
        let mut list = vec![
            ch("CCTV-13新闻", "央视", 3),
            ch("CCTV5+体育高清-测试", "央视", 9),
            ch("CCTV-5体育", "央视", 8),
            ch("CCTV-1综合", "央视", 1),
        ];
        sort_channels(&mut list);
        let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "CCTV-1综合",
                "CCTV-5体育",
                "CCTV5+体育高清-测试",
                "CCTV-13新闻"
            ]
        );
    }

    /// The quality tag rides on the URL line only (`$组播-HD-50fps`), never in
    /// the engine URL itself.
    #[test]
    fn quality_tag_is_appended_to_url_line() {
        assert_eq!(
            url_with_tag("http://h/rtp/239.1.1.1:1234", Some("组播-HD-50fps")),
            "http://h/rtp/239.1.1.1:1234$组播-HD-50fps"
        );
        assert_eq!(url_with_tag("http://h/a", None), "http://h/a");
        assert_eq!(url_with_tag("http://h/a", Some("   ")), "http://h/a");

        let srcs = raw_sources(
            r#"[{"url":"rtp://239.1.1.1:1234","extra":{"tag":"组播-HD-50fps"}},
                {"url":"rtsp://h/x","tag":"单播-UHD-50fps"}]"#,
        );
        assert_eq!(srcs[0].tag.as_deref(), Some("组播-HD-50fps"));
        assert_eq!(srcs[1].tag.as_deref(), Some("单播-UHD-50fps"));
    }

    /// The stored `sources[]` JSON is the contract between the importer and the
    /// exporter: catch-up metadata must survive the read back, and a row without
    /// a URL must still be dropped (that rule predates catch-up).
    #[test]
    fn stored_sources_json_keeps_catchup_metadata() {
        let json = r#"[
            {"id":1,"name":"源 1","url":"http://10.0.0.5:8080/ch","priority":1,
             "catchup":"default","catchup_source":"http://10.0.0.5:8080/ch?playseek=${(b)YmdHMS}","catchup_days":7},
            {"id":2,"name":"源 2","url":"rtp://239.1.1.1:1234","priority":2}
        ]"#;
        let srcs = raw_sources(json);
        assert_eq!(srcs.len(), 2);
        assert_eq!(srcs[0].catchup.as_deref(), Some("default"));
        assert_eq!(srcs[0].catchup_days, Some(7));
        assert!(catchup_out(&srcs[0], BASE).is_some());
        // The multicast source carries nothing and is never advertised.
        assert!(srcs[1].catchup_source.is_none());
        assert!(catchup_out(&srcs[1], BASE).is_none());

        // Missing url → dropped; blank metadata → absent.
        let srcs = raw_sources(
            r#"[{"name":"x"},{"url":"  "},{"url":"http://h/a.ts","catchup_source":"  "}]"#,
        );
        assert_eq!(srcs.len(), 1);
        assert!(srcs[0].catchup_source.is_none());
    }

    /// A catch-up template must go **through** this engine even when its path
    /// looks engine-shaped (the operator gateway's own `/http/…`), and the
    /// player's `${(b)…}` / `${(e)…}` placeholders must survive untouched.
    #[test]
    fn catchup_template_is_wrapped_with_placeholders_intact() {
        let tpl = "http://gw/http/10.0.0.5:8080/ch/index.m3u8?starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}";
        // The gateway hop is wrapped even though its path starts with `/http/`
        // (that prefix is the operator's), and the default port is filled in the
        // same way `engine_url` does it for live URLs.
        assert_eq!(
            engine_catchup_url(tpl, BASE),
            "http://192.168.1.1:8080/http/gw:80/http/10.0.0.5:8080/ch/index.m3u8?starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}"
        );
        // A plain unicast template gets the default port filled in.
        assert_eq!(
            engine_catchup_url("http://10.0.0.5/ch?playseek=${(b)YmdHMS}", BASE),
            "http://192.168.1.1:8080/http/10.0.0.5:80/ch?playseek=${(b)YmdHMS}"
        );
        // RTSP keeps its own prefix and port default.
        assert_eq!(
            engine_catchup_url("rtsp://10.0.0.5/ch?playseek=1", BASE),
            "http://192.168.1.1:8080/rtsp/10.0.0.5:554/ch?playseek=1"
        );
        // `https://` has no TLS proxy here: handed through as-is.
        assert_eq!(
            engine_catchup_url("https://cdn.example/ch?playseek=1", BASE),
            "https://cdn.example/ch?playseek=1"
        );
        // Already pointing at this engine: never double-wrapped.
        assert_eq!(
            engine_catchup_url("http://192.168.1.1:8080/http/10.0.0.5:8080/ch?x=1", BASE),
            "http://192.168.1.1:8080/http/10.0.0.5:8080/ch?x=1"
        );
    }

    /// SrcBox resolves a parameter-only `catchup-source` by appending it to the
    /// live URL, and `catchup="append"` is what states that intent for the other
    /// players too - so the export has to switch the mode word accordingly.
    #[test]
    fn parameter_only_template_is_marked_append() {
        let src = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "http://10.0.0.5:8080/ch".into(),
            source_type: SourceType::Unicast,
            tag: None,
            catchup: Some("default".into()),
            catchup_source: Some("?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}".into()),
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
        };
        let (mode, tpl, _) = catchup_out(&src, BASE).expect("parameter-only is still catch-up");
        assert_eq!(mode, "append");
        // A parameter segment stays a parameter segment: prefixing it would make
        // the player append an absolute URL to another absolute URL.
        assert_eq!(tpl, "?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}");

        // A full URL keeps the operator's own mode word and gets the engine origin.
        let full = OutSource {
            operator: String::new(),
            extra: Default::default(),
            catchup: Some("shift".into()),
            catchup_source: Some("http://10.0.0.5:8080/ch?playseek=${(b)YmdHMS}".into()),
            ..src
        };
        let (mode, tpl, _) = catchup_out(&full, BASE).expect("absolute template is catch-up");
        assert_eq!(mode, "shift");
        assert!(tpl.starts_with("http://192.168.1.1:8080/http/"), "{tpl}");
    }

    /// With `catchup_fallback` on, a unicast source without a template gets a
    /// synthesized parameter segment — while a **multicast** source still gets
    /// nothing, because a multicast live stream has no past window at all.
    #[test]
    fn fallback_synthesizes_only_for_unicast_sources() {
        let cfg = CatchupCfg {
            fallback: true,
            seek_name: None,
            seek_end_name: None,
            default_timezone: None,
        };
        let multicast = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "rtp://239.76.253.150:9000".into(),
            source_type: SourceType::Multicast,
            tag: None,
            catchup: None,
            catchup_source: None,
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
        };
        assert!(catchup_out_cfg(&multicast, BASE, &cfg).is_none());
        assert!(!source_exports_catchup(&multicast.url, None, None, &cfg));

        let unicast = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "http://10.0.0.5:8080/ch".into(),
            source_type: SourceType::Unicast,
            tag: None,
            catchup: None,
            catchup_source: None,
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
        };
        // Off by default: nothing is invented.
        assert!(catchup_out_cfg(&unicast, BASE, &CatchupCfg::off()).is_none());
        assert!(!source_exports_catchup(
            &unicast.url,
            None,
            None,
            &CatchupCfg::off()
        ));

        let (mode, tpl, _) = catchup_out_cfg(&unicast, BASE, &cfg).expect("fallback synthesizes");
        assert_eq!(mode, "append");
        assert_eq!(
            tpl,
            "?playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}"
        );
        assert!(source_exports_catchup(&unicast.url, None, None, &cfg));

        // A playlist template always wins over the fallback.
        let declared = OutSource {
            operator: String::new(),
            extra: Default::default(),
            catchup_source: Some("http://gw/ch?playseek=${(b)YmdHMS}".into()),
            ..unicast
        };
        let (mode, tpl, _) = catchup_out_cfg(&declared, BASE, &cfg).expect("declared template");
        assert_eq!(mode, "default");
        assert!(
            tpl.starts_with("http://192.168.1.1:8080/http/gw:80/ch?playseek="),
            "{tpl}"
        );
    }

    /// The synthesized segment follows `[timeshift]`: parameter names, the
    /// two-parameter (ZTE) form, and the UTC/local choice that keeps the player's
    /// clock and this engine's own interpretation consistent.
    #[test]
    fn synth_segment_follows_the_timeshift_settings() {
        let base = CatchupCfg {
            fallback: true,
            seek_name: None,
            seek_end_name: None,
            default_timezone: None,
        };
        // Default: playseek, begin-end, UTC (this engine reads a bare time as UTC).
        assert_eq!(
            synth_catchup_segment(&base),
            "?playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}"
        );
        // ZTE style: two parameters, still UTC.
        let two = CatchupCfg {
            seek_name: Some("starttime"),
            seek_end_name: Some("endtime"),
            ..base
        };
        assert_eq!(
            synth_catchup_segment(&two),
            "?starttime=${(b)yyyyMMddHHmmss|UTC}&endtime=${(e)yyyyMMddHHmmss|UTC}"
        );
        // A non-UTC default_timezone means the engine re-interprets local time,
        // so the placeholder must not force UTC.
        let local = CatchupCfg {
            default_timezone: Some("UTC+8"),
            ..base
        };
        assert_eq!(
            synth_catchup_segment(&local),
            "?playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}"
        );
        assert!(synth_catchup_segment(&CatchupCfg {
            default_timezone: Some("UTC"),
            ..base
        })
        .contains("|UTC"));
    }

    /// P1-4: a source or portal channel that explicitly declares "no catch-up"
    /// must not be advertised even when a template or the fallback exists;
    /// `Some(true)` / `None` keep the existing template rule, and the operator's
    /// own window is carried for display without changing the 7-day floor.
    #[test]
    fn catchup_supported_false_suppresses_export() {
        let mut denied = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "http://10.0.0.5:8080/live.smil".into(),
            source_type: SourceType::Unicast,
            tag: None,
            catchup: Some("default".into()),
            catchup_source: Some("?playseek=${(b)YmdHMS}-${(e)YmdHMS}".into()),
            catchup_days: Some(7),
            catchup_supported: Some(false),
            catchup_window_days: Some(3),
        };
        let fb = CatchupCfg {
            fallback: true,
            seek_name: None,
            seek_end_name: None,
            default_timezone: None,
        };
        assert!(catchup_out(&denied, BASE).is_none());
        assert!(catchup_out_cfg(&denied, BASE, &fb).is_none());
        assert!(!source_exports_catchup(
            &denied.url,
            denied.catchup_source.as_deref(),
            denied.catchup_supported,
            &fb
        ));
        // Channel with one denied source and one capable source: only the
        // capable one feeds the channel replay.
        let capable = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "http://10.0.0.6:8080/live.smil".into(),
            catchup_source: Some("http://10.0.0.6:8080/live.smil?playseek=${(b)YmdHMS}".into()),
            catchup_supported: Some(true),
            catchup_window_days: Some(7),
            ..denied.clone()
        };
        let c = channel_with(vec![denied.clone(), capable]);
        let replay = channel_catchup(&c, BASE, &fb).expect("capable source feeds replay");
        assert!(replay.template.contains("10.0.0.6"));
        // A channel with only the denied source advertises nothing.
        let c = channel_with(vec![denied.clone()]);
        assert!(channel_catchup(&c, BASE, &fb).is_none());
        // Declaration survives the JSON round-trip in raw_sources.
        let json = r#"[{"url":"http://10.0.0.5:8080/live.smil","catchup":"default","catchup_source":"?playseek=${(b)}","catchup_supported":false,"catchup_window_days":3}]"#;
        let parsed = raw_sources(json);
        assert_eq!(parsed[0].catchup_supported, Some(false));
        assert_eq!(parsed[0].catchup_window_days, Some(3));
        denied.catchup_supported = None;
        assert!(catchup_out_cfg(&denied, BASE, &fb).is_some());
    }

    /// P1-1 (D2): an `https://` source bypasses the engine (no TLS proxy), so it
    /// must not get a catch-up badge or tags — the badge would promise a replay
    /// the engine can neither rewrite nor observe. `http://` / `rtsp://` keep
    /// working, and channels that also have a proxied source still advertise
    /// replay through that source.
    #[test]
    fn https_sources_are_not_advertised_as_catchup() {
        let https = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "https://cdn.example/live.m3u8".into(),
            source_type: SourceType::Unicast,
            tag: None,
            catchup: Some("default".into()),
            catchup_source: Some(
                "https://cdn.example/play?playseek=${(b)YmdHMS}-${(e)YmdHMS}".into(),
            ),
            catchup_days: Some(7),
            catchup_supported: None,
            catchup_window_days: None,
        };
        assert!(is_unicast_url(&https.url), "still a unicast source");
        assert!(!engine_proxies_source(&https.url));
        assert!(catchup_out(&https, BASE).is_none());
        assert!(!source_exports_catchup(
            &https.url,
            https.catchup_source.as_deref(),
            None,
            &CatchupCfg::off()
        ));
        // Even with catchup_fallback on, https is never synthesized.
        let fb = CatchupCfg {
            fallback: true,
            seek_name: None,
            seek_end_name: None,
            default_timezone: None,
        };
        assert!(catchup_out_cfg(&https, BASE, &fb).is_none());
        assert!(!source_exports_catchup(&https.url, None, None, &fb));

        // https-only channel: nothing to advertise.
        let c = channel_with(vec![https.clone()]);
        assert!(channel_catchup(&c, BASE, &fb).is_none());

        // Mixed channel: the proxied source still feeds the channel's replay,
        // including the absolute template a multicast entry receives.
        let c = channel_with(vec![
            tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None),
            https,
            OutSource {
                operator: String::new(),
                extra: Default::default(),
                url: "http://10.0.0.5:8080/live.smil".into(),
                source_type: SourceType::Unicast,
                tag: Some("单播-HD-50fps".into()),
                catchup: Some("default".into()),
                catchup_source: Some("?playseek=${(b)YmdHMS}-${(e)YmdHMS}".into()),
                catchup_days: Some(7),
                catchup_supported: None,
                catchup_window_days: None,
            },
        ]);
        let replay = channel_catchup(&c, BASE, &fb).expect("proxied source feeds replay");
        let m = m3u_entry_for_source(&c, &c.sources[0], 0, false, BASE, Some(&replay));
        assert_eq!(m.catchup.as_deref(), Some("default"));
        assert_eq!(
            m.catchup_source.as_deref(),
            Some("http://192.168.1.1:8080/http/10.0.0.5:8080/live.smil?playseek=${(b)YmdHMS}-${(e)YmdHMS}")
        );
        // The https entry keeps its direct live URL (no TLS proxy), but its
        // catch-up tags must not append to that URL: it gets the same absolute
        // archive template so a replay still runs through the engine.
        let h = m3u_entry_for_source(&c, &c.sources[1], 1, false, BASE, Some(&replay));
        assert_eq!(h.catchup.as_deref(), Some("default"));
        assert_eq!(
            h.catchup_source.as_deref(),
            Some(m.catchup_source.as_deref().unwrap())
        );
        assert_eq!(h.url, "https://cdn.example/live.m3u8");
    }

    /// Only unicast sources can replay an operator window, so a multicast source
    /// must never be advertised as catch-up capable.
    #[test]
    fn catchup_is_unicast_only() {
        let unicast = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "http://10.0.0.5:8080/ch".into(),
            source_type: SourceType::Unicast,
            tag: None,
            catchup: Some("default".into()),
            catchup_source: Some("http://10.0.0.5:8080/ch?playseek=${(b)YmdHMS}".into()),
            catchup_days: Some(7),
            catchup_supported: None,
            catchup_window_days: None,
        };
        let (mode, tpl, days) =
            catchup_out(&unicast, BASE).expect("unicast source exports catch-up");
        assert_eq!(mode, "default");
        assert!(tpl.starts_with("http://192.168.1.1:8080/http/"), "{tpl}");
        assert_eq!(days, Some(7));

        // The same metadata on a multicast source produces no tags at all.
        let multicast = OutSource {
            operator: String::new(),
            source_type: SourceType::Multicast,
            url: "rtp://239.76.253.150:9000".into(),
            ..unicast
        };
        assert!(catchup_out(&multicast, BASE).is_none());
        assert!(!is_unicast_url("rtp://239.76.253.150:9000"));
        assert!(is_unicast_url("HTTP://host/a.ts"));

        // A unicast source without a template stays untagged too.
        let no_template = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "http://10.0.0.5:8080/ch".into(),
            source_type: SourceType::Unicast,
            tag: None,
            catchup: None,
            catchup_source: None,
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
        };
        assert!(catchup_out(&no_template, BASE).is_none());
    }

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
        // The explicit interface prefix is preserved so the front server can
        // join on that line's multicast NIC; the query still travels with it.
        assert_eq!(
            engine_url(
                "rtp://eth2@239.76.253.150:9000?fcc=124.232.149.47:15970",
                BASE
            ),
            "http://192.168.1.1:8080/rtp/eth2@239.76.253.150:9000?fcc=124.232.149.47:15970"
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
        // RTSP unicast stays distinct from HTTP on the engine's /rtsp/ route
        // (default port 554 when omitted) and keeps its query/catch-up params.
        assert_eq!(
            engine_url("rtsp://10.0.0.6/PLTV/x.smil?playseek=1", BASE),
            "http://192.168.1.1:8080/rtsp/10.0.0.6:554/PLTV/x.smil?playseek=1"
        );
        assert_eq!(
            engine_url("rtsp://10.0.0.6:554/PLTV/x.smil", BASE),
            "http://192.168.1.1:8080/rtsp/10.0.0.6:554/PLTV/x.smil"
        );
    }

    #[test]
    fn already_engine_shaped_urls_pass_through() {
        let already = "http://192.168.1.1:8080/rtp/239.76.253.150:9000?fcc=1.2.3.4:9";
        assert_eq!(engine_url(already, BASE), already);
        let upstream_proxy = "http://12.12.12.254:8090/rtp/239.76.253.150:9000?fcc=1.2.3.4:9";
        assert_eq!(engine_url(upstream_proxy, BASE), upstream_proxy);
    }

    fn tagged(url: &str, tag: &str, template: Option<&str>) -> OutSource {
        OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: url.to_string(),
            source_type: SourceType::infer(url),
            tag: Some(tag.to_string()),
            catchup: Some("default".to_string()),
            catchup_source: template.map(str::to_string),
            catchup_days: Some(7),
            catchup_supported: None,
            catchup_window_days: None,
        }
    }

    fn channel_with(sources: Vec<OutSource>) -> OutChannel {
        OutChannel {
            number: 1,
            name: "CCTV-1综合".to_string(),
            group: Some("央视".to_string()),
            logo: None,
            tvg: None,
            sources,
        }
    }

    /// A multicast entry cannot be time-shifted, yet it must still advertise the
    /// channel's replay: players keep the first entry of a channel, and our list
    /// is multicast-first.
    #[test]
    fn channel_catchup_covers_multicast_only_channel_entries() {
        let c = channel_with(vec![
            tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None),
            tagged(
                "rtsp://183.59.168.166/PLTV/x.smil",
                "单播-HD-50fps",
                Some("rtsp://183.59.168.166/PLTV/x.smil?playseek=${(b)YmdHMS}-${(e)YmdHMS}"),
            ),
        ]);
        let replay = channel_catchup(&c, BASE, &CatchupCfg::off()).expect("channel has replay");
        let (mode, template, days) = replay.plain();
        assert_eq!(mode, "default");
        assert!(template.contains("/rtsp/"));
        assert!(template.contains("playseek=${(b)YmdHMS}-${(e)YmdHMS}"));
        assert_eq!(days, Some(7));

        // A multicast-only channel has nothing to replay through.
        let mut live_only =
            channel_with(vec![tagged("rtp://239.1.1.2:1234", "组播-HD-50fps", None)]);
        live_only.sources[0].catchup = None;
        assert!(channel_catchup(&live_only, BASE, &CatchupCfg::off()).is_none());
    }

    /// P3: every entry picks a replay unicast source of its own quality first;
    /// only when none carries that quality does the highest-quality source win,
    /// and unknown-quality targets also fall back to the highest.
    #[test]
    fn entries_prefer_same_quality_replay_then_highest() {
        let m_uhd = tagged("rtp://239.1.1.1:1234", "组播-UHD-50fps", None);
        let m_hd = tagged("rtp://239.1.1.2:1234", "组播-HD-50fps", None);
        let m_sd = tagged("rtp://239.1.1.3:1234", "组播-SD-25fps", None);
        let m_unknown = tagged("rtp://239.1.1.4:1234", "组播", None);
        let u_hd = tagged(
            "rtsp://h/hd.smil",
            "单播-HD-50fps",
            Some("rtsp://h/hd.smil?playseek=${(b)YmdHMS}"),
        );
        let u_sd = tagged(
            "rtsp://h/sd.smil",
            "单播-SD-25fps",
            Some("rtsp://h/sd.smil?playseek=${(b)YmdHMS}"),
        );
        let u_uhd = tagged(
            "rtsp://h/uhd.smil",
            "单播-UHD-50fps",
            Some("rtsp://h/uhd.smil?playseek=${(b)YmdHMS}"),
        );
        let c = channel_with(vec![m_uhd, m_hd, m_sd, m_unknown, u_hd, u_sd, u_uhd]);
        let cfg = CatchupCfg::off();
        let expected = [
            "uhd.smil", // UHD entry -> UHD archive
            "hd.smil",  // HD entry -> HD archive, even though UHD exists
            "sd.smil",  // SD entry -> SD archive
            "uhd.smil", // unknown quality -> highest archive
            "hd.smil", "sd.smil", "uhd.smil",
        ];
        for (i, want) in expected.iter().enumerate() {
            let replay = entry_channel_catchup(&c, &c.sources[i], BASE, &cfg)
                .unwrap_or_else(|| panic!("entry {i} has replay"));
            let entry = m3u_entry_for_source(&c, &c.sources[i], i, false, BASE, Some(&replay));
            assert!(
                entry.catchup_source.as_deref().unwrap_or("").contains(want),
                "entry {i}: expected {want}, got {:?}",
                entry.catchup_source
            );
        }

        // No SD archive: an SD entry falls back to the highest quality (UHD),
        // never to nothing.
        let c = channel_with(vec![
            tagged("rtp://239.1.1.5:1234", "组播-SD-25fps", None),
            tagged(
                "rtsp://h/uhd.smil",
                "单播-UHD-50fps",
                Some("rtsp://h/uhd.smil?playseek=${(b)YmdHMS}"),
            ),
        ]);
        let c2 = channel_with(vec![c.sources[0].clone(), c.sources[1].clone()]);
        let replay =
            entry_channel_catchup(&c2, &c2.sources[0], BASE, &cfg).expect("fallback picks highest");
        assert!(replay.template.contains("uhd.smil"), "{}", replay.template);
    }

    /// An explicit `source_type=multicast` suppresses catch-up even when the
    /// URL looks like a plain HTTP address and carries a template.
    #[test]
    fn explicit_multicast_source_never_advertises_catchup() {
        let mut disguised = tagged(
            "http://gw.example/live/10.0.0.1:8080/index.m3u8",
            "组播-HD-50fps",
            Some("http://gw.example/live/10.0.0.1:8080/index.m3u8?playseek=${(b)YmdHMS}"),
        );
        disguised.source_type = SourceType::Multicast;
        assert!(catchup_out_cfg(&disguised, BASE, &CatchupCfg::off()).is_none());
        let c = channel_with(vec![disguised]);
        assert!(channel_catchup(&c, BASE, &CatchupCfg::off()).is_none());
        assert!(entry_channel_catchup(&c, &c.sources[0], BASE, &CatchupCfg::off()).is_none());
    }

    /// The replay URL comes from the best-quality unicast source, not merely the
    /// first one; equal tiers keep the stored (operator priority) order.
    #[test]
    fn channel_catchup_prefers_best_unicast_source() {
        let c = channel_with(vec![
            tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None),
            tagged(
                "rtsp://h/sd.smil",
                "单播-SD-25fps",
                Some("rtsp://h/sd.smil?playseek=${(b)YmdHMS}-${(e)YmdHMS}"),
            ),
            tagged(
                "rtsp://h/uhd.smil",
                "单播-UHD-50fps",
                Some("rtsp://h/uhd.smil?playseek=${(b)YmdHMS}-${(e)YmdHMS}"),
            ),
            tagged(
                "rtsp://h/hd.smil",
                "单播-HD-50fps",
                Some("rtsp://h/hd.smil?playseek=${(b)YmdHMS}-${(e)YmdHMS}"),
            ),
        ]);
        let replay = channel_catchup(&c, BASE, &CatchupCfg::off()).expect("channel has replay");
        assert!(
            replay.template.contains("uhd.smil"),
            "UHD wins: {}",
            replay.template
        );

        // Two HD sources: the first stored one (operator order) wins.
        let c = channel_with(vec![
            tagged(
                "rtsp://h/hd-a.smil",
                "单播-HD-50fps",
                Some("rtsp://h/hd-a.smil?playseek=${(b)YmdHMS}"),
            ),
            tagged(
                "rtsp://h/hd-b.smil",
                "单播-HD-50fps",
                Some("rtsp://h/hd-b.smil?playseek=${(b)YmdHMS}"),
            ),
        ]);
        let replay = channel_catchup(&c, BASE, &CatchupCfg::off()).expect("channel has replay");
        assert!(
            replay.template.contains("hd-a.smil"),
            "stored order decides: {}",
            replay.template
        );
    }

    /// Regression: SrcBox imported the exported playlist as one channel per
    /// EXTINF. Its multicast-first entries had no replay attributes after
    /// `dc05654`, so replay/timeshift disappeared. Every entry of a channel must
    /// receive the same channel-level replay tuple, while its live URL stays its
    /// own (multicast included) and the replay template uses the channel's
    /// corresponding replay-capable unicast source.
    #[test]
    fn m3u_entries_propagate_channel_replay_to_official_multicast() {
        let official_mcast = tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None);
        let official_unicast = tagged(
            "rtsp://h/official-hd.smil",
            "单播-HD-50fps",
            Some("rtsp://h/official-hd.smil?playseek=${(b)YmdHMS}-${(e)YmdHMS}"),
        );
        let mut supplement_unicast = tagged(
            "rtsp://h/supplement-sd.smil",
            "单播-SD-25fps",
            Some("rtsp://h/supplement-sd.smil?starttime=${(b)YmdHMS}"),
        );
        supplement_unicast.catchup = Some("shift".into());
        supplement_unicast.catchup_days = Some(3);
        let c = channel_with(vec![official_mcast, official_unicast, supplement_unicast]);
        let cfg = CatchupCfg::off();
        let replay = channel_catchup(&c, BASE, &cfg).expect("channel has replay");
        assert!(replay
            .template
            .contains("/rtsp/h:554/official-hd.smil?playseek="));

        for (i, src) in c.sources.iter().enumerate() {
            let entry = m3u_entry_for_source(&c, src, i, false, BASE, Some(&replay));
            assert_eq!(entry.catchup.as_deref(), Some("default"), "entry {i}");
            assert_eq!(entry.catchup_days, Some(7), "entry {i}");
            assert_eq!(
                entry.catchup_source.as_deref(),
                Some(replay.template.as_str())
            );
            let extinf = entry.to_extinf();
            assert!(extinf.contains("catchup=\"default\""), "{extinf}");
            assert!(extinf.contains("catchup-days=\"7\""), "{extinf}");
            assert!(
                extinf.contains("/rtsp/h:554/official-hd.smil?playseek="),
                "{extinf}"
            );
        }
        let multicast = m3u_entry_for_source(&c, &c.sources[0], 0, false, BASE, Some(&replay));
        assert!(multicast.url.contains("/rtp/239.1.1.1:1234"));
        assert!(multicast.url.contains("$组播-HD-50fps"));
        let unicast = m3u_entry_for_source(&c, &c.sources[1], 1, false, BASE, Some(&replay));
        assert!(unicast.url.contains("/rtsp/h:554/official-hd.smil"));
        assert_ne!(multicast.url, unicast.url);

        let live_only = channel_with(vec![tagged("rtp://239.1.1.2:1234", "组播-HD-50fps", None)]);
        let no_replay = channel_catchup(&live_only, BASE, &cfg);
        assert!(no_replay.is_none());
        let entry = m3u_entry_for_source(
            &live_only,
            &live_only.sources[0],
            0,
            false,
            BASE,
            no_replay.as_ref(),
        );
        assert!(entry.catchup.is_none() && entry.catchup_source.is_none());
        assert!(!entry.to_extinf().contains("catchup"));
    }

    /// Regression (D1): a parameter-only catch-up template has `append` semantics
    /// — the player appends it to **the entry's own** live URL. Written onto a
    /// multicast entry that produced `/rtp/<ip>:<port>?playseek=…`, which the
    /// multicast front server used to ignore, silently playing live instead of
    /// the requested replay. A multicast entry must therefore get an absolute
    /// archive URL (the channel's replay-capable unicast source) and
    /// `catchup="default"`, never an `append` parameter segment. The unicast
    /// entry keeps `append` exactly as before.
    #[test]
    fn multicast_entries_never_get_an_appended_parameter_template() {
        let mut mcast = tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None);
        mcast.catchup = None;
        let mut uni = OutSource {
            operator: String::new(),
            extra: Default::default(),
            url: "http://10.0.0.5:8080/live.smil".to_string(),
            source_type: SourceType::Unicast,
            tag: Some("单播-HD-50fps".to_string()),
            catchup: Some("default".to_string()),
            catchup_source: Some(
                "?playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}".to_string(),
            ),
            catchup_days: Some(7),
            catchup_supported: None,
            catchup_window_days: None,
        };
        let c = channel_with(vec![mcast, uni.clone()]);
        let cfg = CatchupCfg::off();
        let replay = channel_catchup(&c, BASE, &cfg).expect("channel has replay");

        // Unicast entry: unchanged — parameter-only template + append.
        let u = m3u_entry_for_source(&c, &c.sources[1], 1, false, BASE, Some(&replay));
        assert_eq!(u.catchup.as_deref(), Some("append"));
        assert_eq!(
            u.catchup_source.as_deref(),
            Some("?playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}")
        );
        assert_eq!(u.catchup_days, Some(7));

        // Multicast entry: absolute archive URL through the engine, `default`.
        let m = m3u_entry_for_source(&c, &c.sources[0], 0, false, BASE, Some(&replay));
        assert_eq!(m.catchup.as_deref(), Some("default"));
        assert_eq!(m.catchup_days, Some(7), "window is preserved, not invented");
        let src = m.catchup_source.as_deref().expect("catch-up source");
        assert_eq!(
            src,
            "http://192.168.1.1:8080/http/10.0.0.5:8080/live.smil?playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}"
        );
        assert!(!src.starts_with('?') && !src.starts_with('&'));
        // The live URL of the multicast entry is untouched (still multicast).
        assert!(m.url.contains("/rtp/239.1.1.1:1234$"));
        // The EPG/playlist identity of both entries is unchanged.
        assert_eq!(m.tvg_id, u.tvg_id);
        let extinf = m.to_extinf();
        assert!(
            extinf.contains(
                "catchup=\"default\" catchup-source=\"http://192.168.1.1:8080/http/10.0.0.5:8080/live.smil?playseek="
            ),
            "{extinf}"
        );

        // A live URL that already carries a query gets `&` — never a second `?`.
        uni.url = "http://10.0.0.5:8080/live.smil?token=abc".to_string();
        let c = channel_with(vec![
            tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None),
            uni.clone(),
        ]);
        let replay = channel_catchup(&c, BASE, &cfg).expect("channel has replay");
        let m = m3u_entry_for_source(&c, &c.sources[0], 0, false, BASE, Some(&replay));
        assert_eq!(
            m.catchup_source.as_deref(),
            Some("http://192.168.1.1:8080/http/10.0.0.5:8080/live.smil?token=abc&playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}")
        );

        // Fallback-synthesized segment on a channel with no stored template:
        // the multicast entry still gets the absolute form, multicast-only gets nothing.
        let fb = CatchupCfg {
            fallback: true,
            seek_name: None,
            seek_end_name: None,
            default_timezone: None,
        };
        uni.catchup_source = None;
        uni.catchup_days = None;
        let mut mcast_live = tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None);
        mcast_live.catchup = None;
        mcast_live.catchup_source = None;
        let c = channel_with(vec![mcast_live, uni.clone()]);
        let replay = channel_catchup(&c, BASE, &fb).expect("fallback replay");
        let m = m3u_entry_for_source(&c, &c.sources[0], 0, false, BASE, Some(&replay));
        assert_eq!(m.catchup.as_deref(), Some("default"));
        assert_eq!(
            m.catchup_source.as_deref(),
            Some("http://192.168.1.1:8080/http/10.0.0.5:8080/live.smil?token=abc&playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}")
        );
        let live_only = channel_with(vec![tagged("rtp://239.1.1.9:1234", "组播-HD-50fps", None)]);
        assert!(channel_catchup(&live_only, BASE, &fb).is_none());

        // Restore the stored parameter-only template for the JSON checks.
        uni.catchup_source =
            Some("?playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}".to_string());

        // JSON export carries one tuple for the whole `sources[]`: a
        // parameter-only template must be resolved to absolute when any source
        // in the list is multicast, while a unicast-only list keeps `append`.
        let c = channel_with(vec![
            tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None),
            uni.clone(),
        ]);
        let replay = channel_catchup(&c, BASE, &cfg).expect("channel has replay");
        let (mode, template, days) = replay.for_channel(&c.sources);
        assert_eq!(mode, "default");
        assert!(template.starts_with("http://192.168.1.1:8080/http/10.0.0.5:8080/live.smil?"));
        assert_eq!(days, None);
        let c = channel_with(vec![uni]);
        let replay = channel_catchup(&c, BASE, &cfg).expect("channel has replay");
        let (mode, template, _) = replay.for_channel(&c.sources);
        assert_eq!(mode, "append");
        assert_eq!(
            template,
            "?playseek=${(b)yyyyMMddHHmmss|UTC}-${(e)yyyyMMddHHmmss|UTC}"
        );
    }

    /// The EPG hint must be cache-busted: players key their XMLTV cache by URL and
    /// some (SrcBox) never revalidate, so a static `/epg.xml` would keep feeding a
    /// stale window for hours after the export changed.
    #[test]
    fn epg_hint_carries_an_hourly_cache_busting_stamp() {
        let hint = epg_hint_url("http://192.168.88.254:8089");
        assert!(
            hint.starts_with("http://192.168.88.254:8089/epg.xml?v="),
            "{hint}"
        );
        let stamp = hint.rsplit("?v=").next().unwrap();
        assert_eq!(stamp.len(), 10, "YYYYMMDDHH in China time: {stamp}");
        assert!(stamp.chars().all(|c| c.is_ascii_digit()), "{stamp}");
        // The base is honoured (no hard-coded host) and a path-only base works too.
        assert!(epg_hint_url("").starts_with("/epg.xml?v="));
    }

    #[test]
    fn regional_playlist_never_leaks_another_regions_sources() {
        let stored = r#"[
            {"id":1,"url":"rtp://239.1.1.1:5140","role":"supplement","region":"SZ"},
            {"id":2,"url":"rtp://239.1.1.2:5140","role":"supplement","region":"HZ"},
            {"id":3,"url":"rtp://239.1.1.3:5140","role":"official"}
        ]"#;
        let hz = playlist_sources(stored, 1, Some("hz"));
        assert_eq!(hz.len(), 2);
        assert_eq!(
            hz[0].url, "rtp://239.1.1.3:5140",
            "official leads in a region"
        );
        assert_eq!(hz[1].url, "rtp://239.1.1.2:5140");
        let sz = playlist_sources(stored, 1, Some("SZ"));
        assert_eq!(
            sz.iter().map(|s| s.url.as_str()).collect::<Vec<_>>(),
            vec!["rtp://239.1.1.3:5140", "rtp://239.1.1.1:5140"]
        );
        assert_eq!(
            playlist_sources(stored, 0, Some("XX"))
                .iter()
                .map(|s| s.url.as_str())
                .collect::<Vec<_>>(),
            vec!["rtp://239.1.1.3:5140"]
        );
        assert_eq!(
            playlist_sources(stored, 0, None).len(),
            3,
            "unfiltered export remains backward-compatible"
        );
    }

    #[test]
    fn playlist_selects_account_service_region_not_lineup_origin() {
        let stored = r#"[
            {"id":1,"url":"rtp://239.1.1.1:5140","role":"official","region":"DG","service_region":"DG"},
            {"id":2,"url":"rtp://239.1.1.2:5140","role":"supplement","region":"GZ","service_region":"DG"},
            {"id":3,"url":"rtp://239.1.1.3:5140","role":"supplement","region":"HZ","service_region":"DG"},
            {"id":4,"url":"rtp://239.1.1.4:5140","role":"supplement","region":"FS","service_region":"FS"},
            {"id":5,"url":"rtp://239.1.1.5:5140","role":"supplement"}
        ]"#;
        let dg = playlist_sources(stored, 2, Some(" dg "));
        assert_eq!(
            dg.iter().map(|s| s.url.as_str()).collect::<Vec<_>>(),
            vec![
                "rtp://239.1.1.1:5140",
                "rtp://239.1.1.2:5140",
                "rtp://239.1.1.3:5140",
                "rtp://239.1.1.5:5140"
            ],
            "Dongguan exports include its Guangzhou/Huizhou supplements and global sources"
        );
        let gz = playlist_sources(stored, 0, Some("GZ"));
        assert_eq!(
            gz.iter().map(|s| s.url.as_str()).collect::<Vec<_>>(),
            vec!["rtp://239.1.1.5:5140"],
            "a supplement's origin region does not leak it into that region's export"
        );
        let fs = playlist_sources(stored, 1, Some("FS"));
        assert_eq!(
            fs.iter().map(|s| s.url.as_str()).collect::<Vec<_>>(),
            vec!["rtp://239.1.1.4:5140", "rtp://239.1.1.5:5140"]
        );
        assert_eq!(playlist_sources(stored, 2, None).len(), 5);
    }

    #[tokio::test]
    async fn persisted_interface_sources_are_exported_by_account_service_region() {
        use super::{load_channels, Value};
        use crate::handlers::{interface_import_scope_for_service, run_m3u_import};
        use crate::m3u_exporter::parse_m3u;
        use crate::state::AppState;
        use omni_core_logic::settings::Settings;
        use std::sync::Arc;

        let path = std::env::temp_dir().join(format!(
            "omni-service-export-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let accounts = [
            (101, "supplement", "HZ", "DG", "rtp://239.1.1.1:5140"),
            (102, "supplement", "GZ", "DG", "rtp://239.1.1.2:5140"),
            (103, "supplement", "FS", "fs", "rtp://239.1.1.3:5140"),
            (104, "official", "HZ", "DG", "rtp://239.1.1.4:5140"),
        ];
        for (id, role, origin, service, url) in accounts {
            let scope = interface_import_scope_for_service(id, role, origin, service);
            let playlist =
                format!("#EXTM3U\n#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\n{url}\n");
            run_m3u_import(
                &state,
                parse_m3u(&playlist).unwrap(),
                Some(&format!("service-account-{id}")),
                true,
                true,
                Some(&scope),
            )
            .await
            .unwrap();
        }

        let rows: Vec<(String,)> = sqlx::query_as("SELECT sources FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            2,
            "same-service accounts share a channel; a separate-region account stays isolated"
        );
        let stored: Vec<Value> = rows
            .iter()
            .flat_map(|(sources,)| serde_json::from_str::<Vec<Value>>(sources).unwrap())
            .collect();
        assert_eq!(stored.len(), 4);
        let saved = |url: &str| {
            stored
                .iter()
                .find(|source| source["url"] == url)
                .unwrap_or_else(|| panic!("missing saved source {url}"))
        };
        assert_eq!(saved("rtp://239.1.1.1:5140")["region"], "HZ");
        assert_eq!(saved("rtp://239.1.1.1:5140")["service_region"], "DG");
        assert_eq!(saved("rtp://239.1.1.2:5140")["region"], "GZ");
        assert_eq!(saved("rtp://239.1.1.2:5140")["service_region"], "DG");
        assert_eq!(saved("rtp://239.1.1.3:5140")["region"], "FS");
        assert_eq!(saved("rtp://239.1.1.3:5140")["service_region"], "FS");
        assert_eq!(saved("rtp://239.1.1.4:5140")["region"], "HZ");
        assert_eq!(saved("rtp://239.1.1.4:5140")["service_region"], "DG");

        let dg = load_channels(&state, Some("DG")).await;
        assert_eq!(dg.len(), 1);
        let mut dg_urls: Vec<_> = dg[0].sources.iter().map(|s| s.url.as_str()).collect();
        dg_urls.sort_unstable();
        assert_eq!(
            dg_urls,
            vec![
                "rtp://239.1.1.1:5140",
                "rtp://239.1.1.2:5140",
                "rtp://239.1.1.4:5140"
            ],
            "Dongguan exports both Huizhou/Guangzhou-origin supplements plus its official source"
        );
        let fs = load_channels(&state, Some("FS")).await;
        assert_eq!(fs.len(), 1);
        assert_eq!(
            fs[0]
                .sources
                .iter()
                .map(|s| s.url.as_str())
                .collect::<Vec<_>>(),
            vec!["rtp://239.1.1.3:5140"]
        );
        assert!(
            load_channels(&state, Some("HZ")).await.is_empty(),
            "a lineup origin region must not export sources whose account serves another region"
        );
        let all = load_channels(&state, None).await;
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().map(|c| c.sources.len()).sum::<usize>(), 4);

        state.db.close().await;
        let _ = std::fs::remove_file(path);
    }
    /// Keyed export: quality-first order (UHD first), single-source channels
    /// omit the source segment, HLS keeps a basename sub-path, catch-up
    /// templates are short `/play` URLs with no operator address/credentials,
    /// and the legacy style stays byte-identical.
    #[tokio::test]
    async fn keyed_export_builds_short_stable_urls_and_keeps_legacy_untouched() {
        use super::{build_m3u, keyed_channel_catchup, load_channels};
        use crate::state::AppState;
        use axum::http::HeaderMap;
        use omni_core_logic::settings::Settings;
        use omni_core_network::{ChannelCfg, ChannelRegistry, PlaybackLookup, SourcePolicy};
        use std::sync::Arc;

        let path = std::env::temp_dir().join(format!(
            "omni-keyed-export-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();

        let sources1 = serde_json::json!([
            {
                "id": 1,
                "name": "组播-HD-50fps",
                "url": "rtp://239.77.0.86:5146?fcc=183.59.168.166:8027",
                "priority": 1,
                "role": "official",
                "extra": {"tag": "组播-HD-50fps"}
            },
            {
                "id": 2,
                "name": "单播-超高清-50fps",
                "url": "http://10.0.0.5:8080/hls/index.m3u8?accountinfo=SECRET123",
                "priority": 2,
                "role": "official",
                "catchup": "default",
                "catchup_source": "http://10.0.0.5:8080/hls/index.m3u8?accountinfo=SECRET123&playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}",
                "catchup_days": 7,
                "extra": {"tag": "单播-超高清-50fps"}
            }
        ])
        .to_string();
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id, sources, active_source, group_name)
             VALUES ('c1', 'CCTV-1综合', 1, 'CCTV1', ?, 0, '央视')",
        )
        .bind(&sources1)
        .execute(&pool)
        .await
        .unwrap();
        let sources2 = serde_json::json!([
            {
                "id": 1,
                "name": "组播-HD-50fps",
                "url": "rtp://239.77.0.90:5146",
                "priority": 1,
                "role": "official",
                "extra": {"tag": "组播-HD-50fps"}
            }
        ])
        .to_string();
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id, sources, active_source, group_name)
             VALUES ('c2', '广东卫视', 2, 'GDTV', ?, 0, '卫视')",
        )
        .bind(&sources2)
        .execute(&pool)
        .await
        .unwrap();

        let mut settings = Settings::default();
        settings.playback.symbolic_enabled = true;
        settings.playback.export_style = "play".to_string();
        let lookup = PlaybackLookup::new();
        let state = Arc::new(
            AppState::new(
                pool.clone(),
                Arc::new(settings),
                "127.0.0.1:0".into(),
                Arc::new(ChannelRegistry::new(ChannelCfg::new(None, 0, 0, 0))),
                Arc::new(SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                lookup,
            )
            .await,
        );
        let snap = state.playback_catalog.snapshot();
        let ch_key = snap.by_channel_id.get(&1).cloned().expect("channel key");
        assert_eq!(ch_key, "CCTV1");
        let routes = snap.channels.get(&ch_key).expect("routes");
        assert_eq!(routes.source_keys.len(), 2);
        let default = routes.default_source.clone().unwrap();
        let def_src = snap
            .sources
            .get(&(ch_key.clone(), default.clone()))
            .expect("default source");
        assert_eq!(
            def_src.kind,
            crate::playback_catalog::SourceKind::Http,
            "UHD first"
        );

        let mut q = std::collections::HashMap::new();
        q.insert("style".to_string(), "play".to_string());
        q.insert("base".to_string(), "http://engine".to_string());
        let m3u = build_m3u(&state, &HeaderMap::new(), &q).await;
        assert!(!m3u.contains("SECRET123"), "credential leaked: {m3u}");
        assert!(!m3u.contains("10.0.0.5"), "operator host leaked: {m3u}");
        assert!(!m3u.contains("183.59.168.166"), "fcc leaked: {m3u}");
        // HLS entry first with basename sub-path, multicast second, both under
        // the channel/source keys; single-source channel omits its source key.
        let lines: Vec<&str> = m3u.lines().filter(|l| l.starts_with("http")).collect();
        assert_eq!(lines.len(), 3, "{m3u}");
        let http_src_key = def_src.source_key.as_str();
        assert_eq!(
            lines[0],
            format!(
                "http://engine/play/CCTV1/{}/index.m3u8$单播-UHD",
                http_src_key
            )
        );
        assert!(lines[1].starts_with("http://engine/play/CCTV1/s"));
        assert!(lines[1].ends_with("$组播-HD"));
        assert_eq!(
            lines[2], "http://engine/play/GDTV$组播-HD",
            "single-source channel omits the source key"
        );
        assert!(m3u.contains(&format!(
            "catchup-source=\"http://engine/play/CCTV1/{}?playseek=${{(b)yyyyMMddHHmmss}}-${{(e)yyyyMMddHHmmss}}\"",
            http_src_key
        )), "{m3u}");
        assert!(m3u.contains("catchup-days=\"7\""), "{m3u}");

        // Legacy style stays unchanged (raw operator-derived paths).
        let mut ql = std::collections::HashMap::new();
        ql.insert("style".to_string(), "legacy".to_string());
        ql.insert("base".to_string(), "http://engine".to_string());
        let legacy = build_m3u(&state, &HeaderMap::new(), &ql).await;
        assert!(legacy
            .contains("http://engine/http/10.0.0.5:8080/hls/index.m3u8?accountinfo=SECRET123"));
        assert!(legacy.contains("http://engine/rtp/239.77.0.86:5146?fcc=183.59.168.166:8027"));

        // TXT export: both styles, no M3U `$tag`, group headers by default and
        // optional `?group=0` / `?name=indexed`.
        use super::build_txt;
        let txt_play = build_txt(&state, &HeaderMap::new(), &q, "play").await;
        assert!(txt_play.starts_with("央视,#genre#\n"), "{txt_play}");
        assert!(
            txt_play.contains("卫视,#genre#\n广东卫视,http://engine/play/GDTV\n"),
            "{txt_play}"
        );
        assert!(!txt_play.contains('$'), "no M3U tag in TXT: {txt_play}");
        assert!(!txt_play.contains("SECRET123"));
        assert!(!txt_play.contains("10.0.0.5"));
        assert!(
            txt_play.contains(&format!(
                "CCTV-1综合,http://engine/play/CCTV1/{}/index.m3u8\n",
                http_src_key
            )),
            "{txt_play}"
        );
        let txt_legacy = build_txt(&state, &HeaderMap::new(), &ql, "legacy").await;
        assert!(txt_legacy.contains(
            "CCTV-1综合,http://engine/http/10.0.0.5:8080/hls/index.m3u8?accountinfo=SECRET123\n"
        ));
        assert!(txt_legacy.contains("广东卫视,http://engine/rtp/239.77.0.90:5146\n"));
        let mut q_plain = q.clone();
        q_plain.insert("group".into(), "0".into());
        q_plain.insert("name".into(), "indexed".into());
        let txt_plain = build_txt(&state, &HeaderMap::new(), &q_plain, "play").await;
        assert!(!txt_plain.contains("#genre#"), "{txt_plain}");
        assert!(txt_plain.contains("CCTV-1综合 2,"), "{txt_plain}");

        // Rebuild after accountinfo rotation: keys stay the same; source list
        // order in DB flips but quality order/default stays the same.
        let rotated = sources1.replace("SECRET123", "ROTATED456");
        sqlx::query("UPDATE logical_channels SET sources = ? WHERE number = 1")
            .bind(&rotated)
            .execute(&pool)
            .await
            .unwrap();
        state.reload_channels().await;
        state.refresh_playback_catalog().await;
        let snap2 = state.playback_catalog.snapshot();
        let routes2 = snap2.channels.get(&ch_key).expect("routes after refresh");
        assert_eq!(
            routes2.source_keys, routes.source_keys,
            "source keys stable"
        );
        assert_eq!(
            snap2.by_channel_id.get(&1).map(String::as_str),
            Some("CCTV1")
        );
        let default2 = routes2.default_source.clone().unwrap();
        let def2 = snap2.sources.get(&(ch_key.clone(), default2)).unwrap();
        assert_eq!(def2.fixed_query, "accountinfo=ROTATED456");
        assert!(keyed_channel_catchup(
            &load_channels(&state, None).await[0],
            "http://engine",
            &snap2,
            &ch_key,
            &CatchupCfg::off(),
        )
        .is_some());
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn legacy_export_is_default_and_play_config_requires_admin_for_legacy() {
        use crate::admin_token::{AdminToken, Mode};
        use axum::http::HeaderMap;
        use omni_core_logic::settings::PlaybackSettings;

        let admin = AdminToken::new(Mode::All, "secret-token");
        let headers = HeaderMap::new();

        // Default config is legacy: anonymous legacy is allowed out of the box.
        let defaults = PlaybackSettings::default();
        assert_eq!(defaults.effective_export_style(), "legacy");
        assert!(legacy_export_permitted(&defaults, &admin, &headers, None));

        // Explicit play config: anonymous legacy is refused; an admin token
        // (query/cookie) allows it.
        let mut play = PlaybackSettings::default();
        play.export_style = "play".to_string();
        assert!(!legacy_export_permitted(&play, &admin, &headers, None));
        assert!(legacy_export_permitted(
            &play,
            &admin,
            &headers,
            Some("style=legacy&admin_token=secret-token")
        ));
        let mut cookie_headers = HeaderMap::new();
        cookie_headers.insert(
            axum::http::header::COOKIE,
            "omniiptv_admin_token=secret-token".parse().unwrap(),
        );
        assert!(legacy_export_permitted(
            &play,
            &admin,
            &cookie_headers,
            Some("style=legacy")
        ));
        assert!(!legacy_export_permitted(
            &play,
            &admin,
            &headers,
            Some("style=legacy&admin_token=wrong")
        ));

        let mut forced = PlaybackSettings::default();
        forced.symbolic_enabled = false;
        assert!(legacy_export_permitted(
            &forced,
            &AdminToken::new(Mode::All, ""),
            &headers,
            None
        ));
    }

    /// The Hunan dual-source list attaches the same catch-up template to both
    /// the multicast and the unicast line. Once the import merges them into one
    /// channel, every exported entry must carry the channel replay (pointing at
    /// the unicast source), and the original `tvg-source` tag must survive the
    /// round-trip.
    #[test]
    fn merged_dual_source_channel_exports_catchup_and_extra_tags_on_both_entries() {
        let mcast_url = "http://12.12.12.254:8090/rtp/239.76.253.151:9000?fcc=124.232.149.47:15970";
        let uni_url = "http://12.12.12.254:8090/http/124.232.231.172:8089/000000002000/201500000063/index.m3u8?zte_offset=30&ispcode=2";
        let tpl = "http://12.12.12.254:8090/http/124.232.231.172:8089/000000002000/201500000063/index.m3u8?starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}";
        assert!(is_multicast_live_url(mcast_url));
        assert!(!is_multicast_live_url(uni_url));

        let mut mcast = OutSource {
            operator: String::new(),
            url: mcast_url.into(),
            source_type: SourceType::Multicast,
            tag: None,
            catchup: Some("default".into()),
            catchup_source: Some(tpl.into()),
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
            extra: BTreeMap::from([("tvg-source".to_string(), "组播".to_string())]),
        };
        // Even a multicast line that carries catch-up metadata must never be
        // chosen as the channel's replay source.
        mcast.catchup_source = Some(tpl.into());
        let uni = OutSource {
            operator: String::new(),
            url: uni_url.into(),
            source_type: SourceType::Unicast,
            tag: None,
            catchup: Some("default".into()),
            catchup_source: Some(tpl.into()),
            catchup_days: None,
            catchup_supported: None,
            catchup_window_days: None,
            extra: BTreeMap::from([("tvg-source".to_string(), "单播".to_string())]),
        };
        let c = OutChannel {
            number: 1,
            name: "CCTV1".into(),
            group: Some("央视".into()),
            logo: None,
            tvg: Some("201500000063".into()),
            sources: vec![mcast, uni],
        };
        let replay = channel_catchup(&c, BASE, &CatchupCfg::off()).expect("unicast feeds replay");
        assert!(
            replay.template.contains("124.232.231.172:8089"),
            "{}",
            replay.template
        );
        assert!(
            !replay.template.contains("239.76.253.151"),
            "replay must not point at the multicast source: {}",
            replay.template
        );
        for (i, src) in c.sources.iter().enumerate() {
            let entry = m3u_entry_for_source(&c, src, i, false, BASE, Some(&replay));
            let extinf = entry.to_extinf();
            assert!(
                extinf.contains("catchup=\"default\""),
                "entry {i} lost catchup: {extinf}"
            );
            assert!(
                extinf.contains("catchup-source="),
                "entry {i} lost catchup-source: {extinf}"
            );
            let expect_tag = if i == 0 { "组播" } else { "单播" };
            assert!(
                extinf.contains(&format!("tvg-source=\"{expect_tag}\"")),
                "entry {i} lost tvg-source: {extinf}"
            );
        }
    }

    #[test]
    fn unified_quality_label_uses_operator_and_omits_empty_segments() {
        let mut s = tagged("rtp://239.1.1.1:1234", "组播-HD-50fps", None);
        s.operator = "telecom".into();
        assert_eq!(
            super::render_export_label(&s, "{operator}-{mode}-{quality}").as_deref(),
            Some("电信-组播-HD")
        );
        s.operator = "mobile".into();
        s.tag = Some("单播-UHD".into());
        assert_eq!(
            super::render_export_label(&s, "{operator}-{mode}-{quality}").as_deref(),
            Some("移动-组播-UHD")
        );
        s.operator = String::new();
        assert_eq!(
            super::render_export_label(&s, "{operator}-{mode}-{quality}").as_deref(),
            Some("组播-UHD")
        );
        s.tag = None;
        assert_eq!(
            super::render_export_label(&s, "{operator}-{mode}-{quality}").as_deref(),
            Some("组播")
        );
    }

    #[test]
    fn line_filter_matches_direct_metadata_and_owner_interface() {
        use super::{playlist_sources_filtered, ExportFilter, IfaceMeta};
        use std::collections::HashMap;
        let stored = r#"[
            {"id":1,"url":"rtp://239.1.1.1:5140","role":"official","owner":"interface:7"},
            {"id":2,"url":"rtp://239.1.1.2:5140","role":"official","owner":"interface:8"},
            {"id":3,"url":"rtp://239.1.1.3:5140","role":"manual"}
        ]"#;
        let mut ifaces = HashMap::new();
        ifaces.insert(7, IfaceMeta { profile: "gd".into(), operator: "telecom".into(), province: "GD".into(), city: "441900".into(), service_region: "DG".into(), line_id: 11, line_key: "GD-441900-telecom-city".into() });
        ifaces.insert(8, IfaceMeta { profile: "hn".into(), operator: "telecom".into(), province: "HN".into(), city: "430700".into(), service_region: "CD".into(), line_id: 12, line_key: "HN-430700-telecom-city".into() });
        let f = ExportFilter { line: Some("GD-441900-telecom-city".into()), ..Default::default() };
        let urls = playlist_sources_filtered(stored, 0, &f, &ifaces);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].url, "rtp://239.1.1.1:5140");
        assert_eq!(urls[0].operator, "telecom");
        // numeric line id also works
        let f2 = ExportFilter { line: Some("12".into()), ..Default::default() };
        let urls2 = playlist_sources_filtered(stored, 0, &f2, &ifaces);
        assert_eq!(urls2.len(), 1);
        assert_eq!(urls2[0].url, "rtp://239.1.1.2:5140");
        // missing metadata excluded unless include_untagged
        let f3 = ExportFilter { line: Some("missing".into()), include_untagged: true, ..Default::default() };
        assert_eq!(playlist_sources_filtered(stored, 0, &f3, &ifaces).len(), 1);
    }

    #[test]
    fn export_label_template_combines_components_and_custom_text() {
        let multicast = tagged("rtp://239.1.1.1:1234", "组播-HD", None);
        let unicast = tagged("http://h/live.smil", "单播-UHD", None);
        assert_eq!(
            super::render_export_label(&multicast, "{mode}-{quality}").as_deref(),
            Some("组播-HD")
        );
        assert_eq!(
            super::render_export_label(&unicast, "[{qname}·{quality}] {mode}").as_deref(),
            Some("[超高清·UHD] 单播")
        );
        assert_eq!(
            super::render_export_label(&multicast, "{tag}").as_deref(),
            Some("组播-HD")
        );
        // An untagged source renders mode-only combinations cleanly and an
        // empty template result appends no `$` suffix at all.
        let mut untagged = tagged("rtp://239.1.1.1:1234", "组播-HD", None);
        untagged.tag = None;
        assert_eq!(
            super::render_export_label(&untagged, "{mode}-{quality}").as_deref(),
            Some("组播")
        );
        assert_eq!(super::render_export_label(&untagged, "{tag}"), None);
        let cfg = super::ExportLabelCfg {
            enabled: true,
            template: "{quality}/{mode}".into(),
        };
        assert_eq!(
            super::output_tag(&multicast, &cfg).as_deref(),
            Some("HD/组播")
        );
        let off = super::ExportLabelCfg {
            enabled: false,
            template: "{mode}-{quality}".into(),
        };
        assert_eq!(super::output_tag(&multicast, &off), None);
    }

    #[test]
    fn export_label_template_validation_rejects_bad_placeholders() {
        assert_eq!(
            super::normalize_export_label_template("  {mode}·{quality}  ").unwrap(),
            "{mode}·{quality}"
        );
        assert!(super::normalize_export_label_template("{tag}").is_ok());
        assert!(super::normalize_export_label_template("").is_err());
        assert!(super::normalize_export_label_template("{foo}-{quality}").is_err());
        assert!(super::normalize_export_label_template("{quality").is_err());
        assert!(super::normalize_export_label_template("bad$tag").is_err());
        assert!(super::normalize_export_label_template("line\nbreak").is_err());
    }
    #[test]
    fn operator_filter_uses_source_metadata_or_interface_owner_and_excludes_untagged() {
        use super::{playlist_sources_filtered, ExportFilter, IfaceMeta};
        use std::collections::HashMap;
        let stored = r#"[
            {"id":1,"url":"rtp://239.1.1.1:5140","role":"official","owner":"interface:7"},
            {"id":2,"url":"rtp://239.1.1.2:5140","role":"official","owner":"interface:8"},
            {"id":3,"url":"rtp://239.1.1.3:5140","role":"manual"}
        ]"#;
        let mut ifaces = HashMap::new();
        ifaces.insert(7, IfaceMeta { profile: "gd".into(), operator: "telecom".into(), province: "GD".into(), city: "441900".into(), service_region: "DG".into(), line_id: 0, line_key: String::new() });
        ifaces.insert(8, IfaceMeta { profile: "hn".into(), operator: "unicast".into(), province: "HN".into(), city: "430700".into(), service_region: "CD".into(), line_id: 0, line_key: String::new() });
        let f = ExportFilter { operator: Some("telecom".into()), ..Default::default() };
        let urls = playlist_sources_filtered(stored, 0, &f, &ifaces);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].url, "rtp://239.1.1.1:5140");
        let f2 = ExportFilter { operator: Some("telecom".into()), include_untagged: true, ..Default::default() };
        assert_eq!(playlist_sources_filtered(stored, 0, &f2, &ifaces).len(), 2);
        let f3 = ExportFilter { province: Some("HN".into()), city: Some("430700".into()), ..Default::default() };
        let urls3 = playlist_sources_filtered(stored, 0, &f3, &ifaces);
        assert_eq!(urls3.len(), 1);
        assert_eq!(urls3[0].url, "rtp://239.1.1.2:5140");
    }

    #[test]
    fn out_logo_uses_registry_for_index_matched_channels() {
        use super::out_logo;
        let src = "https://gcore.jsdelivr.net/gh/CGG888/m3u-logos@main/tv/CCTV1.png";
        // Legacy index-matched row: channel intent is empty, registry is healthy.
        assert_eq!(
            out_logo(true, None, Some("ok"), Some("cctv-1.png"), Some(src)).as_deref(),
            Some("/logos/cctv-1.png")
        );
        assert_eq!(
            out_logo(false, None, Some("ok"), Some("cctv-1.png"), Some(src)).as_deref(),
            Some(src)
        );
        // Adopted intent behaves exactly like a normal remote logo.
        assert_eq!(
            out_logo(true, Some(src.into()), Some("ok"), Some("cctv-1.png"), Some(src)).as_deref(),
            Some("/logos/cctv-1.png")
        );
        // Stale registry keeps the original intent; failed download still
        // exposes the matched upstream URL instead of dropping the logo.
        assert_eq!(
            out_logo(true, Some(src.into()), Some("missing"), Some("cctv-1.png"), Some(src)).as_deref(),
            Some(src)
        );
        assert_eq!(
            out_logo(true, None, Some("missing"), None, Some(src)).as_deref(),
            Some(src)
        );
        assert_eq!(out_logo(true, None, Some("missing"), None, None), None);
        assert_eq!(
            out_logo(true, Some("/logos/mine.png".into()), None, None, None).as_deref(),
            Some("/logos/mine.png")
        );
    }

}

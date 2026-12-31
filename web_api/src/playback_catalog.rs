//! Symbolic playback catalog: stable channel/source keys, in-memory routing
//! records, and the keyed query merger.
//!
//! The catalog is built from the channel manager (loaded from SQLite) plus the
//! IPTV interface seek profiles. Keys are persisted in
//! `playback_channel_keys` / `playback_source_keys` so a re-import, source
//! reorder, channel rename or `accountinfo` rotation never changes an already
//! exported URL. Requests are served from an immutable snapshot; rebuilds swap
//! it atomically after a DB commit.

use omni_compat::AtomicU64;
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use omni_core_logic::channel_manager::{Channel, ChannelSource};
use omni_core_logic::settings::Settings;
use omni_core_network::PlaybackLookup;
use sqlx::{Pool, Sqlite};

use crate::seek::{self, SeekConfig, SeekProfile};

/// Source access kind, derived from the operator URL scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Multicast,
    Http,
    Rtsp,
    /// No TLS proxy in the engine: kept direct in exports, never keyed.
    HttpsDirect,
    Unsupported,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Multicast => "multicast",
            SourceKind::Http => "http",
            SourceKind::Rtsp => "rtsp",
            SourceKind::HttpsDirect => "https",
            SourceKind::Unsupported => "unsupported",
        }
    }

    pub fn is_proxied(self) -> bool {
        matches!(
            self,
            SourceKind::Multicast | SourceKind::Http | SourceKind::Rtsp
        )
    }
}

/// Parsed operator URL (path and query kept byte-for-byte).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlParts {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    /// Query without the leading `?`.
    pub query: String,
}

/// Replay base derived from a catch-up template: where a `playseek` request
/// must go, which fixed operator parameters it carries, and the dynamic seek
/// parameters (with `${(b)…}`/`${(e)…}` placeholders) the player expands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayTarget {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub fixed_query: String,
    /// e.g. `playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}` (no leading ?)
    pub dynamic_template: String,
}

/// One source record in the immutable catalog snapshot.
#[derive(Debug, Clone)]
pub struct PlaybackSource {
    pub channel_id: u32,
    pub channel_key: String,
    pub source_key: String,
    /// Original index in the channel's `sources` array (health markers use it).
    pub source_index: usize,
    pub source_id: u32,
    pub kind: SourceKind,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    /// Operator's fixed query string (may contain `accountinfo` etc). Stays in
    /// memory and is injected upstream; never exported.
    pub fixed_query: String,
    /// Multicast FCC server parsed from `fixed_query` (`fcc=`).
    pub fcc: Option<String>,
    /// Multicast egress NIC: resolved from source metadata (`line_id` /
    /// `interface_id` → `line_bindings`) or a legacy `rtp://iface@…` prefix.
    pub iface: Option<String>,
    /// FCC egress NIC: resolved from source metadata / `line_bindings`, or a
    /// legacy `fcc_iface=…` query.
    pub fcc_iface: Option<String>,
    /// Replay base parsed from the operator catch-up template, when absolute
    /// or parameter-only with extra fixed params.
    pub replay: Option<ReplayTarget>,
    pub owner: String,
    /// Interface-level overlay only (empty = inherit global `[timeshift]`).
    pub interface_profile: SeekProfile,
    pub quality_rank: u8,
    pub role_rank: u8,
    pub tag: Option<String>,
    pub catchup_source: Option<String>,
    pub catchup_days: Option<u32>,
    pub catchup_supported: Option<bool>,
    pub catchup_window_days: Option<u32>,
    pub domain: String,
    pub role: String,
    pub region: String,
    pub service_region: String,
    pub url: String,
}

impl PlaybackSource {
    /// Effective seek profile for a request: interface overlay on global.
    pub fn effective_profile(&self, settings: &Settings) -> SeekProfile {
        SeekProfile::from_settings(&settings.timeshift).overlay(self.interface_profile.clone())
    }

    /// Effective `SeekConfig` (enabled from the global switch).
    pub fn seek_config<'a>(&'a self, settings: &'a Settings, p: &'a SeekProfile) -> SeekConfig<'a> {
        p.as_config(settings.timeshift.enabled)
    }
}

/// Per-channel route summary (source keys in display order).
#[derive(Debug, Clone, Default)]
pub struct ChannelRoutes {
    pub channel_key: String,
    pub source_keys: Vec<String>,
    pub default_source: Option<String>,
}

/// Immutable catalog snapshot.
#[derive(Debug, Default)]
pub struct CatalogSnapshot {
    pub version: u64,
    pub ready: bool,
    pub built_at_ms: i64,
    pub channels: HashMap<String, ChannelRoutes>,
    pub sources: HashMap<(String, String), Arc<PlaybackSource>>,
    pub by_channel_id: HashMap<u32, String>,
    pub channel_count: usize,
    pub source_count: usize,
}

impl CatalogSnapshot {
    /// Resolve a keyed entry. `source = None` → channel default (quality-first).
    pub fn resolve(&self, channel: &str, source: Option<&str>) -> Option<Arc<PlaybackSource>> {
        let routes = self.channels.get(channel)?;
        let key = match source {
            Some(s) => s,
            None => routes.default_source.as_deref()?,
        };
        self.sources
            .get(&(channel.to_string(), key.to_string()))
            .cloned()
    }

    /// Find the catalog record for one exported source URL.
    pub fn source_for_url(&self, channel_id: u32, url: &str) -> Option<Arc<PlaybackSource>> {
        let channel_key = self.by_channel_id.get(&channel_id)?;
        let want = url.trim();
        self.sources_of(channel_key)
            .into_iter()
            .find(|s| s.url == want)
    }

    /// Iterate a channel's sources in quality-first order.
    pub fn sources_of(&self, channel: &str) -> Vec<Arc<PlaybackSource>> {
        let Some(routes) = self.channels.get(channel) else {
            return Vec::new();
        };
        routes
            .source_keys
            .iter()
            .filter_map(|k| self.sources.get(&(channel.to_string(), k.clone())).cloned())
            .collect()
    }
}

/// Shared catalog handle held by `AppState`.
pub struct PlaybackCatalog {
    lookup: PlaybackLookup,
    snapshot: RwLock<Arc<CatalogSnapshot>>,
    last_error: RwLock<Option<String>>,
    build_lock: tokio::sync::Mutex<()>,
    next_version: AtomicU64,
}

impl PlaybackCatalog {
    pub fn new(lookup: PlaybackLookup) -> Self {
        Self {
            lookup,
            snapshot: RwLock::new(Arc::new(CatalogSnapshot::default())),
            last_error: RwLock::new(None),
            build_lock: tokio::sync::Mutex::new(()),
            next_version: AtomicU64::new(1),
        }
    }

    pub fn lookup(&self) -> PlaybackLookup {
        self.lookup.clone()
    }

    pub fn snapshot(&self) -> Arc<CatalogSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_ready(&self) -> bool {
        self.snapshot().ready
    }

    /// Rebuild the snapshot from the current channels/interfaces and publish it
    /// (full snapshot + front-server multicast lookup) atomically. On failure
    /// the previous snapshot stays in service.
    pub async fn rebuild(&self, db: &Pool<Sqlite>, settings: &Settings, channels: &[Channel]) {
        let _guard = self.build_lock.lock().await;
        let version = self.next_version.fetch_add(1, Ordering::Relaxed);
        match build_snapshot(db, settings, channels, version).await {
            Ok(snapshot) => {
                let enabled = settings.playback.symbolic_enabled;
                let mut defaults = HashMap::new();
                let mut pinned = HashMap::new();
                for routes in snapshot.channels.values() {
                    if let Some(def) = routes.default_source.as_deref() {
                        if let Some(src) = snapshot
                            .sources
                            .get(&(routes.channel_key.clone(), def.to_string()))
                        {
                            if let (SourceKind::Multicast, Some(route)) =
                                (src.kind, multicast_route(src))
                            {
                                defaults.insert(routes.channel_key.clone(), route);
                            }
                        }
                    }
                    for key in &routes.source_keys {
                        if let Some(src) = snapshot
                            .sources
                            .get(&(routes.channel_key.clone(), key.clone()))
                        {
                            if let (SourceKind::Multicast, Some(route)) =
                                (src.kind, multicast_route(src))
                            {
                                pinned.insert((routes.channel_key.clone(), key.clone()), route);
                            }
                        }
                    }
                }
                let mut by_addr: HashMap<(Ipv4Addr, u16), (Option<String>, Option<String>)> =
                    HashMap::new();
                for src in snapshot.sources.values() {
                    if src.kind != SourceKind::Multicast {
                        continue;
                    }
                    let Ok(ip) = src.host.parse::<Ipv4Addr>() else { continue };
                    let entry = by_addr.entry((ip, src.port)).or_insert((None, None));
                    if entry.0.is_none() {
                        entry.0 = src.iface.clone();
                    }
                    if entry.1.is_none() {
                        entry.1 = src.fcc_iface.clone();
                    }
                }
                self.lookup
                    .update(enabled, true, snapshot.version, defaults, pinned, by_addr);
                *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(snapshot);
                *self.last_error.write().unwrap_or_else(|e| e.into_inner()) = None;
            }
            Err(e) => {
                tracing::warn!("playback catalog rebuild failed: {}", e);
                *self.last_error.write().unwrap_or_else(|e| e.into_inner()) = Some(e);
            }
        }
    }
}

fn multicast_route(src: &PlaybackSource) -> Option<omni_core_network::MulticastRoute> {
    if src.kind != SourceKind::Multicast {
        return None;
    }
    let ip: Ipv4Addr = src.host.parse().ok()?;
    Some(omni_core_network::MulticastRoute {
        ip,
        port: src.port,
        fcc: src.fcc.clone(),
        iface: src.iface.clone(),
        fcc_iface: src.fcc_iface.clone(),
    })
}

/// Every IPv4 address this host owns, plus loopback. Used to recognise a
/// gateway URL that points back at this engine (see
/// [`retarget_self_gateway_multicast`]).
fn local_ipv4_addrs() -> HashSet<Ipv4Addr> {
    let mut ips = HashSet::new();
    ips.insert(Ipv4Addr::LOCALHOST);
    for iface in crate::net_ifaces::list() {
        if let Some(ip) = crate::net_ifaces::ipv4_of(&iface.name) {
            ips.insert(ip);
        }
    }
    ips
}

fn is_local_host(host: &str, local_ips: &HashSet<Ipv4Addr>) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    h.parse::<Ipv4Addr>()
        .map(|ip| local_ips.contains(&ip))
        .unwrap_or(false)
}

/// Rewrite `http://<this host>:<server port>/http/<authority>/<path>[?q]`
/// (this engine's own HTTP proxy route, used by gateway-style M3U lists) to the
/// direct operator URL `http://<authority>/<path>[?q]`.
///
/// Proxying it through the keyed `/play` handler would connect back to this
/// engine pinned to the unicast interface (`SO_BINDTODEVICE pppoe-IPTV`), which
/// cannot reach the LAN address and fails with a timeout; the catch-up template
/// has the same shape, so replay must be unwrapped too.
fn unwrap_self_http_proxy(
    raw: &str,
    local_ips: &HashSet<Ipv4Addr>,
    self_port: u16,
) -> Option<String> {
    let t = raw.trim();
    let (scheme, rest) = t.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let (authority, path_query) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => return None,
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, 80u16),
    };
    if port != self_port || !is_local_host(host, local_ips) {
        return None;
    }
    let (path, query) = match path_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_query, None),
    };
    let inner = path.strip_prefix("/http/")?;
    if inner.is_empty() {
        return None;
    }
    let inner = if inner.contains('/') {
        inner.to_string()
    } else {
        format!("{}/", inner)
    };
    Some(match query {
        Some(q) if !q.is_empty() => format!("http://{}?{}", inner, q),
        _ => format!("http://{}", inner),
    })
}

/// A stored source that points at this engine's own `/http/<authority>/…`
/// proxy route is a gateway-style spelling of the operator unicast URL. Unwrap
/// its live target (and its catch-up template) so keyed playback/replay proxies
/// straight to the operator instead of looping back to ourselves.
fn unwrap_self_gateway_http(
    record: &mut PlaybackSource,
    src: &ChannelSource,
    local_ips: &HashSet<Ipv4Addr>,
    self_port: u16,
) {
    if record.kind != SourceKind::Http
        || record.port != self_port
        || !is_local_host(&record.host, local_ips)
    {
        return;
    }
    let Some(inner) = unwrap_self_http_proxy(&record.url, local_ips, self_port) else {
        return;
    };
    let Some(parts) = parse_url_parts(&inner) else {
        return;
    };
    record.scheme = parts.scheme;
    record.host = parts.host;
    record.port = parts.port;
    record.path = parts.path;
    record.fixed_query = parts.query;
    let catchup = src
        .catchup_source
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| unwrap_self_http_proxy(t, local_ips, self_port).unwrap_or_else(|| t.to_string()));
    record.replay = parse_replay_target(
        catchup.as_deref(),
        &record.scheme,
        &record.host,
        record.port,
        &record.path,
        &record.fixed_query,
    );
}

/// `http://<this host>:<server port>/(rtp|udp|live)/<group>:<port>?fcc=...`
/// is this engine's own multicast gateway spelled as an HTTP URL. Proxying it
/// over HTTP to ourselves puts a second TCP hop (and its backpressure) in the
/// middle of the FCC burst; classify it as what it really is — a multicast
/// source — so `/play/<key>` takes the same direct zero-copy multicast/FCC
/// path as `rtp://...` (fcc parsed from the URL query).
fn retarget_self_gateway_multicast(
    record: &mut PlaybackSource,
    url: &str,
    local_ips: &HashSet<Ipv4Addr>,
    self_port: u16,
) {
    if record.kind != SourceKind::Http || record.port != self_port {
        return;
    }
    if !is_local_host(&record.host, local_ips) {
        return;
    }
    let Some(addr) = omni_core_network::parse_multicast_addr(url) else {
        return;
    };
    if !addr.multicast_ip.is_multicast() {
        return;
    }
    let query = url
        .split_once('?')
        .map(|(_, q)| q.split('#').next().unwrap_or(q))
        .unwrap_or("");
    record.kind = SourceKind::Multicast;
    record.scheme = "rtp".to_string();
    record.host = addr.multicast_ip.to_string();
    record.port = addr.port;
    record.path.clear();
    record.fixed_query = query.to_string();
    record.fcc = query_param(query, "fcc");
    record.replay = None;
}

/// Rebuild the catalog from `AppState`'s live channel table. Called after
/// channel/interface mutations and by the periodic reconciler.
pub async fn refresh_playback_catalog(state: &crate::state::AppState) {
    let channels = state.channel_manager.read().await.get_channels().await;
    state
        .playback_catalog
        .rebuild(&state.db, &state.settings, &channels)
        .await;
}

/// Background reconciler (safety net for any mutation path that forgot an
/// explicit refresh): every 30s rebuild only when the cheap signature changed.
pub fn spawn_reconciler(state: Arc<crate::state::AppState>) {
    tokio::spawn(async move {
        let mut last_sig: u64 = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let sig = catalog_signature(&state).await;
            if sig != last_sig {
                last_sig = sig;
                refresh_playback_catalog(&state).await;
            }
        }
    });
}

async fn catalog_signature(state: &crate::state::AppState) -> u64 {
    let channels = state.channel_manager.read().await.get_channels().await;
    let mut h = Fnv::new(0xcbf29ce484222325);
    for c in &channels {
        h.write(c.id.to_string().as_bytes());
        h.write(c.name.as_bytes());
        for s in &c.sources {
            h.write(s.url.as_bytes());
            h.write(s.role.as_bytes());
            h.write(s.owner.as_bytes());
            if let Some(cs) = &s.catchup_source {
                h.write(cs.as_bytes());
            }
        }
    }
    let rows: Vec<(i64, String, String, String, String)> = sqlx::query_as(
        "SELECT id, seek_name, seek_end_name, seek_offset, default_timezone
           FROM iptv_interfaces ORDER BY id",
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    for r in rows {
        h.write(r.0.to_string().as_bytes());
        h.write(r.1.as_bytes());
        h.write(r.2.as_bytes());
        h.write(r.3.as_bytes());
        h.write(r.4.as_bytes());
    }
    h.finish()
}

// ---------------------------------------------------------------------------
// Key generation / persistence
// ---------------------------------------------------------------------------

struct Fnv {
    state: u64,
}

impl Fnv {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.state ^= *b as u64;
            self.state = self.state.wrapping_mul(0x100000001b3);
        }
    }
    fn finish(&self) -> u64 {
        // final avalanche so short inputs spread well
        let mut z = self.state;
        z ^= z >> 30;
        z = z.wrapping_mul(0xbf58476d1ce4e5b9);
        z ^= z >> 27;
        z = z.wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

fn hash_hex(input: &str, chars: usize) -> String {
    let mut a = Fnv::new(0xcbf29ce484222325);
    a.write(input.as_bytes());
    let mut b = Fnv::new(0x9e3779b97f4a7c15);
    b.write(input.as_bytes());
    let s = format!("{:016x}{:016x}", a.finish(), b.finish());
    s[..chars.min(s.len())].to_string()
}

/// Keep `[A-Za-z0-9_-]`, collapse anything else to `-`, trim host-like tails.
fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
            last_dash = false;
        } else if ch == '-' {
            if !last_dash && !out.is_empty() {
                out.push('-');
                last_dash = true;
            }
        } else {
            // Non-ASCII or punctuation breaks a hostname-like key; replace with
            // a separating dash so the readable part survives where possible.
            if !last_dash && !out.is_empty() {
                out.push('-');
                last_dash = true;
            }
        }
    }
    out.trim_matches('-').to_string()
}

fn channel_key_candidate(tvg: Option<&str>, name: &str, channel_id: u32) -> String {
    for raw in [tvg.unwrap_or(""), name] {
        let slug = slugify(raw);
        // Pure punctuation or only tiny fragments produce noise; require at
        // least 2 alphanumeric chars.
        if slug.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 2 {
            let base = if slug.len() > 48 {
                slug[..48].to_string()
            } else {
                slug
            };
            return base;
        }
    }
    format!("ch{}", channel_id)
}

fn source_fingerprint(s: &ChannelSource) -> String {
    let scheme_rest = s.url.split_once("://");
    let (scheme, rest) = match scheme_rest {
        Some((a, b)) => (a.to_ascii_lowercase(), b),
        None => (String::new(), s.url.as_str()),
    };
    // Normalise authority + path, deliberately excluding query *values* so
    // accountinfo / fcc rotation does not change the source key.
    let mut fp = String::new();
    for part in [&s.domain, &s.role, &s.region, &s.service_region] {
        fp.push_str(part.trim().to_ascii_lowercase().as_str());
        fp.push('|');
    }
    fp.push_str(&scheme);
    fp.push('|');
    if scheme == "rtp" || scheme == "udp" {
        // rtp://[iface@]ip:port[?fcc=...]
        let rest = rest.rsplit('@').next().unwrap_or(rest);
        let (authority, _q) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        fp.push_str(&authority.trim().to_ascii_lowercase());
    } else if let Some(parts) = parse_url_parts(&s.url) {
        fp.push_str(&parts.host.to_ascii_lowercase());
        fp.push(':');
        fp.push_str(&parts.port.to_string());
        fp.push_str(&parts.path);
        // Include sorted non-sensitive query *keys* only (their values are
        // treated as volatile credentials/tokens).
        let mut keys: Vec<String> = parts
            .query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                p.split_once('=')
                    .map(|(k, _)| k)
                    .unwrap_or(p)
                    .trim()
                    .to_ascii_lowercase()
            })
            .filter(|k| !crate::iptv_interface::is_sensitive_query_key(k) && k != "fcc")
            .collect();
        keys.sort();
        keys.dedup();
        fp.push('?');
        fp.push_str(&keys.join("&"));
    } else {
        fp.push_str(s.url.trim());
    }
    fp
}

/// Generate/persist keys and build the catalog snapshot.
async fn build_snapshot(
    db: &Pool<Sqlite>,
    settings: &Settings,
    channels: &[Channel],
    version: u64,
) -> Result<CatalogSnapshot, String> {
    // DB tvg ids (logical_channels.epg_channel_id) keyed by channel number/id.
    let tvg_rows: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT COALESCE(number, 0), epg_channel_id FROM logical_channels")
            .fetch_all(db)
            .await
            .unwrap_or_default();
    let mut tvg_by_id: HashMap<u32, String> = HashMap::new();
    for (num, tvg) in tvg_rows {
        if let Some(t) = tvg {
            if !t.trim().is_empty() {
                tvg_by_id.insert(num.max(0) as u32, t);
            }
        }
    }

    // Existing key mappings.
    let ch_rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT channel_id, key FROM playback_channel_keys")
            .fetch_all(db)
            .await
            .map_err(|e| format!("read playback_channel_keys: {}", e))?;
    let mut existing_channel_keys: HashMap<u32, String> = HashMap::new();
    let mut used_channel_keys: HashSet<String> = HashSet::new();
    for (id, key) in ch_rows {
        if id >= 0 {
            existing_channel_keys.insert(id as u32, key.clone());
        }
        used_channel_keys.insert(key);
    }

    let src_rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT channel_id, fingerprint, source_key FROM playback_source_keys")
            .fetch_all(db)
            .await
            .map_err(|e| format!("read playback_source_keys: {}", e))?;
    let mut existing_source_keys: HashMap<(u32, String), String> = HashMap::new();
    let mut used_source_keys: HashMap<u32, HashSet<String>> = HashMap::new();
    for (cid, fp, key) in src_rows {
        if cid >= 0 {
            existing_source_keys.insert((cid as u32, fp), key.clone());
            used_source_keys.entry(cid as u32).or_default().insert(key);
        }
    }

    // Interface seek profiles.
    let if_rows: Vec<(i64, String, String, String, String)> = sqlx::query_as(
        "SELECT id, seek_name, seek_end_name, seek_offset, default_timezone
           FROM iptv_interfaces",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();
    let interface_profiles: HashMap<i64, SeekProfile> = if_rows
        .into_iter()
        .map(|(id, n, e, o, tz)| (id, SeekProfile::from_parts(&n, &e, &o, &tz)))
        .collect();

    // Per-line egress NICs and interface → line mapping. Playback resolves
    // multicast/FCC NICs from these instead of URL prefixes; legacy URLs that
    // still carry `iface@` / `fcc_iface=` keep working (explicit wins).
    let line_rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, COALESCE(multicast_interface,''), COALESCE(fcc_interface,'') FROM line_bindings",
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();
    let iface_line_rows: Vec<(i64, i64)> =
        sqlx::query_as("SELECT id, COALESCE(line_id,0) FROM iptv_interfaces")
            .fetch_all(db)
            .await
            .unwrap_or_default();
    let egress = EgressMaps {
        line_nics: line_rows.into_iter().map(|(id, m, f)| (id, (m, f))).collect(),
        iface_lines: iface_line_rows.into_iter().collect(),
    };

    let now = now_ms();
    // A source URL that points back at this engine's own HTTP multicast gateway
    // (`http://<this host>:<server port>/rtp/<group>:<port>?fcc=...`) must be
    // routed straight to the multicast/FCC path instead of being HTTP-proxied
    // to itself. The self-proxy added a second TCP copy and backpressure chain
    // on the FCC burst (observed in the field: burst throttled below the live
    // rate, operator unicast loss, multicast holes, multi-second catch-up).
    let local_ips = local_ipv4_addrs();
    let self_port = settings.server.port;
    let mut snapshot = CatalogSnapshot {
        version,
        ready: true,
        built_at_ms: now,
        ..Default::default()
    };

    for channel in channels {
        if channel.id == 0 {
            // A channel without a number cannot be addressed by the engine's id
            // based APIs either; skip it rather than mint a conflicting key.
            continue;
        }
        let channel_key = if let Some(k) = existing_channel_keys.get(&channel.id) {
            k.clone()
        } else {
            let base = channel_key_candidate(
                tvg_by_id.get(&channel.id).map(String::as_str),
                &channel.name,
                channel.id,
            );
            let mut candidate = base.clone();
            if used_channel_keys.contains(&candidate) {
                candidate = format!("{}-{}", base, channel.id);
                let mut n = 2;
                while used_channel_keys.contains(&candidate) {
                    candidate = format!("{}-{}-{}", base, channel.id, n);
                    n += 1;
                }
            }
            sqlx::query(
                "INSERT INTO playback_channel_keys (channel_id, key, created_at_ms, updated_at_ms)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT(channel_id) DO UPDATE SET key = excluded.key, updated_at_ms = excluded.updated_at_ms",
            )
            .bind(channel.id as i64)
            .bind(&candidate)
            .bind(now)
            .bind(now)
            .execute(db)
            .await
            .map_err(|e| format!("persist channel key {}: {}", channel.id, e))?;
            used_channel_keys.insert(candidate.clone());
            candidate
        };
        existing_channel_keys
            .entry(channel.id)
            .or_insert_with(|| channel_key.clone());
        snapshot
            .by_channel_id
            .insert(channel.id, channel_key.clone());

        let mut records: Vec<(usize, PlaybackSource)> = Vec::new();
        let mut seen_urls: HashSet<String> = HashSet::new();
        for (idx, src) in channel.sources.iter().enumerate() {
            let url = src.url.trim();
            if url.is_empty() || !seen_urls.insert(url.to_string()) {
                continue;
            }
            let fp = source_fingerprint(src);
            let src_key = if let Some(k) = existing_source_keys.get(&(channel.id, fp.clone())) {
                k.clone()
            } else {
                let base = format!("s{}", hash_hex(&fp, 8));
                let used = used_source_keys.entry(channel.id).or_default();
                let mut candidate = base.clone();
                let mut n = 2;
                while used.contains(&candidate) {
                    candidate = format!("{}-{}", base, n);
                    n += 1;
                }
                sqlx::query(
                    "INSERT INTO playback_source_keys
                        (channel_id, fingerprint, source_key, created_at_ms, updated_at_ms)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT(channel_id, fingerprint) DO UPDATE SET updated_at_ms = excluded.updated_at_ms",
                )
                .bind(channel.id as i64)
                .bind(&fp)
                .bind(&candidate)
                .bind(now)
                .bind(now)
                .execute(db)
                .await
                .map_err(|e| format!("persist source key {}/{}: {}", channel.id, idx, e))?;
                used.insert(candidate.clone());
                candidate
            };

            let tag = src
                .extra
                .get("tag")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let n = src.name.trim();
                    (!n.is_empty()).then(|| n.to_string())
                });
            let quality_rank = crate::playlist_export::quality_rank_tag(tag.as_deref());
            let role_rank = role_rank(&src.role);
            let interface_profile = owner_interface_id(&src.owner)
                .and_then(|id| interface_profiles.get(&id).cloned())
                .unwrap_or_default();

            let mut record = build_source_record(
                channel.id,
                &channel_key,
                src_key,
                idx,
                src,
                tag,
                quality_rank,
                role_rank,
                interface_profile,
                &egress,
            );
            retarget_self_gateway_multicast(&mut record, &src.url, &local_ips, self_port);
            unwrap_self_gateway_http(&mut record, src, &local_ips, self_port);
            records.push((idx, record));
        }

        // Quality-first display order; ties keep role order then stored order.
        records.sort_by(|(ia, a), (ib, b)| {
            b.quality_rank
                .cmp(&a.quality_rank)
                .then_with(|| a.role_rank.cmp(&b.role_rank))
                .then_with(|| ia.cmp(ib))
        });
        let source_keys: Vec<String> = records.iter().map(|(_, r)| r.source_key.clone()).collect();
        let default_source = source_keys.first().cloned();
        for (_, rec) in &records {
            snapshot.sources.insert(
                (channel_key.clone(), rec.source_key.clone()),
                Arc::new(rec.clone()),
            );
        }
        snapshot.channels.insert(
            channel_key.clone(),
            ChannelRoutes {
                channel_key,
                source_keys,
                default_source,
            },
        );
        snapshot.channel_count += 1;
        snapshot.source_count += records.len();
    }

    Ok(snapshot)
}

fn role_rank(role: &str) -> u8 {
    match role.trim().to_ascii_lowercase().as_str() {
        "official" => 0,
        "supplement" => 1,
        _ => 2,
    }
}

fn owner_interface_id(owner: &str) -> Option<i64> {
    let (kind, id) = owner.trim().split_once(':')?;
    if !kind.eq_ignore_ascii_case("interface") {
        return None;
    }
    let id = id.trim().parse::<i64>().ok()?;
    (id > 0).then_some(id)
}

/// Per-line egress lookup used at playback time: source metadata
/// (`line_id` / `interface_id`) → `line_bindings` multicast/FCC NICs.
#[derive(Debug, Default, Clone)]
struct EgressMaps {
    line_nics: HashMap<i64, (String, String)>,
    iface_lines: HashMap<i64, i64>,
}

impl EgressMaps {
    fn resolve(&self, src: &ChannelSource) -> (Option<String>, Option<String>) {
        let mut line_id = src.line_id;
        if line_id <= 0 && src.interface_id > 0 {
            line_id = self.iface_lines.get(&src.interface_id).copied().unwrap_or(0);
        }
        if line_id <= 0 {
            return (None, None);
        }
        match self.line_nics.get(&line_id) {
            Some((mcast, fcc)) => (
                (!mcast.trim().is_empty()).then(|| mcast.trim().to_string()),
                (!fcc.trim().is_empty()).then(|| fcc.trim().to_string()),
            ),
            None => (None, None),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_source_record(
    channel_id: u32,
    channel_key: &str,
    source_key: String,
    source_index: usize,
    src: &ChannelSource,
    tag: Option<String>,
    quality_rank: u8,
    role_rank: u8,
    interface_profile: SeekProfile,
    egress: &EgressMaps,
) -> PlaybackSource {
    let url = src.url.trim().to_string();
    let lower = url.to_ascii_lowercase();
    let mut parsed_iface: Option<String> = None;
    let mut parsed_fcc_iface: Option<String> = None;
    let (kind, scheme, host, port, path, fixed_query, fcc) =
        if lower.starts_with("rtp://") || lower.starts_with("udp://") {
            let scheme = if lower.starts_with("udp://") {
                "udp"
            } else {
                "rtp"
            };
            let rest = &url[scheme.len() + 3..];
            let rest = match rest.rsplit_once('@') {
                Some((iface, tail)) if !iface.trim().is_empty() => {
                    parsed_iface = Some(iface.trim().to_string());
                    tail
                }
                _ => rest,
            };
            let (authority, query) = match rest.split_once('?') {
                Some((a, q)) => (a, q),
                None => (rest, ""),
            };
            parsed_fcc_iface = query_param(query, "fcc_iface").filter(|s| !s.trim().is_empty());
            let (ip, port_s) = authority.split_once(':').unwrap_or((authority, "0"));
            let port: u16 = port_s
                .split('/')
                .next()
                .and_then(|p| p.trim().parse().ok())
                .unwrap_or(0);
            let fcc = query_param(query, "fcc");
            (
                SourceKind::Multicast,
                scheme.to_string(),
                ip.trim().to_string(),
                port,
                String::new(),
                query.to_string(),
                fcc,
            )
        } else if let Some(parts) = parse_url_parts(&url) {
            let kind = match parts.scheme.as_str() {
                "http" => SourceKind::Http,
                "https" => SourceKind::HttpsDirect,
                "rtsp" => SourceKind::Rtsp,
                _ => SourceKind::Unsupported,
            };
            (
                kind,
                parts.scheme,
                parts.host,
                parts.port,
                parts.path,
                parts.query,
                None,
            )
        } else {
            (
                SourceKind::Unsupported,
                String::new(),
                String::new(),
                0,
                String::new(),
                String::new(),
                None,
            )
        };

    let replay = if matches!(kind, SourceKind::Http | SourceKind::Rtsp) {
        parse_replay_target(
            src.catchup_source.as_deref(),
            &scheme,
            &host,
            port,
            &path,
            &fixed_query,
        )
    } else {
        None
    };

    PlaybackSource {
        channel_id,
        channel_key: channel_key.to_string(),
        source_key,
        source_index,
        source_id: src.id,
        kind,
        scheme,
        host,
        port,
        path,
        fixed_query,
        fcc,
        iface: parsed_iface.or_else(|| egress.resolve(src).0),
        fcc_iface: parsed_fcc_iface.or_else(|| egress.resolve(src).1),
        replay,
        owner: src.owner.clone(),
        interface_profile,
        quality_rank,
        role_rank,
        tag,
        catchup_source: src.catchup_source.clone(),
        catchup_days: src.catchup_days,
        catchup_supported: src.catchup_supported,
        catchup_window_days: src.catchup_window_days,
        domain: src.domain.clone(),
        role: src.role.clone(),
        region: src.region.clone(),
        service_region: src.service_region.clone(),
        url,
    }
}

fn query_param(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.trim().eq_ignore_ascii_case(name) && !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

/// Parse an absolute `scheme://host[:port]/path[?query]` URL.
pub fn parse_url_parts(url: &str) -> Option<UrlParts> {
    let t = url.trim();
    let (scheme, rest) = t.split_once("://")?;
    let scheme = scheme.trim().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "rtsp") {
        return None;
    }
    let (authority, path_query) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let default_port = match scheme.as_str() {
        "http" | "ws" => 80,
        "https" | "wss" => 443,
        "rtsp" => 554,
        _ => 0,
    };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal: [::1]:554
        let end = stripped.find(']')?;
        let host = format!("[{}]", &stripped[..end]);
        let tail = &stripped[end + 1..];
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            (h.to_string(), port)
        } else {
            (authority.to_string(), default_port)
        }
    } else {
        (authority.to_string(), default_port)
    };
    let (path, query) = match path_query.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path_query, ""),
    };
    let path = if path.is_empty() {
        "/".to_string()
    } else {
        path.to_string()
    };
    Some(UrlParts {
        scheme,
        host,
        port,
        path,
        query: query.to_string(),
    })
}

fn has_placeholder(s: &str) -> bool {
    s.contains("${(b)") || s.contains("${(e)") || s.contains("{b}") || s.contains("{e}")
}

/// Split a query into `(fixed_without_placeholders, dynamic_with_placeholders)`.
fn split_template_query(query: &str) -> (String, String) {
    let mut fixed = Vec::new();
    let mut dynamic = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        if has_placeholder(pair) {
            dynamic.push(pair.to_string());
        } else {
            fixed.push(pair.to_string());
        }
    }
    (fixed.join("&"), dynamic.join("&"))
}

/// Parse the operator catch-up template into a keyed replay target.
///
/// * Absolute template (`rtsp://…?fixed&playseek=${(b)}-${(e)}`): replay uses
///   the template's own authority/path and its *static* query params; the
///   dynamic seek params are what the player expands and sends via `/play`.
/// * Parameter-only template (`?playseek=…` or `playseek=…`): replay uses the
///   live target plus any static params from the template.
/// * Returns `None` when there is no template or it has no dynamic placeholder
///   (caller falls back to the legacy template for that source).
pub fn parse_replay_target(
    template: Option<&str>,
    live_scheme: &str,
    live_host: &str,
    live_port: u16,
    live_path: &str,
    live_fixed: &str,
) -> Option<ReplayTarget> {
    let tpl = template?.trim();
    if tpl.is_empty() {
        return None;
    }
    let lower = tpl.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("rtsp://")
    {
        let parts = parse_url_parts(tpl)?;
        if parts.scheme == "https" {
            return None;
        }
        let (fixed, dynamic) = split_template_query(&parts.query);
        if dynamic.is_empty() {
            return None;
        }
        Some(ReplayTarget {
            scheme: parts.scheme,
            host: parts.host,
            port: parts.port,
            path: parts.path,
            fixed_query: fixed,
            dynamic_template: dynamic,
        })
    } else {
        // Parameter-only segment: `?…`, `&…`, or bare `key=value&…`.
        let rest = tpl
            .strip_prefix('?')
            .or_else(|| tpl.strip_prefix('&'))
            .unwrap_or(tpl);
        let (fixed_extra, dynamic) = split_template_query(rest);
        if dynamic.is_empty() {
            return None;
        }
        let fixed_query = match (live_fixed.trim(), fixed_extra.is_empty()) {
            ("", _) => fixed_extra,
            (a, true) => a.to_string(),
            (a, false) => format!("{}&{}", a, fixed_extra),
        };
        Some(ReplayTarget {
            scheme: live_scheme.to_string(),
            host: live_host.to_string(),
            port: live_port,
            path: live_path.to_string(),
            fixed_query,
            dynamic_template: dynamic,
        })
    }
}

/// Query params that must never be accepted from a keyed client (credentials /
/// engine internals). Mirrors `iptv_interface`'s preview-masking list.
fn blocked_client_param(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    crate::iptv_interface::is_sensitive_query_key(&k) || k == "fcc"
}

/// The target a keyed request should be forwarded to (live vs replay base).
#[derive(Debug, Clone)]
pub struct EffectiveTarget {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub fixed_query: String,
    /// The request asks for a replay window: keyed handler also needs this to
    /// mark HLS child URIs so segment requests keep using the replay target.
    pub replay: bool,
}

/// Decide live vs replay target for a keyed request.
///
/// A request "asks for replay" when its client query carries a non-empty
/// recognised seek parameter. If the source has a parsed catch-up template,
/// the request goes to that replay base (which may differ from the live URL);
/// otherwise it stays on the live base.
pub fn keyed_target(
    source: &PlaybackSource,
    client_query: Option<&str>,
    cfg: &SeekConfig<'_>,
) -> EffectiveTarget {
    let wants_replay = client_query
        .map(|q| seek::is_catchup(q.strip_prefix('?').unwrap_or(q), cfg))
        .unwrap_or(false);
    if wants_replay {
        if let Some(r) = &source.replay {
            return EffectiveTarget {
                scheme: r.scheme.clone(),
                host: r.host.clone(),
                port: r.port,
                path: r.path.clone(),
                fixed_query: r.fixed_query.clone(),
                replay: true,
            };
        }
    }
    EffectiveTarget {
        scheme: source.scheme.clone(),
        host: source.host.clone(),
        port: source.port,
        path: source.path.clone(),
        fixed_query: source.fixed_query.clone(),
        replay: wants_replay,
    }
}

/// Merge the stored operator fixed query with the keyed client query.
///
/// Rules (see plan §5.3):
/// 1. server fixed params are the base and keep their bytes;
/// 2. seek-window parameters from the client are kept and may override a
///    same-named server param (that is the value the player asked to shift);
/// 3. same-named non-seek params: server wins;
/// 4. blocked/sensitive params from the client are always dropped;
/// 5. engine knobs (`seek_name`, `seek_offset`, internal replay marker) are
///    dropped from the client; replay target selection already happened.
pub fn merge_keyed_query(
    fixed_query: &str,
    client_query: Option<&str>,
    cfg: &SeekConfig<'_>,
) -> String {
    merge_keyed_query_mode(fixed_query, client_query, cfg, true)
}

/// `strict_client_sensitive = false` is used for HLS child / sub-path
/// requests: upstream playlists may carry per-segment tokens (`token=`,
/// `sign=`) that must round-trip, while the server's fixed query still wins
/// on same-named parameters and sensitive names in it are never echoed from
/// the client.
pub fn merge_keyed_query_for_subpath(
    fixed_query: &str,
    client_query: Option<&str>,
    cfg: &SeekConfig<'_>,
) -> String {
    merge_keyed_query_mode(fixed_query, client_query, cfg, false)
}

fn merge_keyed_query_mode(
    fixed_query: &str,
    client_query: Option<&str>,
    cfg: &SeekConfig<'_>,
    strict_client_sensitive: bool,
) -> String {
    let client = client_query.unwrap_or("");
    let client = client.strip_prefix('?').unwrap_or(client);
    let mut client_pairs: Vec<(String, String)> = Vec::new();
    for pair in client.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k.trim().is_empty() {
            continue;
        }
        if seek::is_engine_param_name(k) || k.trim() == "__r" {
            continue;
        }
        if strict_client_sensitive && blocked_client_param(k) && !seek::is_seek_param_name(k, cfg) {
            continue;
        }
        client_pairs.push((k.to_string(), v.to_string()));
    }

    let mut out: Vec<String> = Vec::new();
    let mut seen_seek_from_client: HashSet<String> = HashSet::new();
    for pair in fixed_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
        if seek::is_seek_param_name(key, cfg) {
            // Client value (if any) replaces the server placeholder/value.
            if let Some((_, v)) = client_pairs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key.trim()))
            {
                out.push(format!("{}={}", key.trim(), v));
                seen_seek_from_client.insert(key.trim().to_ascii_lowercase());
            } else {
                out.push(pair.to_string());
            }
            continue;
        }
        out.push(pair.to_string());
    }
    for (k, v) in &client_pairs {
        let is_seek = seek::is_seek_param_name(k, cfg);
        let lower = k.trim().to_ascii_lowercase();
        if is_seek {
            if seen_seek_from_client.contains(&lower) {
                continue;
            }
            // A seek param the server fixed query did not have.
            let already = out.iter().any(|p| {
                p.split_once('=')
                    .map(|(x, _)| x.eq_ignore_ascii_case(k.trim()))
                    .unwrap_or(false)
            });
            if already {
                continue;
            }
            out.push(format!("{}={}", k.trim(), v));
            continue;
        }
        // Non-seek client params: server same-name wins; otherwise pass
        // through (HLS segment query round-trip etc.).
        let shadowed_by_fixed = fixed_query.split('&').any(|p| {
            p.split_once('=')
                .map(|(x, _)| x.trim().eq_ignore_ascii_case(k.trim()))
                .unwrap_or(false)
        });
        let already = out.iter().any(|p| {
            p.split_once('=')
                .map(|(x, _)| x.eq_ignore_ascii_case(k.trim()))
                .unwrap_or(false)
        });
        if shadowed_by_fixed || already {
            continue;
        }
        out.push(format!("{}={}", k.trim(), v));
    }
    out.join("&")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core_logic::channel_manager::SourceHealth;

    fn src(id: u32, url: &str, tag: Option<&str>) -> ChannelSource {
        let mut s = ChannelSource::new(id, String::new(), url.to_string(), id as u8);
        if let Some(t) = tag {
            s.extra.insert("tag".to_string(), t.to_string());
        }
        s
    }

    #[test]
    fn key_slug_and_quality_ordering_are_stable() {
        assert_eq!(
            channel_key_candidate(Some("CCTV1"), "CCTV-1综合", 12),
            "CCTV1"
        );
        assert_eq!(
            channel_key_candidate(Some("CCTV-1"), "CCTV-1综合", 12),
            "CCTV-1"
        );
        assert_eq!(channel_key_candidate(None, "CCTV-5+", 5), "CCTV-5");
        // Pure Chinese name → channel id fallback.
        assert_eq!(channel_key_candidate(None, "湖南卫视", 77), "ch77");
        assert_eq!(
            crate::playlist_export::quality_rank_tag(Some("组播-超高清-50fps")),
            3
        );
        assert_eq!(
            crate::playlist_export::quality_rank_tag(Some("单播-HD-50fps")),
            2
        );
        assert_eq!(crate::playlist_export::quality_rank_tag(Some("x")), 0);
    }

    #[test]
    fn source_fingerprint_ignores_volatile_query_values() {
        let mut a = src(
            1,
            "http://10.0.0.5:8080/live.smil?mode=1&accountinfo=AAA&fcc=1.2.3.4:80",
            None,
        );
        a.domain = "op".into();
        a.role = "official".into();
        let mut b = a.clone();
        b.url = "http://10.0.0.5:8080/live.smil?mode=1&accountinfo=BBB&fcc=5.6.7.8:90".into();
        assert_eq!(source_fingerprint(&a), source_fingerprint(&b));
        let mut c = b.clone();
        c.url = "http://10.0.0.5:8080/other.smil?mode=1&accountinfo=BBB".into();
        assert_ne!(source_fingerprint(&a), source_fingerprint(&c));
    }

    #[test]
    fn parses_operator_urls_and_multicast_fcc() {
        let p = parse_url_parts("http://10.0.0.5:8080/live/x.smil?a=1&b=2").unwrap();
        assert_eq!(
            (p.scheme.as_str(), p.host.as_str(), p.port),
            ("http", "10.0.0.5", 8080)
        );
        assert_eq!(p.path, "/live/x.smil");
        assert_eq!(p.query, "a=1&b=2");
        let p = parse_url_parts("rtsp://gw.example/PLTV/a.smil?x=1").unwrap();
        assert_eq!(
            (p.scheme.as_str(), p.host.as_str(), p.port),
            ("rtsp", "gw.example", 554)
        );
        assert_eq!(p.path, "/PLTV/a.smil");
        assert_eq!(parse_url_parts("rtp://239.1.1.1:5146"), None);
    }

    #[test]
    fn replay_target_splits_fixed_and_dynamic_params() {
        let tpl = "http://gw:8080/http/10.0.0.5:8080/live.smil?rrsip=1.2.3.4&accountinfo=SECRET&playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}";
        let r = parse_replay_target(Some(tpl), "rtsp", "10.0.0.6", 554, "/live.smil", "mode=1")
            .expect("replay target");
        assert_eq!(r.scheme, "http");
        assert_eq!(r.host, "gw");
        assert_eq!(r.port, 8080);
        assert_eq!(r.path, "/http/10.0.0.5:8080/live.smil");
        assert_eq!(r.fixed_query, "rrsip=1.2.3.4&accountinfo=SECRET");
        assert_eq!(
            r.dynamic_template,
            "playseek=${(b)yyyyMMddHHmmss}-${(e)yyyyMMddHHmmss}"
        );

        // Parameter-only template reuses the live base (+ static extras).
        let r = parse_replay_target(
            Some("?mode=1&starttime=${(b)}&endtime=${(e)}"),
            "rtsp",
            "10.0.0.6",
            554,
            "/live.smil",
            "accountinfo=X",
        )
        .expect("param-only replay");
        assert_eq!(r.host, "10.0.0.6");
        assert_eq!(r.fixed_query, "accountinfo=X&mode=1");
        assert_eq!(r.dynamic_template, "starttime=${(b)}&endtime=${(e)}");

        // No placeholder → no keyed replay target (export keeps legacy template).
        assert!(
            parse_replay_target(Some("http://gw/x?foo=bar"), "rtsp", "h", 554, "/", "").is_none()
        );
        assert!(parse_replay_target(None, "rtsp", "h", 554, "/", "").is_none());
        // https catch-up is not proxied.
        assert!(parse_replay_target(
            Some("https://gw/x?playseek=${(b)}"),
            "http",
            "h",
            80,
            "/",
            ""
        )
        .is_none());
    }

    #[test]
    fn merge_query_injects_credentials_and_filters_client_params() {
        let cfg = SeekConfig {
            enabled: true,
            name: None,
            end_name: None,
            offset: None,
            default_timezone: None,
        };
        let fixed = "rrsip=1.2.3.4&accountinfo=SECRET&tenantId=8601&playseek=OLD";
        let merged = merge_keyed_query(
            fixed,
            Some("playseek=20261223080000&accountinfo=EVIL&rrsip=evil&foo=1&seek_name=bad&seek_offset=999"),
            &cfg,
        );
        assert_eq!(
            merged,
            "rrsip=1.2.3.4&accountinfo=SECRET&tenantId=8601&playseek=20261223080000&foo=1"
        );
        // No fixed query: engine knobs and sensitive params are still dropped.
        let merged = merge_keyed_query(
            "",
            Some("token=abc&accountinfo=x&playseek=20261223080000&foo=bar"),
            &cfg,
        );
        assert_eq!(merged, "playseek=20261223080000&foo=bar");
        // Empty client window keeps server value; parameter-only seek is added.
        let merged = merge_keyed_query(
            fixed,
            Some("starttime=20261223080000&endtime=20261224080000"),
            &cfg,
        );
        assert!(merged.contains("accountinfo=SECRET"));
        assert!(merged.contains("playseek=OLD"));
        assert!(merged.contains("starttime=20261223080000"));
        assert!(merged.ends_with("endtime=20261224080000"));
    }

    #[test]
    fn line_binding_resolves_multicast_and_fcc_egress_from_metadata() {
        let mut s = src(1, "rtp://239.77.0.86:5146?fcc=183.59.168.166:8027", None);
        s.line_id = 7;
        let egress = EgressMaps {
            line_nics: HashMap::from([(7, ("pppoe-IPTV".to_string(), "pppoe-FCC".to_string()))]),
            iface_lines: HashMap::new(),
        };
        let rec = build_source_record(
            9,
            "CCTV1",
            "sabc".into(),
            0,
            &s,
            None,
            2,
            0,
            SeekProfile::default(),
            &egress,
        );
        assert_eq!(rec.iface.as_deref(), Some("pppoe-IPTV"));
        assert_eq!(rec.fcc_iface.as_deref(), Some("pppoe-FCC"));
        // Interface id resolves to its line when line_id is absent.
        let mut via_iface = src(1, "rtp://239.77.0.86:5146", None);
        via_iface.interface_id = 42;
        let egress2 = EgressMaps {
            line_nics: HashMap::from([(7, ("pppoe-IPTV".to_string(), String::new()))]),
            iface_lines: HashMap::from([(42, 7)]),
        };
        let rec3 = build_source_record(
            9,
            "CCTV1",
            "sabc".into(),
            0,
            &via_iface,
            None,
            2,
            0,
            SeekProfile::default(),
            &egress2,
        );
        assert_eq!(rec3.iface.as_deref(), Some("pppoe-IPTV"));
        assert_eq!(rec3.fcc_iface, None);
        // Legacy URL prefix still wins over metadata.
        let mut legacy = src(1, "rtp://eth9@239.77.0.86:5146?fcc=1.2.3.4:8027&fcc_iface=eth9", None);
        legacy.line_id = 7;
        let rec2 = build_source_record(
            9,
            "CCTV1",
            "sabc".into(),
            0,
            &legacy,
            None,
            2,
            0,
            SeekProfile::default(),
            &egress,
        );
        assert_eq!(rec2.iface.as_deref(), Some("eth9"));
        assert_eq!(rec2.fcc_iface.as_deref(), Some("eth9"));
    }

    #[test]
    fn build_source_record_maps_kinds_and_fcc() {
        let mut s = src(
            1,
            "rtp://239.77.0.86:5146?fcc=183.59.168.166:8027",
            Some("组播-HD-50fps"),
        );
        s.role = "official".into();
        let rec = build_source_record(
            9,
            "CCTV1",
            "sabc".into(),
            0,
            &s,
            s.extra.get("tag").cloned(),
            2,
            0,
            SeekProfile::default(),
            &EgressMaps::default(),
        );
        assert_eq!(rec.kind, SourceKind::Multicast);
        assert_eq!(rec.host, "239.77.0.86");
        assert_eq!(rec.port, 5146);
        assert_eq!(rec.fcc.as_deref(), Some("183.59.168.166:8027"));
        assert_eq!(rec.tag.as_deref(), Some("组播-HD-50fps"));

        let s = src(2, "http://10.0.0.5:8080/live.m3u8?accountinfo=SECRET", None);
        let rec = build_source_record(
            9,
            "CCTV1",
            "sdef".into(),
            1,
            &s,
            None,
            0,
            2,
            SeekProfile::default(),
            &EgressMaps::default(),
        );
        assert_eq!(rec.kind, SourceKind::Http);
        assert_eq!(rec.path, "/live.m3u8");
        assert_eq!(rec.fixed_query, "accountinfo=SECRET");
        assert!(rec.replay.is_none());
        let _ = SourceHealth::Healthy; // keep import used in tests
    }

    #[test]
    fn self_gateway_http_multicast_url_takes_the_direct_multicast_route() {
        let mut ips = HashSet::new();
        ips.insert("12.12.12.254".parse::<Ipv4Addr>().unwrap());
        let s = src(
            1,
            "http://12.12.12.254:8090/rtp/239.76.253.100:9000?fcc=124.232.149.47:15970",
            None,
        );
        let mut rec = build_source_record(
            1,
            "hnws",
            "s1".into(),
            0,
            &s,
            None,
            0,
            0,
            SeekProfile::default(),
            &EgressMaps::default(),
        );
        assert_eq!(rec.kind, SourceKind::Http);
        retarget_self_gateway_multicast(&mut rec, &s.url, &ips, 8090);
        assert_eq!(rec.kind, SourceKind::Multicast);
        assert_eq!(rec.host, "239.76.253.100");
        assert_eq!(rec.port, 9000);
        assert_eq!(rec.fcc.as_deref(), Some("124.232.149.47:15970"));

        // Same URL but a foreign host or another server port: keep the proxy.
        let mut other_port = build_source_record(
            1,
            "hnws",
            "s1".into(),
            0,
            &s,
            None,
            0,
            0,
            SeekProfile::default(),
            &EgressMaps::default(),
        );
        retarget_self_gateway_multicast(&mut other_port, &s.url, &ips, 8091);
        assert_eq!(other_port.kind, SourceKind::Http);

        let foreign = src(
            2,
            "http://10.0.0.9:8090/rtp/239.76.253.100:9000?fcc=124.232.149.47:15970",
            None,
        );
        let mut foreign_rec = build_source_record(
            1,
            "hnws",
            "s2".into(),
            1,
            &foreign,
            None,
            0,
            0,
            SeekProfile::default(),
            &EgressMaps::default(),
        );
        retarget_self_gateway_multicast(&mut foreign_rec, &foreign.url, &ips, 8090);
        assert_eq!(foreign_rec.kind, SourceKind::Http);

        // The HLS unicast proxy URL on the same host stays HTTP.
        let hls = src(
            3,
            "http://12.12.12.254:8090/http/124.232.231.172:8089/000000002000/201500000219/index.m3u8?zte_offset=30",
            None,
        );
        let mut hls_rec = build_source_record(
            1,
            "hnws",
            "s3".into(),
            2,
            &hls,
            None,
            0,
            0,
            SeekProfile::default(),
            &EgressMaps::default(),
        );
        retarget_self_gateway_multicast(&mut hls_rec, &hls.url, &ips, 8090);
        assert_eq!(hls_rec.kind, SourceKind::Http);
    }

    #[test]
    fn self_gateway_http_proxy_url_is_unwrapped_for_keyed_playback_and_replay() {
        let mut ips = HashSet::new();
        ips.insert("12.12.12.254".parse::<Ipv4Addr>().unwrap());
        let catchup = "http://12.12.12.254:8090/http/124.232.231.172:8089/000000002000/201500000063/index.m3u8?starttime=${(b)yyyyMMdd|UTC}T${(b)HHmmss|UTC}&endtime=${(e)yyyyMMdd|UTC}T${(e)HHmmss|UTC}";
        let mut s = src(
            1,
            "http://12.12.12.254:8090/http/124.232.231.172:8089/000000002000/201500000063/index.m3u8?zte_offset=30&ispcode=2",
            None,
        );
        s.catchup_source = Some(catchup.to_string());
        let mut rec = build_source_record(
            1,
            "hnws",
            "s1".into(),
            0,
            &s,
            None,
            0,
            0,
            SeekProfile::default(),
            &EgressMaps::default(),
        );
        assert_eq!(rec.kind, SourceKind::Http);
        assert_eq!(rec.host, "12.12.12.254");
        unwrap_self_gateway_http(&mut rec, &s, &ips, 8090);
        assert_eq!(rec.host, "124.232.231.172");
        assert_eq!(rec.port, 8089);
        assert_eq!(rec.path, "/000000002000/201500000063/index.m3u8");
        assert_eq!(rec.fixed_query, "zte_offset=30&ispcode=2");
        // `url` stays the stored source URL so catalog lookups by URL still hit.
        assert_eq!(rec.url, s.url);
        let replay = rec.replay.as_ref().expect("catch-up target parsed");
        assert_eq!(replay.host, "124.232.231.172");
        assert_eq!(replay.port, 8089);
        assert_eq!(replay.path, "/000000002000/201500000063/index.m3u8");
        assert!(replay.dynamic_template.contains("starttime=${(b)"));
        assert!(replay.dynamic_template.contains("endtime=${(e)"));
    }
}

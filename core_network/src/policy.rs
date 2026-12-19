//! Join-admission policy: a logical channel may stream only one multicast
//! source at a time.
//!
//! Player clients often hold several candidate URLs per channel (primary +
//! backups from the playlist). Without a guard, a viewer zap would join every
//! candidate simultaneously — each join pulls a full-rate multicast stream
//! from the ISP/ONT, so N candidates ≈ N× the channel's bandwidth for one
//! viewer, multiplied again by the number of concurrent users.
//!
//! This policy lets the engine enforce "one active source per channel":
//! requests for a channel's *backup* multicast source are refused at the
//! front server and redirected (HTTP 302) to that channel's *active* source,
//! so only the currently-selected source is ever joined.
//!
//! The table is rebuilt (cheaply) whenever channels are loaded, imported, or
//! when a channel switches sources. Addresses that belong to no logical
//! channel stay unmanaged — the raw `/rtp/<ip:port>` direct-proxy mode keeps
//! working for database-less setups.

use omni_compat::AtomicU64;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// A multicast source identity (address only — the front server runs with a
/// single global receive interface, so the interface is not part of the key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceAddr {
    pub multicast_ip: Ipv4Addr,
    pub port: u16,
}

impl SourceAddr {
    pub fn new(multicast_ip: Ipv4Addr, port: u16) -> Self {
        Self { multicast_ip, port }
    }
}

/// Path markers that all mean "this URL names a multicast source the engine (or
/// another gateway) serves". `/udp/` is the udpxy-compatible alias of `/rtp/`
/// and `/live/` is the console alias, so for admission/identity purposes all
/// three are exactly equivalent.
const MCAST_PATH_MARKERS: [&str; 3] = ["/rtp/", "/udp/", "/live/"];

/// Earliest `(index, marker_len)` of any multicast path marker in `url`.
fn find_mcast_path_marker(url: &str) -> Option<(usize, usize)> {
    MCAST_PATH_MARKERS
        .iter()
        .filter_map(|m| url.find(m).map(|i| (i, m.len())))
        .min_by_key(|(i, _)| *i)
}

/// Parse the multicast address out of a channel source URL.
///
/// Accepts both native forms and the HTTP-proxy form used by players:
/// - `rtp://239.1.1.1:5146` / `rtp://eth2@239.1.1.1:5146` / `udp://…`
/// - `http://host:port/rtp/239.1.1.1:5146` — any leading scheme/path as long
///   as it contains `/rtp/`, `/udp/` (udpxy alias) or `/live/` before the
///   address
/// Trailing query/fragment/whitespace after the port is tolerated.
/// Non-multicast URLs (http/rtsp streams without a multicast path) return `None`.
pub fn parse_multicast_addr(url: &str) -> Option<SourceAddr> {
    let url = url.trim();
    let candidate: &str = if let Some((pos, len)) = find_mcast_path_marker(url) {
        // HTTP-proxy style: whatever follows the marker up to the port.
        &url[pos + len..]
    } else {
        // Native rtp:// / udp:// with an optional interface prefix.
        let lower = url
            .get(..7.min(url.len()))
            .unwrap_or(url)
            .to_ascii_lowercase();
        if lower.starts_with("rtp://") || lower.starts_with("udp://") {
            let rest = &url[6..];
            rest.rsplit('@').next().unwrap_or(rest)
        } else {
            return None;
        }
    };
    // Cut any trailing query / fragment / whitespace after the port.
    let addr_part = candidate
        .split(|c: char| c == '?' || c == '#' || c.is_ascii_whitespace())
        .next()
        .unwrap_or(candidate);
    let (ip_str, port_str) = addr_part.rsplit_once(':')?;
    let multicast_ip: Ipv4Addr = ip_str.parse().ok()?;
    let port: u16 = port_str.parse().ok()?;
    Some(SourceAddr { multicast_ip, port })
}

/// How a source URL delivers the stream. Ordered best-first, so the smallest
/// value wins when several spellings of one source compete (see
/// [`prefer_source`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceForm {
    /// `rtp://ip:port` / `udp://ip:port`: the engine joins the group itself
    /// (shared join, single-viewer fast path, watchdog coverage).
    Direct = 0,
    /// `http(s)://<gateway>/(rtp|udp|live)/<ip:port>`: an HTTP hop through a
    /// gateway (possibly this engine itself, which costs a loopback round trip).
    Gateway = 1,
    /// Anything else: unicast URLs and opaque strings.
    Other = 2,
}

/// Canonical identity of a channel source URL plus its delivery form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceIdentity {
    /// Equal keys mean "the very same upstream stream/source".
    pub key: String,
    pub form: SourceForm,
}

/// Explicit interface prefix of a native multicast URL (`rtp://eth2@ip:port`),
/// lowercased. `None` = the default receive interface.
fn explicit_iface(url: &str) -> Option<String> {
    let head = url.get(..6).unwrap_or("").to_ascii_lowercase();
    if head != "rtp://" && head != "udp://" {
        return None;
    }
    let rest = url.get(6..)?;
    match rest.rsplit_once('@') {
        Some((iface, _)) if !iface.trim().is_empty() => Some(iface.trim().to_ascii_lowercase()),
        _ => None,
    }
}

/// Length of the query string a URL carries (`0` when it has none). Used to keep
/// the richer variant when two spellings of the same source differ only in
/// parameters (e.g. a future `?fcc=`), so information is not silently lost.
fn query_len(url: &str) -> usize {
    url.split_once('?').map(|(_, q)| q.len()).unwrap_or(0)
}

/// Canonical identity of a source URL (T-32, v11 analysis).
///
/// Rules — spelling-only differences collapse, delivery paths are ranked:
/// * any URL naming a multicast address (`rtp://`, `udp://`, `[iface@]`, or any
///   host with a `/rtp/`, `/udp/`, `/live/` path) → `mcast|<iface>|<ip>:<port>`,
///   with the explicit interface kept in the key so multi-operator domains
///   (`rtp://eth2@…` vs `rtp://…`) stay distinct;
/// * unicast URLs → `url|<scheme>|<host>:<port>|<path?query>` with lowercased
///   scheme/host and default ports filled in (80/443/554);
/// * anything else → `raw|<trimmed url>`.
pub fn source_identity(url: &str) -> SourceIdentity {
    let t = url.trim();
    if let Some(addr) = parse_multicast_addr(t) {
        let iface = explicit_iface(t).unwrap_or_default();
        let form = if find_mcast_path_marker(t).is_some() {
            SourceForm::Gateway
        } else {
            SourceForm::Direct
        };
        return SourceIdentity {
            key: format!("mcast|{}|{}:{}", iface, addr.multicast_ip, addr.port),
            form,
        };
    }

    let lower = t.to_ascii_lowercase();
    if let Some(idx) = lower.find("://") {
        let scheme = lower[..idx].to_string();
        let rest = &t[idx + 3..];
        let (authority, path_query) = match rest.find(['/', '?']) {
            Some(p) => (&rest[..p], &rest[p..]),
            None => (rest, ""),
        };
        let default_port: Option<u16> = match scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            "rtsp" => Some(554),
            _ => None,
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_string(), p.to_string())
            }
            _ => (
                authority.to_string(),
                default_port.map(|p| p.to_string()).unwrap_or_default(),
            ),
        };
        let host_port = if port.is_empty() {
            host.to_ascii_lowercase()
        } else {
            format!("{}:{}", host.to_ascii_lowercase(), port)
        };
        return SourceIdentity {
            key: format!("url|{}|{}|{}", scheme, host_port, path_query),
            form: SourceForm::Other,
        };
    }

    SourceIdentity {
        key: format!("raw|{}", t),
        form: SourceForm::Other,
    }
}

/// True when both URLs denote the same source (same identity key).
pub fn same_source(a: &str, b: &str) -> bool {
    same_source_in(a, "", b, "")
}

/// [`source_identity`], with the operator/domain label (`sources[].domain`)
/// mixed into the key.
///
/// This is what makes M3 #34 work: on a single-interface box the URL alone
/// cannot tell two operators' identical multicast address apart, so the label
/// has to enter the key — otherwise the import treats them as one source and
/// **silently drops the second provider**. Empty/blank domain → the plain key,
/// so every pre-domain row (and every existing caller) keeps its behaviour.
pub fn source_identity_in(url: &str, domain: &str) -> SourceIdentity {
    let mut id = source_identity(url);
    let d = domain.trim().to_ascii_lowercase();
    if !d.is_empty() {
        id.key = format!("{}|dom:{}", id.key, d);
    }
    id
}

/// [`same_source`], but each side also carries its operator/domain label.
pub fn same_source_in(a: &str, domain_a: &str, b: &str, domain_b: &str) -> bool {
    source_identity_in(a, domain_a).key == source_identity_in(b, domain_b).key
}

/// Should `candidate` replace `current` when both are spellings of one source?
///
/// Strict-mode preference (v11 §2): a better delivery form wins (direct join
/// over a gateway HTTP hop), and at equal form the variant carrying more
/// parameters wins (superset), so future `?fcc=`/`?fec=` information survives
/// deduplication. Otherwise the first-seen entry is kept.
pub fn prefer_source(candidate: &str, current: &str) -> bool {
    prefer_source_in(candidate, "", current, "")
}

/// [`prefer_source`] with a domain per side: sources from two different
/// operators are never "the better spelling" of each other, so this is `false`
/// across domains (the keys differ).
pub fn prefer_source_in(
    candidate: &str,
    domain_candidate: &str,
    current: &str,
    domain_current: &str,
) -> bool {
    let c = source_identity_in(candidate, domain_candidate);
    let cur = source_identity_in(current, domain_current);
    if c.key != cur.key {
        return false; // not the same source — not comparable
    }
    if c.form != cur.form {
        return c.form < cur.form;
    }
    query_len(candidate) > query_len(current)
}

/// Outcome of a join-admission query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Address not referenced by any logical channel → allow as-is.
    Unmanaged,
    /// Address is the current active source of a channel → allow.
    Active,
    /// Address is a backup source of channel `0` → refuse/redirect.
    Backup(u32),
}

/// Source inventory of one logical channel, as fed into the policy table.
#[derive(Debug, Clone)]
pub struct PolicyChannel {
    pub channel_id: u32,
    /// Multicast addresses appearing among this channel's sources.
    pub sources: Vec<SourceAddr>,
    /// The multicast source currently active (None when the active source is
    /// not multicast, e.g. http/rtsp).
    pub active_multicast: Option<SourceAddr>,
}

struct PolicyInner {
    /// multicast address → logical channels that reference it
    by_addr: HashMap<SourceAddr, Vec<u32>>,
    /// channel id → channel policy (redirect target resolution)
    channels: HashMap<u32, PolicyChannel>,
}

/// Shared join-admission table. Backed by a short-held `Mutex`; reads happen
/// on every `/rtp/` request, writes on channel load/import/switch.
pub struct SourcePolicy {
    inner: Mutex<PolicyInner>,
    /// Master switch: when disabled the policy admits everything (all
    /// addresses are treated as unmanaged). Defaults to enabled.
    enabled: AtomicBool,
    /// When enabled, a viewer connecting to a channel's *backup* source is
    /// not redirected: the engine follows the player and promotes that source
    /// to the channel's current active one. Defaults to enabled.
    follow_enabled: AtomicBool,
    /// Backup-source requests redirected to the active source (diagnostics).
    redirects_total: AtomicU64,
    /// Backup-source requests rejected for lack of a multicast active target.
    rejected_no_target_total: AtomicU64,
}

impl SourcePolicy {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PolicyInner {
                by_addr: HashMap::new(),
                channels: HashMap::new(),
            }),
            enabled: AtomicBool::new(true),
            follow_enabled: AtomicBool::new(true),
            redirects_total: AtomicU64::new(0),
            rejected_no_target_total: AtomicU64::new(0),
        }
    }

    /// Whether join admission is currently enforced.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Enable/disable join admission (runtime, persisted by the caller).
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Whether viewer-selected backup sources are promoted (follow mode).
    pub fn is_follow_enabled(&self) -> bool {
        self.follow_enabled.load(Ordering::Relaxed)
    }

    /// Enable/disable follow mode (runtime, persisted by the caller).
    pub fn set_follow_enabled(&self, enabled: bool) {
        self.follow_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Promote `addr` to be the channel's current active multicast source.
    /// Returns `true` when the address is indeed one of the channel's sources.
    pub fn promote_active(&self, channel_id: u32, addr: SourceAddr) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.channels.get_mut(&channel_id) {
            Some(ch) if ch.sources.contains(&addr) => {
                ch.active_multicast = Some(addr);
                true
            }
            _ => false,
        }
    }

    /// Atomically replace the whole table. Rebuilding from a few hundred
    /// channels is negligible and avoids incremental-consistency bugs; call
    /// after channel load, M3U import, or an active-source switch.
    pub fn replace_all(&self, channels: Vec<PolicyChannel>) {
        let mut by_addr: HashMap<SourceAddr, Vec<u32>> = HashMap::new();
        for ch in &channels {
            let mut seen: Vec<SourceAddr> = Vec::new();
            for addr in &ch.sources {
                if !seen.contains(addr) {
                    seen.push(*addr);
                    by_addr.entry(*addr).or_default().push(ch.channel_id);
                }
            }
        }
        let mut map = HashMap::with_capacity(channels.len());
        for ch in channels {
            map.insert(ch.channel_id, ch);
        }
        let mut g = self.inner.lock().unwrap();
        g.by_addr = by_addr;
        g.channels = map;
    }

    /// Admission query for a join request.
    ///
    /// An address shared by several channels is allowed as soon as *any* of
    /// them uses it as its active source (shared feeds must not be blocked for
    /// a channel that legitimately streams it); it is only treated as a backup
    /// when no channel has it active.
    pub fn check(&self, addr: SourceAddr) -> Admission {
        if !self.enabled.load(Ordering::Relaxed) {
            return Admission::Unmanaged;
        }
        let g = self.inner.lock().unwrap();
        let Some(ids) = g.by_addr.get(&addr) else {
            return Admission::Unmanaged;
        };
        for id in ids {
            let active = g.channels.get(id).and_then(|c| c.active_multicast);
            if active == Some(addr) {
                return Admission::Active;
            }
        }
        Admission::Backup(ids[0])
    }

    /// Current multicast active source of a channel (redirect target).
    pub fn active_of(&self, channel_id: u32) -> Option<SourceAddr> {
        let g = self.inner.lock().unwrap();
        g.channels.get(&channel_id).and_then(|c| c.active_multicast)
    }

    /// If `addr` belongs to a logical channel, return
    /// `(channel_id, is_it_the_channel's_current_active_source)`.
    /// An address shared by several channels resolves to the one that streams
    /// it as its active source; otherwise to the first channel that lists it.
    pub fn resolve_channel(&self, addr: SourceAddr) -> Option<(u32, bool)> {
        let g = self.inner.lock().unwrap();
        let ids = g.by_addr.get(&addr)?;
        for id in ids {
            let active = g.channels.get(id).and_then(|c| c.active_multicast);
            if active == Some(addr) {
                return Some((*id, true));
            }
        }
        Some((ids[0], false))
    }

    /// Record one backup-source request redirected to the active source.
    pub fn inc_redirect(&self) {
        self.redirects_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one backup-source request rejected (no multicast active target).
    pub fn inc_rejected(&self) {
        self.rejected_no_target_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// `(managed_channels, managed_sources, redirects, no_target_rejects)`
    pub fn stats(&self) -> (usize, usize, u64, u64) {
        let g = self.inner.lock().unwrap();
        (
            g.channels.len(),
            g.by_addr.len(),
            self.redirects_total.load(Ordering::Relaxed),
            self.rejected_no_target_total.load(Ordering::Relaxed),
        )
    }
}

impl Default for SourcePolicy {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_multicast_addr_accepts_all_three_path_markers() {
        let expect = SourceAddr::new(Ipv4Addr::new(239, 77, 0, 98), 5146);
        for url in [
            "http://192.168.88.254:8089/rtp/239.77.0.98:5146",
            "http://192.168.88.254:8089/udp/239.77.0.98:5146",
            "http://192.168.88.254:8089/live/239.77.0.98:5146",
            "rtp://239.77.0.98:5146",
            "udp://239.77.0.98:5146",
            "rtp://eth2@239.77.0.98:5146",
        ] {
            assert_eq!(parse_multicast_addr(url), Some(expect), "{url}");
        }
        assert_eq!(parse_multicast_addr("http://host:80/stream.ts"), None);
    }

    /// The user-reported case: the same group spelled through `/rtp/` and
    /// `/udp/` on the same gateway is one source.
    #[test]
    fn rtp_and_udp_spellings_share_one_identity() {
        let a = "http://192.168.88.254:8089/rtp/239.77.0.98:5146";
        let b = "http://192.168.88.254:8089/udp/239.77.0.98:5146";
        assert!(same_source(a, b));
        // …and they are also the same stream as a direct join…
        assert!(same_source(a, "rtp://239.77.0.98:5146"));
        assert!(same_source(a, "udp://239.77.0.98:5146"));
        // …but the direct join is the preferred spelling.
        assert!(prefer_source("rtp://239.77.0.98:5146", a));
        assert!(!prefer_source(a, "rtp://239.77.0.98:5146"));
        // Same form: the variant carrying parameters wins (superset rule).
        assert!(prefer_source(
            "rtp://239.77.0.98:5146?fcc=10.0.0.1:15970",
            "rtp://239.77.0.98:5146"
        ));
    }

    /// An explicit interface is a different source (multi-operator domains).
    #[test]
    fn explicit_interface_is_part_of_the_identity() {
        assert!(!same_source(
            "rtp://eth2@239.77.0.98:5146",
            "rtp://239.77.0.98:5146"
        ));
        assert!(same_source(
            "rtp://eth2@239.77.0.98:5146",
            "udp://eth2@239.77.0.98:5146"
        ));
        assert!(same_source(
            "rtp://eth2@239.77.0.98:5146",
            "rtp://ETH2@239.77.0.98:5146"
        ));
    }

    /// M3 #34：同一地址被两家运营商同时使用（单接口，URL 分不出来）必须是两个源 ——
    /// 否则导入会把第二家静默丢掉。
    #[test]
    fn domain_keeps_cross_operator_same_address_apart() {
        let addr = "rtp://239.77.0.98:5146";
        // 同域（含空/默认域）仍是一个源，且域标签大小写/空格归一。
        assert!(same_source_in(addr, "ct-hunan", addr, "ct-hunan"));
        assert!(same_source_in(addr, "CT-Hunan ", addr, "ct-hunan"));
        assert!(same_source_in(addr, "", addr, ""));
        assert!(same_source_in(addr, "", addr, "   "));
        // 跨域 = 两个源。
        assert!(!same_source_in(addr, "ct-hunan", addr, "cu-hunan"));
        assert!(!same_source_in(addr, "ct-hunan", addr, ""));
        assert!(!same_source_in(addr, "", addr, "cu-hunan"));
        // 域内不同写法仍合并（T-32 行为不回退）。
        assert!(same_source_in(
            "http://192.168.88.254:8089/udp/239.77.0.98:5146",
            "ct-hunan",
            "rtp://239.77.0.98:5146",
            "ct-hunan"
        ));
        // 跨域绝不算"更好的写法"；域内直连仍胜网关跳转。
        assert!(!prefer_source_in(
            "rtp://239.77.0.98:5146",
            "cu-hunan",
            "http://192.168.88.254:8089/rtp/239.77.0.98:5146",
            "ct-hunan"
        ));
        assert!(prefer_source_in(
            "rtp://239.77.0.98:5146",
            "ct-hunan",
            "http://192.168.88.254:8089/rtp/239.77.0.98:5146",
            "ct-hunan"
        ));
        // 空域不得污染旧键。
        assert_eq!(source_identity_in(addr, "").key, source_identity(addr).key);
        assert_eq!(
            source_identity_in(addr, "  ").key,
            source_identity(addr).key
        );
        assert_ne!(
            source_identity_in(addr, "ct").key,
            source_identity(addr).key
        );
    }

    /// M3 #34：同一地址被两家运营商同时使用（单接口，URL 分不出来）必须是两个源 ——
    /// 否则导入会把第二家静默丢掉。
    #[test]

    /// Distinct addresses / ports / unicast URLs must never be merged.
    #[test]
    fn distinct_sources_keep_distinct_identities() {
        assert!(!same_source(
            "rtp://239.77.0.98:5146",
            "rtp://239.77.0.99:5146"
        ));
        assert!(!same_source(
            "rtp://239.77.0.98:5146",
            "rtp://239.77.0.98:5147"
        ));
        assert!(!same_source(
            "rtsp://10.0.0.1:554/live?playseek=1",
            "rtsp://10.0.0.1:554/live?playseek=2"
        ));
    }

    /// Unicast URLs normalise scheme/host case and fill default ports, so
    /// equivalent spellings collapse while real differences stay apart.
    #[test]
    fn unicast_urls_normalise_scheme_host_and_default_port() {
        assert!(same_source(
            "HTTP://Example.COM/live/a.ts",
            "http://example.com:80/live/a.ts"
        ));
        assert!(same_source(
            "RTSP://10.0.0.1/live",
            "rtsp://10.0.0.1:554/live"
        ));
        assert!(!same_source(
            "http://example.com/live/a.ts",
            "https://example.com/live/a.ts"
        ));
        assert!(!same_source(
            "http://example.com/live/a.ts",
            "http://example.com/live/b.ts"
        ));
        // Path/query stay case-sensitive (they identify the upstream resource).
        assert!(!same_source(
            "http://example.com/Live/a.ts",
            "http://example.com/live/a.ts"
        ));
        // A gateway path form must not be mistaken for a unicast URL.
        assert_eq!(
            source_identity("http://192.168.88.254:8089/udp/239.77.0.98:5146").form,
            SourceForm::Gateway
        );
        assert_eq!(
            source_identity("rtp://239.77.0.98:5146").form,
            SourceForm::Direct
        );
    }
}

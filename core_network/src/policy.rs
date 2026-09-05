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

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Parse the multicast address out of a channel source URL.
///
/// Accepts both native forms and the HTTP-proxy form used by players:
/// - `rtp://239.1.1.1:5146` / `rtp://eth2@239.1.1.1:5146` / `udp://…`
/// - `http://host:port/rtp/239.1.1.1:5146` (any leading scheme/path as long
///   as it contains `/rtp/<ip>:<port>`)
/// Trailing query/fragment/whitespace after the port is tolerated.
/// Non-multicast URLs (http/rtsp streams without `/rtp/`) return `None`.
pub fn parse_multicast_addr(url: &str) -> Option<SourceAddr> {
    let url = url.trim();
    let candidate: &str = if let Some(pos) = url.find("/rtp/") {
        // HTTP(S)-proxy style: whatever follows "/rtp/" up to the port.
        &url[pos + 5..]
    } else {
        // Native rtp:// / udp:// with an optional interface prefix.
        let lower = url.get(..7.min(url.len())).unwrap_or(url).to_ascii_lowercase();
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
        self.rejected_no_target_total.fetch_add(1, Ordering::Relaxed);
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

//! Symbolic playback route lookup shared between the web API (catalog owner)
//! and the front streaming server.
//!
//! The front server owns the public port, so a `/play/<channelKey>[/<sourceKey>]`
//! request for a multicast source has to be resolved *before* the request is
//! tunneled to the internal axum API. The catalog lives in `web_api`; this
//! module only carries a snapshot of the multicast routes (key -> multicast
//! address + FCC server) that the front server can read without depending on
//! `web_api`.
//!
//! Non-multicast (or unknown) keys return [`PlaybackRoute::NotMulticast`]: the
//! front server tunnels the request unchanged to axum, which owns the full
//! catalog and the HTTP/RTSP proxy paths.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};

/// One multicast target resolved from a symbolic key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MulticastRoute {
    pub ip: Ipv4Addr,
    pub port: u16,
    /// Operator FCC fast-start server, injected by the engine (source URL
    /// `?fcc=`). Never taken from the client on keyed routes.
    pub fcc: Option<String>,
    /// Per-line multicast egress NIC (resolved from source metadata /
    /// `line_bindings`, or a legacy `rtp://iface@…` prefix), None = global default.
    pub iface: Option<String>,
    /// Per-line FCC egress NIC (`line_bindings.fcc_interface`, or a legacy
    /// `fcc_iface=` query), None = fallback to iface/global.
    pub fcc_iface: Option<String>,
}

/// Result of resolving a `/play/...` key at the front server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackRoute {
    /// The catalog is still being built / replaced: answer 503 + Retry-After.
    NotReady,
    /// Key maps to a multicast source: handle with IGMP + splice.
    Multicast(MulticastRoute),
    /// Unknown key, unicast kind, or symbolic playback disabled: tunnel to axum.
    NotMulticast,
}

#[derive(Debug, Default)]
struct LookupInner {
    enabled: bool,
    ready: bool,
    version: u64,
    /// `channelKey -> MulticastRoute` for channel-only URLs whose default
    /// source is multicast.
    defaults: HashMap<String, MulticastRoute>,
    /// `(channelKey, sourceKey) -> MulticastRoute` for pinned entries.
    pinned: HashMap<(String, String), MulticastRoute>,
    /// `(multicast ip, port) -> (iface, fcc_iface)` resolved from source
    /// metadata, used for raw `/rtp/<ip>:<port>` requests that carry no
    /// channel/source key (exported playlists, old links).
    by_addr: HashMap<(Ipv4Addr, u16), (Option<String>, Option<String>)>,
}

/// Cheap-to-clone shared snapshot handle handed to the front server and to
/// `AppState` (the web API replaces it atomically after each catalog build).
#[derive(Debug, Clone, Default)]
pub struct PlaybackLookup {
    inner: Arc<RwLock<LookupInner>>,
}

impl PlaybackLookup {
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically replace the multicast lookup table.
    ///
    /// `enabled = false` makes every `/play` request fall through to axum
    /// (which answers 404 while symbolic playback is off).
    pub fn update(
        &self,
        enabled: bool,
        ready: bool,
        version: u64,
        defaults: HashMap<String, MulticastRoute>,
        pinned: HashMap<(String, String), MulticastRoute>,
        by_addr: HashMap<(Ipv4Addr, u16), (Option<String>, Option<String>)>,
    ) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.enabled = enabled;
        inner.ready = ready;
        inner.version = version;
        inner.defaults = defaults;
        inner.pinned = pinned;
        inner.by_addr = by_addr;
    }

    /// Egress NICs for a raw multicast address (`/rtp/<ip>:<port>`), resolved
    /// from the catalog's per-line metadata. Explicit URL prefixes still win
    /// in the caller; this is only the fallback.
    pub fn resolve_egress(
        &self,
        ip: Ipv4Addr,
        port: u16,
    ) -> (Option<String>, Option<String>) {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner
            .by_addr
            .get(&(ip, port))
            .cloned()
            .unwrap_or((None, None))
    }

    /// Catalog snapshot version (diagnostics/tests).
    pub fn version(&self) -> u64 {
        self.inner.read().map(|i| i.version).unwrap_or(0)
    }

    /// Whether a catalog snapshot has been published.
    pub fn is_ready(&self) -> bool {
        self.inner
            .read()
            .map(|i| i.ready && i.enabled)
            .unwrap_or(false)
    }

    /// Find the pinned source key for a multicast address under a channel
    /// (used to rewrite a follow-mode 302 into keyed form without leaking the
    /// real ip:port).
    pub fn source_key_for_multicast(
        &self,
        channel: &str,
        ip: Ipv4Addr,
        port: u16,
    ) -> Option<String> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner.pinned.iter().find_map(|((ch, key), route)| {
            (ch == channel && route.ip == ip && route.port == port).then(|| key.clone())
        })
    }

    /// Resolve a keyed play request.
    ///
    /// `source = None` means the channel-only form (quality-first default
    /// source). Only multicast mappings are known here; everything else is
    /// forwarded to axum.
    pub fn resolve(&self, channel: &str, source: Option<&str>) -> PlaybackRoute {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if !inner.enabled {
            return PlaybackRoute::NotMulticast;
        }
        if !inner.ready {
            return PlaybackRoute::NotReady;
        }
        let route = match source {
            Some(src) => inner.pinned.get(&(channel.to_string(), src.to_string())),
            None => inner.defaults.get(channel),
        };
        match route {
            Some(r) => PlaybackRoute::Multicast(r.clone()),
            None => PlaybackRoute::NotMulticast,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(port: u16, fcc: Option<&str>) -> MulticastRoute {
        MulticastRoute {
            ip: "239.77.0.86".parse().unwrap(),
            port,
            fcc: fcc.map(str::to_string),
            iface: None,
            fcc_iface: None,
        }
    }

    #[test]
    fn resolves_default_and_pinned_multicast_entries() {
        let l = PlaybackLookup::new();
        assert_eq!(l.resolve("CCTV1", None), PlaybackRoute::NotMulticast);
        let mut defaults = HashMap::new();
        defaults.insert("CCTV1".to_string(), route(5146, Some("1.2.3.4:8027")));
        let mut pinned = HashMap::new();
        pinned.insert(
            ("CCTV1".to_string(), "s1".to_string()),
            route(5148, Some("1.2.3.4:8027")),
        );
        l.update(true, true, 7, defaults, pinned, HashMap::new());
        assert_eq!(
            l.resolve("CCTV1", None),
            PlaybackRoute::Multicast(route(5146, Some("1.2.3.4:8027")))
        );
        assert_eq!(
            l.resolve("CCTV1", Some("s1")),
            PlaybackRoute::Multicast(route(5148, Some("1.2.3.4:8027")))
        );
        // Unknown source key falls through to axum (404 there).
        assert_eq!(
            l.resolve("CCTV1", Some("nope")),
            PlaybackRoute::NotMulticast
        );
        assert_eq!(l.version(), 7);
        assert!(l.is_ready());
    }

    #[test]
    fn resolves_raw_multicast_egress_from_metadata_map() {
        let l = PlaybackLookup::new();
        let ip: Ipv4Addr = "239.77.0.86".parse().unwrap();
        let mut by_addr = HashMap::new();
        by_addr.insert(
            (ip, 5146),
            (Some("pppoe-IPTV".to_string()), Some("pppoe-FCC".to_string())),
        );
        l.update(true, true, 1, HashMap::new(), HashMap::new(), by_addr);
        assert_eq!(
            l.resolve_egress(ip, 5146),
            (Some("pppoe-IPTV".to_string()), Some("pppoe-FCC".to_string()))
        );
        assert_eq!(l.resolve_egress(ip, 9999), (None, None));
    }

    #[test]
    fn disabled_or_unready_states_are_explicit() {
        let l = PlaybackLookup::new();
        l.update(false, true, 1, HashMap::new(), HashMap::new(), HashMap::new());
        assert_eq!(l.resolve("CCTV1", None), PlaybackRoute::NotMulticast);
        l.update(true, false, 2, HashMap::new(), HashMap::new(), HashMap::new());
        assert_eq!(l.resolve("CCTV1", None), PlaybackRoute::NotReady);
        assert!(!l.is_ready());
    }
}

//! Playback traffic ledger — 下行 RX / 上行 TX scoped to **what is playing**.
//!
//! Why this module exists: `/status` used to show `/proc/net/dev` summed over
//! every interface except `lo` (`host_stats::read_net`), i.e. the whole host's
//! traffic — WAN, SSH, EPG fetches, console polling, other processes — while the
//! cards claimed "引擎接收(组播进入) / 引擎发送(向客户端)". On a gateway the
//! playback part is a small fraction of that, and the number moved for reasons
//! that had nothing to do with any viewer.
//!
//! The engine already measures every playback path, each keyed by the very
//! address+port the user thinks in:
//!
//! | path | RX | TX | key |
//! |---|---|---|---|
//! | multicast `/rtp/<ip:port>` | `ChannelSnapshot.bytes_total` (payload received) | `Subscriber::bytes_sent` summed | `multicast_ip:port` |
//! | FCC unicast burst (`?fcc=`) | `FccTraffic::rx_bytes` | `FccTraffic::tx_bytes` | same channel (the zap is a phase of it) |
//! | unicast / catch-up `/http/*`, `/rtsp/*` | `UnicastSession::rx_bytes` (upstream) | `UnicastSession::tx_bytes` (client) | upstream `host:port` |
//!
//! This module samples those monotonic counters once per second, diffs them
//! **per key** (so a channel or session that disappears costs at most one
//! sample, and a counter reset reads as 0 instead of a spike), and keeps
//! process-lifetime totals. Nothing here touches `/proc` and nothing here can
//! see traffic that is not playback.
//!
//! Measurement notes (stated so the numbers are not over-read):
//! - Multicast RX/TX are MPEG-TS **payload** bytes: RTP/UDP/IP/Ethernet headers
//!   (~5–6 %) and kernel-dropped datagrams are not counted. That is the rate the
//!   player actually consumes — for "is the line saturated", compare with the
//!   IPTV-line counter `host_stats` reports next to it.
//! - TX counts bytes handed to each client's sink (socket `send()` / pipe
//!   write), not bytes acknowledged on the wire.
//! - Unicast sessions are both directions at once (upstream → engine → player),
//!   so one HLS play legitimately appears in RX *and* TX.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use omni_core_network::ChannelRegistry;
use tokio::sync::Mutex;

use crate::unicast_sessions::Registry as UnicastRegistry;

/// Traffic of one multicast group, matched by `multicast_ip:port`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AddrTraffic {
    pub multicast_ip: String,
    pub port: u16,
    pub rx_bps: u64,
    pub tx_bps: u64,
    /// Process-lifetime cumulative bytes for this address (across re-joins;
    /// a channel that is torn down and re-joined keeps adding to the same row).
    pub rx_total: u64,
    pub tx_total: u64,
}

/// Traffic of one unicast / catch-up upstream, matched by `host:port`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct UpstreamTraffic {
    pub authority: String,
    pub mode: &'static str,
    pub group: String,
    pub rx_bps: u64,
    pub tx_bps: u64,
    pub rx_total: u64,
    pub tx_total: u64,
}

/// Latest ledger sample (`/api/diag` → `sys.play_*`).
#[derive(Debug, Clone, Default)]
pub struct PlaybackMetrics {
    /// Playback receive rate: multicast payload + FCC burst + upstream reads.
    pub rx_bps: u64,
    /// Playback transmit rate: bytes handed to players (multicast + unicast).
    pub tx_bps: u64,
    /// Process-lifetime playback bytes (no host/interface traffic, no resets).
    pub rx_total: u64,
    pub tx_total: u64,
    /// Direction breakdown, so "who is this?" is answerable without the tables.
    /// `rx_multicast_bps` covers every channel row **including** its FCC burst;
    /// `rx_fcc_bps` is that burst's share (a subset), not a separate stream.
    pub rx_multicast_bps: u64,
    pub tx_multicast_bps: u64,
    pub rx_fcc_bps: u64,
    pub tx_fcc_bps: u64,
    pub rx_unicast_bps: u64,
    pub tx_unicast_bps: u64,
    /// Per-address rows (multicast groups currently live).
    pub channels: Vec<AddrTraffic>,
    /// Per-upstream rows (unicast / catch-up sessions currently open).
    pub unicast: Vec<UpstreamTraffic>,
    /// Samples taken so far; the panel uses it to tell "nothing is playing"
    /// (0 bps with samples > 0) from "the ledger is not running yet".
    pub samples: u64,
}

/// Per-key cumulative counters of one multicast group
/// `(rx payload, tx payload, fcc rx, fcc tx)`.
type Quad = (u64, u64, u64, u64);

/// Shared ledger handle plus its 1 s sampler task.
pub struct PlaybackTraffic {
    inner: Arc<Mutex<PlaybackMetrics>>,
}

impl PlaybackTraffic {
    /// Spawn the 1 s sampler (process lifetime, detached) and return the handle.
    ///
    /// Both registries are held as `Arc` for the process lifetime by the caller
    /// (`AppState`), so the task can keep weak-free clones cheaply.
    pub fn start(registry: Arc<ChannelRegistry>, unicast: Arc<UnicastRegistry>) -> Arc<Self> {
        let inner = Arc::new(Mutex::new(PlaybackMetrics::default()));
        let sampler = Arc::clone(&inner);
        tokio::spawn(async move {
            // Per-key previous *cumulative* counters. Entries are only read for
            // keys present in the current tick; a key that vanishes loses at most
            // the one sample it disappeared in (bounded and invisible at 1 s),
            // which is the price of never double counting a re-join from zero.
            let mut prev_mcast: HashMap<String, Quad> = HashMap::new();
            let mut prev_unicast: HashMap<String, (u64, u64)> = HashMap::new();
            // Process-lifetime totals per key (rows keep a stable 累计).
            let mut tot_mcast: HashMap<String, (u64, u64)> = HashMap::new();
            let mut tot_unicast: HashMap<String, (u64, u64)> = HashMap::new();
            let mut rx_total = 0u64;
            let mut tx_total = 0u64;
            let mut samples = 0u64;
            let mut last = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                let now = Instant::now();
                let dt = now.duration_since(last).as_secs_f64().max(0.001);
                last = now;
                samples = samples.saturating_add(1);

                let mut m = PlaybackMetrics {
                    samples,
                    ..Default::default()
                };
                let mut rx_bps = 0u64;
                let mut tx_bps = 0u64;

                // ---- multicast channels (payload + FCC burst) ----------------
                let mut cur_mcast: HashMap<String, Quad> = HashMap::new();
                let mut rows: Vec<AddrTraffic> = Vec::new();
                for c in registry.traffic_snapshot() {
                    let key = format!("{}:{}", c.multicast_ip, c.port);
                    let quad: Quad = (c.rx_bytes, c.tx_bytes, c.fcc_rx_bytes, c.fcc_tx_bytes);
                    let (prx, ptx, pfcc_rx, pfcc_tx) =
                        prev_mcast.get(&key).copied().unwrap_or((0, 0, 0, 0));
                    // `saturating_sub`: a re-joined channel (and a NIC/interface
                    // reset) must read as "no delta this sample", never as a
                    // 2^64 spike or an under-flow.
                    let drx = c.rx_bytes.saturating_sub(prx);
                    let dtx = c.tx_bytes.saturating_sub(ptx);
                    let dfcc_rx = c.fcc_rx_bytes.saturating_sub(pfcc_rx);
                    let dfcc_tx = c.fcc_tx_bytes.saturating_sub(pfcc_tx);
                    cur_mcast.insert(key.clone(), quad);

                    let rxb = ((drx + dfcc_rx) as f64 / dt) as u64;
                    let txb = ((dtx + dfcc_tx) as f64 / dt) as u64;
                    let t = tot_mcast.entry(key.clone()).or_insert((0, 0));
                    t.0 = t.0.saturating_add(drx).saturating_add(dfcc_rx);
                    t.1 = t.1.saturating_add(dtx).saturating_add(dfcc_tx);
                    let tot = *t;

                    m.rx_multicast_bps = m.rx_multicast_bps.saturating_add(rxb);
                    m.tx_multicast_bps = m.tx_multicast_bps.saturating_add(txb);
                    m.rx_fcc_bps = m.rx_fcc_bps.saturating_add((dfcc_rx as f64 / dt) as u64);
                    m.tx_fcc_bps = m.tx_fcc_bps.saturating_add((dfcc_tx as f64 / dt) as u64);
                    rx_bps = rx_bps.saturating_add(rxb);
                    tx_bps = tx_bps.saturating_add(txb);

                    rows.push(AddrTraffic {
                        multicast_ip: c.multicast_ip.to_string(),
                        port: c.port,
                        rx_bps: rxb,
                        tx_bps: txb,
                        rx_total: tot.0,
                        tx_total: tot.1,
                    });
                }
                prev_mcast = cur_mcast;
                rows.sort_by(|a, b| {
                    b.rx_bps
                        .saturating_add(b.tx_bps)
                        .cmp(&a.rx_bps.saturating_add(a.tx_bps))
                });
                m.channels = rows;

                // ---- unicast / catch-up proxy sessions ------------------------
                let mut cur_unicast: HashMap<String, (u64, u64)> = HashMap::new();
                let mut urows: Vec<UpstreamTraffic> = Vec::new();
                for s in unicast.snapshot() {
                    let key = format!("{}|{}|{}", s.mode, s.authority, s.group);
                    let (prx, ptx) = prev_unicast.get(&key).copied().unwrap_or((0, 0));
                    let drx = s.rx_bytes.saturating_sub(prx);
                    let dtx = s.tx_bytes.saturating_sub(ptx);
                    cur_unicast.insert(key.clone(), (s.rx_bytes, s.tx_bytes));

                    let t = tot_unicast.entry(key.clone()).or_insert((0, 0));
                    t.0 = t.0.saturating_add(drx);
                    t.1 = t.1.saturating_add(dtx);

                    let rxb = (drx as f64 / dt) as u64;
                    let txb = (dtx as f64 / dt) as u64;
                    m.rx_unicast_bps = m.rx_unicast_bps.saturating_add(rxb);
                    m.tx_unicast_bps = m.tx_unicast_bps.saturating_add(txb);
                    rx_bps = rx_bps.saturating_add(rxb);
                    tx_bps = tx_bps.saturating_add(txb);

                    let tot = tot_unicast.get(&key).copied().unwrap_or((0, 0));
                    urows.push(UpstreamTraffic {
                        authority: s.authority.clone(),
                        mode: s.mode,
                        group: s.group.clone(),
                        rx_bps: rxb,
                        tx_bps: txb,
                        rx_total: tot.0,
                        tx_total: tot.1,
                    });
                }
                prev_unicast = cur_unicast;
                urows.sort_by(|a, b| {
                    b.rx_bps
                        .saturating_add(b.tx_bps)
                        .cmp(&a.rx_bps.saturating_add(a.tx_bps))
                });
                m.unicast = urows;

                rx_total = rx_total.saturating_add(rx_bps);
                tx_total = tx_total.saturating_add(tx_bps);
                m.rx_bps = rx_bps;
                m.tx_bps = tx_bps;
                m.rx_total = rx_total;
                m.tx_total = tx_total;

                *sampler.lock().await = m;
            }
        });
        Arc::new(Self { inner })
    }

    /// Latest ledger sample.
    pub async fn metrics(&self) -> PlaybackMetrics {
        self.inner.lock().await.clone()
    }
}

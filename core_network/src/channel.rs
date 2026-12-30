//! Per-channel shared multicast receiver (P1)
//!
//! Replaces the front server's per-connection model (one IGMP join + one UDP
//! socket per TCP client) with a **per-channel** model:
//!
//! ```text
//! subscribers (TCP clients)                 Channel (one per multicast group)
//!   A ──pipe──▶  ┌──────────────────────────────────────────────────────┐
//!   B ──pipe──▶  │  rx thread: poll(udp) → recvmmsg batch → strip RTP    │
//!   C ──pipe──▶  │              header? → write each subscriber's pipe   │
//!                │  lifecycle: Joining → Active ⇄ Draining → evicted    │
//!                └──────────────────────────────────────────────────────┘
//! ```
//!
//! Benefits:
//! - one IGMP join per active channel regardless of viewer count
//! - channel-scoped FCC ring buffer (fed by the rx thread in M2)
//! - a drain window after the last viewer leaves keeps the stream alive so a
//!   quick re-join hits the cached GOP → fast channel change
//! - **invariant**: a joined channel always has at least one viewer. Every path
//!   that can empty the subscriber list starts that drain window
//!   (`start_drain_if_last_viewer_left`), and the rx thread re-checks the
//!   invariant on every tick as a safety net, so no unforeseen path can hold an
//!   IGMP join after its last viewer is gone
//!
//! Data plane:
//! - baseline read is a `recvmmsg` batch (exactly one user-space copy per
//!   datagram per channel, one syscall per wake); it also makes RTP stripping
//!   and FCC analysis possible
//! - each subscriber owns a pipe; rx writes it, client thread splices
//!   pipe→TCP (kernel zero-copy on the delivery side)

use omni_compat::AtomicU64;
use bytes::Bytes;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// A channel that has been joined but delivers no datagram within this window
/// — while someone is waiting — almost always means the modem/switch lost (or
/// never acted on) our IGMP report, typically during a channel-scan storm
/// (observed: joins "succeed" yet no data for 45 s+, and a fresh join of the
/// same group delivers within ~200 ms). The rx thread re-issues the join so
/// viewers are not stuck on a black screen until they give up and re-zap.
const JOIN_REFRESH_INTERVAL: Duration = Duration::from_secs(10);

/// How often the rx thread reports a loss window (see the diagnostics in the
/// fan-out): a line is emitted only when something was lost in that window.
const DIAG_INTERVAL: Duration = Duration::from_secs(10);

/// How often to re-announce the group with our own IGMPv2 Membership Report.
///
/// The kernel reports the memberships it holds, but a switch that prunes groups
/// quickly only refreshes on the reports it *sees*. The field has exactly that
/// shape: one environment plays a group for hours, another breaks after ~9-10 s —
/// and the same channel plays there through rtp2httpd, which sends its own
/// reports (`--mcast-rejoin-interval`, raw socket + Router Alert). Same cadence
/// as [`JOIN_REFRESH_INTERVAL`], so a snooping switch sees a report at least as
/// often as it would ask for one.
const IGMP_REPORT_INTERVAL: Duration = Duration::from_secs(10);
/// Upper bound on automatic re-joins before giving up (the client's own
/// connection timeout / drain eventually cleans the channel up).
const MAX_JOIN_REFRESHES: u32 = 3;

/// When the channel map is full and no drain can be shed, wait up to this
/// long for a slot (a viewer leaving, a drain elapsing) before refusing.
/// A live zap landing in the middle of another player's scan burst then
/// starts after a short delay instead of failing outright with a 503.
const CHANNEL_SLOT_WAIT: Duration = Duration::from_secs(5);
/// How often a waiter re-checks for a free slot.
const CHANNEL_SLOT_POLL: Duration = Duration::from_millis(100);

/// A connection that lived shorter than this is a channel-list probe / wall
/// tile (or a failed cold start), not a viewer. When such a connection is the
/// last one on a channel, the IGMP join is released after `PROBE_DRAIN`
/// instead of the full `leave_delay` — a player scanning hundreds of channels
/// would otherwise hold hundreds of concurrent IGMP joins, which collides
/// with the ONT/operator's concurrent-multicast limit (observed: 393 joined
/// vs. only 8 channels actually delivering data).
const PROBE_VIEW_LIFETIME: Duration = Duration::from_secs(2);
const PROBE_DRAIN: Duration = Duration::from_secs(1);

/// A channel observed `Active` with **zero subscribers** for this long is an
/// orphan: something emptied its subscriber list without starting the drain
/// window. The rx thread then releases the join itself (orphan guard in
/// `channel_rx_loop_inner`). Worst case a stale join is held
/// `ORPHAN_GRACE + PROBE_DRAIN` + one poll tick after the list went empty.
///
/// The grace period cannot hit a freshly joined channel: the subscribing
/// thread attaches its subscriber and cancels any drain under the same state
/// lock (`subscribe_impl`), so the guard only ever fires on a genuine leak.
const ORPHAN_GRACE: Duration = Duration::from_secs(1);

/// Only re-issue a stale join while few channels are joined. When hundreds of
/// channels are joined at once, a channel without data is almost certainly
/// beyond the ONT's concurrent-forwarding cap, and another IGMP report is
/// pure churn (observed: 1242 refreshes recovered 3 channels).
const REFRESH_JOINED_LIMIT: usize = 16;

/// Tunables snapshot at startup.
#[derive(Debug, Clone)]
pub struct ChannelCfg {
    pub multicast_interface: Option<String>,
    pub recv_buffer_size: u32,
    pub multicast_ttl: u32,
    /// Boot-time drain window. Seeded into the registry's live knob at
    /// construction; `ChannelRegistry::set_leave_delay_ms` overrides it for
    /// every channel (already joined or not) at runtime without a restart.
    pub leave_delay: Duration,
    /// Maximum concurrent channels (each holds a UDP fd + rx thread). Once
    /// reached, new channel subscriptions are refused with a busy error
    /// instead of exhausting the process fd limit.
    pub max_channels: usize,
    /// Maximum concurrent subscriptions (each holds a TCP fd + 2 pipe fds).
    pub max_subscriptions: usize,
    /// Mode-probe hardening (T-05): re-decide the stream mode while the first
    /// datagrams contradict the initial guess, and drop datagrams that do not
    /// look like MPEG-TS instead of splicing them into the output. `false`
    /// restores the historical behaviour (first datagram wins, forward
    /// everything) for streams that need it.
    pub strict_ts_probe: bool,
    /// Channel-snapshot tunables (see [`crate::snapshot::SnapshotCfg`]) and the
    /// **live** master switch, shared with every channel so the settings page can
    /// enable/disable the feature without a restart. While disabled the rx loop
    /// pays one relaxed atomic load per frame.
    pub snapshot: crate::snapshot::SnapshotCfg,
    pub snapshot_enabled: Arc<AtomicBool>,
    /// Optional SMPTE 2022-1 FEC side channel (see [`QosFecCfg`]).
    pub qos_fec: Option<QosFecCfg>,
}

/// Optional SMPTE 2022-1 FEC side-channel configuration for multicast
/// reception (`[qos] fec_enabled = true`).
///
/// The rx thread joins `mcast_ip:primary_port` (column FEC) and
/// `mcast_ip:secondary_port` (row FEC), feeds media packets and FEC packets to
/// the `qos_engine` matrix decoder, and feeds recovered media packets back into
/// the reorder window. Off by default because it adds two IGMP joins per active
/// channel; operators whose network does not carry SMPTE 2022-1 must leave it
/// disabled.
#[derive(Debug, Clone)]
pub struct QosFecCfg {
    pub rows: usize,
    pub cols: usize,
    pub window_ms: u64,
    pub primary_port: u16,
    pub secondary_port: u16,
}

impl ChannelCfg {
    pub fn new(
        multicast_interface: Option<String>,
        recv_buffer_size: u32,
        multicast_ttl: u32,
        leave_delay_ms: u64,
    ) -> Self {
        Self {
            multicast_interface,
            recv_buffer_size,
            multicast_ttl,
            leave_delay: Duration::from_millis(leave_delay_ms),
            // Conservative defaults for small OpenWrt boxes: every active
            // channel costs 1 UDP fd; every subscription costs a TCP fd +
            // a 2-fd pipe.
            max_channels: 32,
            max_subscriptions: 128,
            strict_ts_probe: true,
            snapshot: crate::snapshot::SnapshotCfg::default(),
            snapshot_enabled: Arc::new(AtomicBool::new(false)),
            qos_fec: None,
        }
    }
}

/// Identity of one multicast source.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelKey {
    /// Interface is part of the key: the same group on different interfaces
    /// is a different source.
    pub interface: Option<String>,
    pub mcast_ip: Ipv4Addr,
    pub port: u16,
}

impl ChannelKey {
    pub fn new(interface: Option<String>, mcast_ip: Ipv4Addr, port: u16) -> Self {
        Self {
            interface,
            mcast_ip,
            port,
        }
    }
}

/// Stream format; `Unknown` until the first datagram arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelMode {
    Unknown,
    /// Raw MPEG-TS (leading 0x47 sync bytes).
    RawTs,
    /// TS inside RTP (leading 0x80 RTP v2 header).
    Rtp,
}

impl ChannelMode {
    /// Stable short identifier for diagnostics/JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            ChannelMode::Unknown => "unknown",
            ChannelMode::RawTs => "raw_ts",
            ChannelMode::Rtp => "rtp",
        }
    }
}

// ---------------------------------------------------------------------------
// Unified source-plane diagnostics vocabulary (T-00, v10 backlog)
//
// The engine is converging on one "source plane" (see the v10 TODO): every
// source — multicast today, RTSP/HTTP-TS/HLS later — reports the same five
// diagnostic fields so `/api/diag` consumers (console + /status) never need
// per-kind handling:
//
//   source_kind        "multicast" | "udp" | "rtsp" | "http_ts" | "hls"
//   position           "live" | "catchup:<start>-<end>"
//   verdict            "starting" | "ok" | "degraded" | "stalled" | "failed" | "ended"
//   upstream_sessions  upstream sessions/fetches currently held for this source
//   last_reason        human-readable reason for the current state (nullable)
//
// Today only the multicast registry exists, so `source_kind` is always
// "multicast" and `position` is always "live"; `degraded` (loss above the QoE
// threshold) and `failed` (explicit upstream error) are reserved for T-16/T-22
// and are not emitted yet. `verdict` here is *diagnostics only* — the no-data
// failover decision stays in `web_api::auto_failover` and is unchanged.
// ---------------------------------------------------------------------------

/// Time without a forwarded datagram after which an Active channel is reported
/// as `stalled`. Chosen to sit just under the server watchdog's default
/// no-data window (3 polls × 2 s), so `/api/diag` shows the problem at
/// roughly the same moment the watchdog acts.
const VERDICT_STALLED_AFTER: Duration = Duration::from_secs(6);

/// MPEG-TS packet size and sync byte (what a player's demuxer depends on).
const TS_PACKET_SIZE: usize = 188;
const TS_SYNC_BYTE: u8 = 0x47;

/// Datagrams inspected before the stream mode is frozen (T-05). One odd packet
/// must not lock a session into the wrong mode, so the decision stays
/// provisional for this many datagrams.
const MODE_PROBE_DATAGRAMS: u32 = 16;
/// Contradicting datagrams required to re-decide the mode during the probe
/// window (a single stray datagram is not enough).
const MODE_PROBE_SWITCH_VOTES: u32 = 4;

/// Late-loss policy for the multicast rx path.
///
/// RTP sequence numbers wrap at 16 bits, so "is `seq` behind `last`" is a signed
/// 16-bit difference. A duplicate or an out-of-order straggler must be **dropped**,
/// not forwarded: splicing it into the output duplicates/reorders TS packets and
/// corrupts the continuity counters a player relies on. This is the policy every
/// IPTV proxy uses, and it is also the prerequisite for a real jitter buffer or
/// FEC — both need "have I already delivered this sequence number?".
pub fn rtp_seq_is_late(last: u16, seq: u16) -> bool {
    (seq.wrapping_sub(last) as i16) <= 0
}

/// Reorder window for the multicast RTP path — the reference implementation's
/// `rtp_reorder` (32 slots without FEC, `RTP_REORDER_INIT_COLLECT` = 8).
///
/// Why it exists: "drop anything that is not strictly increasing" loses every
/// packet the network delivers out of order, and out-of-order delivery is normal
/// on IPTV access networks (a Huawei switch forwarding the first packet of a
/// group via its software path is the documented, classic case). The field
/// symptom is precise and was reported exactly like this: the FCC unicast start
/// is fine (that path forwards in arrival order, no late-drop), but **after the
/// switch to multicast the picture loses frames** — because only the multicast
/// path applied the drop rule.
///
/// Policy (mirrors `rtp_reorder_insert`):
/// * `seq == base` → deliver immediately (the caller keeps its borrow: the
///   in-order path stays zero-copy and adds **no** latency);
/// * `0 < seq - base < window` → buffer, and deliver as soon as the gap fills;
/// * `seq - base >= window` → the gap is declared **lost** (counted) and the
///   window is flushed forward — this is what bounds the stall: a hole costs at
///   most `window` packets of delay (~36 ms at 890 pkt/s), never a permanent stop;
/// * `seq - base < 0` → genuine duplicate/straggler → drop (counted).
///
/// The first `REORDER_INIT_COLLECT` packets are collected before delivery so a
/// first packet that arrives out of order cannot cost the client the PAT/PMT.
const REORDER_WINDOW: usize = 32;
const REORDER_MASK: u16 = REORDER_WINDOW as u16 - 1;
const REORDER_INIT_COLLECT: usize = 8;
/// Give up waiting for the ninth startup packet (a trickling stream must still
/// start playing).
const REORDER_INIT_WAIT: Duration = Duration::from_millis(30);

/// What the rx loop must deliver after feeding one datagram into [`ReorderWindow`].
pub(crate) enum ReorderFeed {
    /// The caller's own frame continues the sequence: deliver it, then these
    /// buffered follow-ups, in order.
    Now(Vec<(RtpStamp, Vec<u8>)>),
    /// Buffered: nothing to deliver for this datagram.
    Buffered,
    /// The startup collect is over: deliver these frames (in order) **without**
    /// counting them as reorder wins — they were held to fix the base, not
    /// rescued from a swap.
    Started(Vec<(RtpStamp, Vec<u8>)>),
    /// A gap was filled or declared lost: deliver these frames, in order.
    Released(Vec<(RtpStamp, Vec<u8>)>),
    /// Duplicate / straggler / beyond the window: dropped.
    Late,
}

/// One frame the batch's delivery loop hands to the subscribers.
///
/// The in-order case **borrows** from the receive batch (zero copy, no extra
/// latency); only frames that went through the reorder window are owned copies.
enum ReadyFrame<'a> {
    Borrowed(&'a [u8], Option<RtpStamp>),
    Owned(RtpStamp, Vec<u8>),
}

/// The window itself (one per stream, like the reference's per-stream context).
///
/// Used by **both** receive paths: the multicast rx loop here, and the FCC
/// unicast burst in `splice_server` — the burst needs it for exactly the same
/// reason (see [`ReorderWindow::feed`]), and leaving it out is what made a
/// late-arriving burst packet corrupt the player's TS stream on high-bitrate
/// channels (2026-10-04 field log: `missing N` and `duplicate N` always equal,
/// i.e. those packets were late, not lost).
pub(crate) struct ReorderWindow {
    slots: Vec<Option<(RtpStamp, Vec<u8>)>>,
    /// Next sequence to deliver.
    base: u16,
    /// 0 = untouched, 1 = collecting the start, 2 = active.
    phase: u8,
    collecting_since: Option<Instant>,
    /// Frames delivered out of arrival order (the reorder win, for /status).
    reordered: u64,
    /// Gaps declared lost because they exceeded the window.
    lost: u64,
    /// Slots whose occupant had to be recycled because it belonged to an earlier
    /// lap (its sequence can never become `base` again). The reference does the
    /// same (`rtp_reorder.c`: "old packet from ring wrap-around, release it");
    /// it is counted here because a non-zero value means the window is being
    /// starved (the network is dropping more than the window can absorb).
    recycled: u64,
}

impl ReorderWindow {
    pub(crate) fn new() -> Self {
        Self {
            slots: (0..REORDER_WINDOW).map(|_| None).collect(),
            base: 0,
            phase: 0,
            collecting_since: None,
            reordered: 0,
            lost: 0,
            recycled: 0,
        }
    }

    fn occupied(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Buffer a frame for later delivery, recycling the slot if it still holds a
    /// frame from an earlier lap.
    ///
    /// **Why the recycle matters**: a slot is indexed by `seq & 31`, so a stale
    /// occupant (a sequence the base has already passed — it can never be
    /// delivered) would otherwise make `store` drop the *new* frame on every
    /// later lap. That is one frame silently lost every 32 frames (~29 ms at the
    /// field's ~1100 frames/s) for the rest of the session, with no counter and
    /// no log — exactly "occasional frame drops that appear after a while". The
    /// reference implementation releases the old buffer and reuses the slot
    /// (`rtp_reorder_insert`, the `r->slots[slot]` branch); we do the same and
    /// count the recycling so a starved window is visible in `/api/diag`.
    fn store(&mut self, stamp: RtpStamp, frame: &[u8]) {
        let slot = (stamp.seq & REORDER_MASK) as usize;
        match self.slots[slot].as_ref() {
            None => {}
            Some((existing, _)) if existing.seq == stamp.seq => {
                // Same sequence: a duplicate, the first copy wins.
                return;
            }
            Some(_) => {
                // Different sequence in the same slot = a leftover from an
                // earlier lap (>= 32 frames behind). It can never become `base`
                // again, so recycle the slot instead of dropping the new frame.
                self.recycled = self.recycled.saturating_add(1);
            }
        }
        self.slots[slot] = Some((stamp, frame.to_vec()));
    }

    /// Deliver every buffered frame that continues `base`, in order.
    fn flush_consecutive(&mut self, reordered: bool) -> Vec<(RtpStamp, Vec<u8>)> {
        let mut out = Vec::new();
        loop {
            let slot = (self.base & REORDER_MASK) as usize;
            match self.slots[slot].take() {
                Some(entry) if entry.0.seq == self.base => {
                    out.push(entry);
                    self.base = self.base.wrapping_add(1);
                }
                Some(_) => {
                    // A stale occupant: release it (keeping it would poison the
                    // slot for every later lap) and stop — the frame for `base`
                    // has not arrived.
                    self.recycled = self.recycled.saturating_add(1);
                    break;
                }
                None => break,
            }
        }
        if reordered && out.len() > 1 {
            self.reordered = self.reordered.saturating_add(out.len() as u64 - 1);
        }
        out
    }

    pub(crate) fn feed(&mut self, stamp: RtpStamp, frame: &[u8]) -> ReorderFeed {
        if self.phase == 0 {
            self.base = stamp.seq;
            self.phase = 1;
            self.collecting_since = Some(Instant::now());
        }
        if self.phase == 1 {
            self.store(stamp, frame);
            if (stamp.seq.wrapping_sub(self.base) as i16) < 0 {
                self.base = stamp.seq; // the earliest seen wins the start
            }
            let waited = self
                .collecting_since
                .map(|t| t.elapsed() >= REORDER_INIT_WAIT)
                .unwrap_or(false);
            if self.occupied() >= REORDER_INIT_COLLECT || waited {
                self.phase = 2;
                // The startup collect is **not** a reorder win: those packets were
                // merely held to establish the base. Reporting them as "recovered"
                // would show a non-zero counter on a perfectly ordered stream and
                // make the field diagnostic useless.
                return ReorderFeed::Started(self.flush_consecutive(false));
            }
            return ReorderFeed::Buffered;
        }

        let diff = stamp.seq.wrapping_sub(self.base) as i16;
        if diff == 0 {
            self.base = self.base.wrapping_add(1);
            let follow = self.flush_consecutive(false);
            return ReorderFeed::Now(follow);
        }
        if diff < 0 {
            return ReorderFeed::Late;
        }
        if (diff as usize) >= REORDER_WINDOW {
            // The reference's `force_flush_until(seqn)`: walk the base forward
            // (delivering whatever the slots still hold, counting the empty ones
            // as lost) until the incoming frame is inside the window, then store
            // it — the stream resumes at the base's own pace instead of stalling
            // on a hole that will never be filled.
            let mut out = Vec::new();
            while (stamp.seq.wrapping_sub(self.base) as i16) as usize >= REORDER_WINDOW {
                let slot = (self.base & REORDER_MASK) as usize;
                match self.slots[slot].take() {
                    Some(entry) if entry.0.seq == self.base => {
                        self.reordered = self.reordered.saturating_add(1);
                        out.push(entry);
                    }
                    Some(entry) => {
                        // Stale occupant from a previous window lap: it can never
                        // become the base again, so release the slot (the
                        // reference does the same) instead of blocking the store.
                        drop(entry);
                    }
                    None => self.lost = self.lost.saturating_add(1),
                }
                self.base = self.base.wrapping_add(1);
            }
            self.store(stamp, frame);
            out.extend(self.flush_consecutive(false));
            return if out.is_empty() {
                ReorderFeed::Buffered
            } else {
                ReorderFeed::Released(out)
            };
        }
        self.store(stamp, frame);
        ReorderFeed::Buffered
    }

    /// `(reordered, lost, recycled)` for the field report: how many frames the
    /// window rescued from reordering, how many sequences it had to step over,
    /// and how many slots it recycled (a starved window).
    pub(crate) fn counters(&self) -> (u64, u64, u64) {
        (self.reordered, self.lost, self.recycled)
    }
}

/// RTP sequence + timestamp of a media datagram (RTP mode only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpStamp {
    pub seq: u16,
    /// 90 kHz media clock (`rtp_ts`), the only cross-check that still works when
    /// the operator's FCC relay re-stamps sequence numbers.
    pub ts: u32,
}

impl RtpStamp {
    /// Read the RTP header of `data` (`None` when it is not RTP v2).
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 12 || (data[0] & 0xC0) != 0x80 {
            return None;
        }
        Some(Self {
            seq: u16::from_be_bytes([data[2], data[3]]),
            ts: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
        })
    }
}

/// What the multicast side should do with one frame while a handover is in
/// progress (see [`Handover::observe`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observe {
    /// Still ahead of the burst — hold it back.
    Hold,
    /// The multicast has caught up: stop the unicast, but this frame itself is a
    /// duplicate of what the client already has (or an older frame), so drop it
    /// and take the next one.
    Caught,
    /// The exact continuation: hand it over now (the seamless switch).
    Take,
}

/// Multicast frames buffered for a handover (per held subscriber).
///
/// The rendezvous alone is not enough, for two field-proven reasons:
///
/// 1. the operator stops the burst **before** it reaches live (measured: 1.2 s of
///    burst at 1.5× real time leaves the unicast ~1.3 s behind live, then it
///    trickles at ~0.4×), so a "the multicast frame equals what we delivered + 1"
///    test can never fire — the reference implementation instead compares against
///    the **join-time** multicast position and flushes what it buffered since;
/// 2. the window is a single frame wide when the server does stop on the exact
///    catch-up frame (measured 3.5 ms in the e2e range).
///
/// So the subscriber's frames are buffered while the burst runs, and the handover
/// starts as soon as the unicast has caught up with the **oldest frame still
/// buffered** — the flush then continues the client's stream exactly.
///
/// How big the buffer has to be is set by the field: the unicast sits ~1.3 s and
/// **falling further** behind live (the trickle is slower than the stream), so
/// the oldest frame we must still hold is ~1.3 s of content ≈ 1150 frames. 2048
/// frames ≈ 2.7 MB covered that, but not the *whole* bounded handover window: the
/// hold lasts up to the session's 3 s deadline plus the burst, i.e. ~4 s ≈ 3800
/// frames at 9.37 Mbps, and a queue that hits its cap used to **slide its head** —
/// which is exactly the rendezvous reference, so the arm could never fire again
/// (reproduced in the e2e range: 3800 frames held, cap 2048, `met=false`,
/// NOT-seamless release with a real 1104-packet hole). Hence 8192 frames
/// (≈11 MB at 1350 B/frame, worst case; the field case is ~1.8 MB) and an
/// overflow policy that never touches the head until it is provably useless
/// (see [`prune_hold_queue`]).
///
/// It is a **transient** cost: the queue only exists while a viewer waits for its
/// FCC handover, and it is released (`shrink_to_fit`) the moment the switch
/// happens.
///
/// 2026-12-12: 8192 → 16384. The 4K channels burst much longer than the HD ones
/// (field: 6,894–10,059 held frames for CCTV-4K / 广东卫视4K against ~1,800 for
/// HD), and at 8192 the cap was one long burst away from dropping the newest
/// arrivals (a hole at the live edge right at the switch). 16384 frames ≈ 21 MB
/// at 1350 B/frame, and only while a 4K viewer waits for its hand-over.
const HOLD_QUEUE_FRAMES: usize = 16384;

/// Ceiling for [`Subscriber::pending`] on the **live** path (frames owed to a
/// client whose socket is full). 4096 frames ≈ 5.5 MB at 1350 B/frame — low
/// enough that one hopeless client cannot eat a router's RAM.
///
/// It is *not* the ceiling for a hand-over backlog: see [`HANDOVER_BACKLOG_MAX`]
/// for why that distinction is load-bearing.
const PENDING_FRAMES_MAX: usize = 4096;

/// Ceiling for a **hand-over backlog** — the frames a client is owed at the moment
/// the unicast burst hands over to the multicast.
///
/// The flush moves the whole hold window over in one go, so the destination queue
/// has to be at least as large as the queue it came from ([`HOLD_QUEUE_FRAMES`]);
/// otherwise the transfer silently trims its own **head**, which is exactly the
/// content that continues the client's stream at the switch.
///
/// Field evidence (2026-10-04, `omniiptv.log.2026-10-04`, both hand-overs of that
/// day; the ceiling was `PENDING_FRAMES_MAX` then):
///   * window 5550 frames → 1454 frames dropped at the rendezvous;
///   * window 5389 frames → 1293 frames dropped.
/// The dropped prefix begins **at the switch**, so the decoder was handed a
/// mid-GOP stream and showed 花屏 until the next I-frame — the "转组播时还是有一点点
/// 花屏" report — while the log blamed the client ("client is 4095 frames behind
/// and not draining (socket buffer full)").
///
/// Transient by construction: it only applies while a hand-over backlog is
/// draining, and that queue is released as soon as the client catches up.
const HANDOVER_BACKLOG_MAX: usize = HOLD_QUEUE_FRAMES;

/// How long a client gets to make progress on a handover backlog before the
/// engine concludes it cannot drain it and switches it to live-edge tracking.
const CATCHUP_GRACE: Duration = Duration::from_secs(1);

/// Backlog a client in live-edge tracking is allowed to keep: 300 frames
/// ≈ 0.36 s at the field's ~836 frames/s. This is a **jitter margin, not a
/// catch-up buffer** — the whole point of the policy is to keep the client
/// close to live instead of letting seconds of undeliverable content pile up.
const LIVE_TARGET_FRAMES: usize = 300;

/// Only beyond this depth (≈1.1 s) does live-edge tracking skip.
///
/// The old policy let the backlog grow for a whole 10 s cooldown and then cut
/// ~1800 frames (≈1.6 s of picture) at once — the field's "每隔一段时间丢一次".
/// Bounding the depth turns that one big jump into several small ones: the total
/// skipped content is fixed by the deficit, but each skip is a short, I-frame
/// aligned hop that keeps the client's latency low and *stable*.
const LIVE_HIGH_WATER_FRAMES: usize = 900;

/// How far a skip may look forward for a decodable (random-access) frame before
/// giving up and waiting (≈2.9 s at 836 frames/s).
///
/// A skip that lands **mid-GOP** hands the decoder frames whose references are
/// gone: it shows garbage until the next I-frame, which is far more visible than
/// the skip itself. So a skip that cannot find a restart point is postponed
/// until one arrives instead of cutting anyway.
const LIVE_SKIP_RA_SEARCH: usize = 2400;

/// Minimum spacing between two live-edge skips (thrash guard: never skip more
/// than once per few hundred ms, whatever the batch cadence happens to be).
const LIVE_SKIP_MIN_INTERVAL: Duration = Duration::from_millis(400);

/// Consecutive diagnostics windows (see [`DIAG_INTERVAL`]) in which a client may
/// stay below 90% of the measured stream rate before the engine states the
/// conclusion in the log. 3 × 10 s: a *sustained* deficit — a link or CPU limit —
/// rather than a transient hiccup.
const DEFICIT_WINDOWS_TO_WARN: u8 = 3;

/// Consecutive [`CATCHUP_GRACE`] windows in which a client may make no headway
/// **while still reading** before it is declared structurally too slow and
/// switched to live-edge tracking.
///
/// Two, not one: a client that has just resumed after a stall needs a full
/// window to show that it is draining, and classifying it at the resumption
/// instant would skip content it was about to deliver. A client that is merely
/// **not reading at all** is never classified this way — see the phase-1 comment
/// in the rx loop.
const GRACE_WINDOWS_TO_CLASSIFY: u8 = 2;

/// The client must clear at least this fraction of its backlog peak within
/// [`CATCHUP_GRACE`], otherwise it is judged unable to catch up.
const CATCHUP_PROGRESS_NUM: usize = 3; // must drop below peak * 3/4
const CATCHUP_PROGRESS_DEN: usize = 4;

/// How many frames a fast-forwarded client keeps: 400 frames ≈ 0.43 s ≈ 0.5 MB
/// at 9.37 Mbps — small enough to fit the kernel send buffer of a router whose
/// `wmem_max` is the stock ~208 KB, so the picture resumes immediately instead
/// of stalling on catch-up the player cannot hold.
const HANDOVER_CATCHUP_KEEP: usize = 400;

/// How far into the kept window the search for a decodable restart point looks
/// (≈1 GOP at 9 Mbps). A skipped section should end on an I-frame whenever one
/// is close by, otherwise the decoder would be handed mid-GOP bytes.
///
/// Only the tests use it now: the live path goes through [`live_skip_len`],
/// which searches the whole window and refuses to cut at all when no
/// random-access frame is found (2026-12-12).
#[cfg(test)]
const HANDOVER_IFRAME_SEARCH: usize = 200;

/// What a TS packet carries, as far as the handover cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PsiKind {
    Pat,
    Pmt,
}

/// One TS packet's PSI identity, or `None`.
///
/// A PSI section always starts a TS packet (`payload_unit_start`), so the check
/// is cheap and never has to reassemble a section: PID 0 with `table_id 0x00` is
/// the PAT, the program's PMT PID with `table_id 0x02` is the PMT. The pointer
/// field and an adaptation field (both legal) are skipped.
fn psi_kind(pkt: &[u8], pmt_pid: Option<u16>) -> Option<PsiKind> {
    if pkt.len() < TS_PACKET_SIZE || pkt[0] != TS_SYNC_BYTE {
        return None;
    }
    let pid = ((pkt[1] as u16 & 0x1F) << 8) | pkt[2] as u16;
    if pkt[1] & 0x40 == 0 {
        return None; // not the start of a section
    }
    let afc = (pkt[3] >> 4) & 0x03;
    if afc == 0 || afc == 2 {
        return None; // no payload
    }
    let mut off = 4usize;
    if afc == 3 {
        off += 1 + pkt[4] as usize; // adaptation_field_length + the field
    }
    if off >= TS_PACKET_SIZE {
        return None;
    }
    let table_off = off + 1 + pkt[off] as usize; // pointer_field + pointer
    if table_off >= TS_PACKET_SIZE {
        return None;
    }
    match (pid, pkt[table_off]) {
        (0x0000, 0x00) => Some(PsiKind::Pat),
        (0x0002..=0x1FFE, 0x02) => {
            // Prefer the PID the PAT named; before a PAT has been seen, any
            // non-reserved PID carrying a PMT table counts (a stream that
            // starts mid-PSI must still produce a cache).
            if pmt_pid.is_none() || pmt_pid == Some(pid) {
                Some(PsiKind::Pmt)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The PAT/PMT of the stream being handed over, so the first multicast frames
/// the client sees can carry the program map.
///
/// Why this is not redundant with the burst: the switch point is chosen by RTP
/// sequence, so it can land in the middle of a PSI interval. A player that
/// already holds the PMT does not care, but one that just reset (or a mid-stream
/// join) would sit on undecodable packets until the next PAT arrives. The
/// reference implementation solves the same problem by collecting the first
/// `RTP_REORDER_INIT_COLLECT` packets; we solve it by remembering the last
/// PAT/PMT seen on **either** feed and, when the handover window does not
/// contain one, writing them just before the resumed stream.
///
/// The continuity counter of an injected packet is set to "the next one after
/// the last PSI the client saw", so the decoder accepts it as fresh. If the real
/// PAT then arrives with the same counter it is seen as a duplicate and dropped —
/// harmless for PSI, and much cheaper than waiting for the next interval.
#[derive(Debug, Default)]
pub struct PsiCache {
    pat: Option<(Vec<u8>, u8)>,
    pmt: Option<(Vec<u8>, u8)>,
    pmt_pid: Option<u16>,
}

impl PsiCache {
    /// Record any PAT/PMT inside one forwarded frame (RTP-stripped TS).
    pub fn observe(&mut self, payload: &[u8]) {
        let mut off = 0usize;
        while off + TS_PACKET_SIZE <= payload.len() {
            let pkt = &payload[off..off + TS_PACKET_SIZE];
            match psi_kind(pkt, self.pmt_pid) {
                Some(PsiKind::Pat) => {
                    if self.pmt_pid.is_none() {
                        self.pmt_pid = pat_pmt_pid(pkt);
                    }
                    self.pat = Some((pkt.to_vec(), pkt[3] & 0x0F));
                }
                Some(PsiKind::Pmt) => self.pmt = Some((pkt.to_vec(), pkt[3] & 0x0F)),
                None => {}
            }
            off += TS_PACKET_SIZE;
        }
    }

    /// PAT + PMT ready to be written, with continuity counters advanced past
    /// what the client has already seen.
    pub fn injection(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for cached in [&self.pat, &self.pmt].into_iter().flatten() {
            let (pkt, cc) = cached;
            let mut pkt = pkt.clone();
            pkt[3] = (pkt[3] & 0xF0) | ((cc + 1) & 0x0F);
            out.push(pkt);
        }
        out
    }
}

/// The PMT PID of the first program in a PAT packet (`None` when unparsable).
fn pat_pmt_pid(pkt: &[u8]) -> Option<u16> {
    let mut off = 4usize;
    let afc = (pkt[3] >> 4) & 0x03;
    if afc == 3 {
        off += 1 + pkt[4] as usize;
    }
    let table_off = off + 1 + pkt[off] as usize;
    let section_len = (((pkt[table_off + 1] as usize & 0x0F) << 8) | pkt[table_off + 2] as usize)
        .min(TS_PACKET_SIZE - table_off - 4);
    // 3-byte header + 5 bytes of table fields, then 4-byte program entries.
    let mut p = table_off + 8;
    let end = table_off + 3 + section_len;
    while p + 4 <= end && p + 4 <= TS_PACKET_SIZE {
        let program = u16::from_be_bytes([pkt[p], pkt[p + 1]]);
        let pid = ((pkt[p + 2] as u16 & 0x1F) << 8) | pkt[p + 3] as u16;
        if program != 0 {
            return Some(pid);
        }
        p += 4;
    }
    None
}

/// Per-channel "newest I-frame + the frames after it", for the snapshot feature.
///
/// A player asking for a preview of a channel that is **already playing** should
/// neither wait for the next IDR nor make the engine pull a second copy of the
/// stream: the rx thread already has every frame, so it keeps the newest
/// random-access frame (plus the last PAT/PMT for program context) in a small
/// bounded buffer, and the snapshot path decodes straight from it. With
/// `cap == 0` (feature off) [`GopCache::feed`] returns after one compare.
///
/// Only the **head** is meaningful: once the buffer is full the newest frames are
/// dropped, never the IDR at the front, because a decoder can produce the first
/// picture from the IDR alone. The default budget (2 MB) comfortably covers a
/// 1080p IDR; a budget below the IDR size simply produces no usable blob and the
/// snapshot path falls through to the next source.
#[derive(Debug, Default)]
pub struct GopCache {
    /// Last PAT/PMT seen (given to the decoder in front of the IDR).
    psi: PsiCache,
    /// TS payload from the newest IDR onwards.
    gop: Vec<u8>,
    /// Hard cap for `gop` (`0` = cache disabled).
    cap: usize,
    /// Whether `gop` currently starts at a random-access frame.
    have_idr: bool,
}

impl GopCache {
    /// New cache with a byte budget (`0` disables it).
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            ..Self::default()
        }
    }

    /// Feed one forwarded frame (RTP-stripped, 188-aligned TS payload).
    pub fn feed(&mut self, frame: &[u8]) {
        if self.cap == 0 {
            return;
        }
        self.psi.observe(frame);
        if has_random_access(frame) {
            self.gop.clear();
            self.gop.extend_from_slice(frame);
            self.have_idr = true;
            return;
        }
        if !self.have_idr {
            return; // mid-GOP frames of the previous GOP are not decodable
        }
        if self.gop.len() + frame.len() > self.cap {
            return; // keep the head (the IDR); newer frames are the disposable end
        }
        self.gop.extend_from_slice(frame);
    }

    /// The decodable window (PAT/PMT + newest IDR + following frames), if any.
    pub fn blob(&self) -> Option<Vec<u8>> {
        if !self.have_idr || self.gop.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(self.gop.len() + 512);
        for pkt in self.psi.injection() {
            out.extend_from_slice(&pkt);
        }
        out.extend_from_slice(&self.gop);
        Some(out)
    }

    /// Bytes currently buffered (diagnostics).
    pub fn len(&self) -> usize {
        self.gop.len()
    }

    /// The remembered PAT/PMT as injectable TS packets (continuity counters
    /// advanced): the snapshot path prepends them so a feed that starts in the
    /// middle of the PSI interval still has a program map.
    pub fn psi_injection(&self) -> Vec<Vec<u8>> {
        self.psi.injection()
    }

    /// True when there is nothing decodable buffered.
    pub fn is_empty(&self) -> bool {
        !self.have_idr || self.gop.is_empty()
    }
}

/// Rendezvous between an FCC unicast burst and the multicast it hands over to.
///
/// The operator's FCC server replays **the same stream** over unicast, starting
/// somewhere in the past and running faster than real time, so the unicast RTP
/// sequence numbers live in the same space as the multicast's: the burst
/// eventually catches up with the live edge. Switching at an arbitrary moment —
/// what this engine used to do — therefore *skips* every multicast packet that
/// arrived between the last unicast packet and the completion of the IGMP join:
/// a hole worth ~0.4 s in the field log, which the decoder shows as 花屏 plus a
/// visible 顿挫.
///
/// The reference implementation (`rtp2httpd/fcc.c`) instead waits until the
/// unicast delivery progress reaches `mcast_first_seq + 2` and only then flushes
/// the multicast packets it buffered meanwhile. We reach the same rendezvous
/// without buffering anything: the session publishes the sequence it has
/// delivered, the rx thread **drops** multicast frames while they are still
/// ahead of that progress, and the frame that is exactly one past it is the
/// continuation of the client's stream.
///
/// Two details the field log forced (see the e2e harness `tools/e2e/fake_fcc.py`):
/// * the burst runs ~2× real time, so the difference shrinks by **two** per
///   multicast frame and can step straight over 1 — landing on 0, where it stays.
///   So "caught up" must be `d <= 1`, not `d == 1`;
/// * a frame that is *at* the delivered progress is a duplicate, not a
///   continuation: it must be dropped while the *next* one is taken, otherwise
///   the client sees a repeated RTP packet (a TS continuity-counter break).
#[derive(Debug, Default)]
pub struct Handover {
    /// Last sequence the unicast side delivered, +1 (0 = nothing yet). The +1
    /// bias is what lets 0 mean "unset" without stealing a legal sequence.
    delivered: AtomicU32,
    /// Timestamp published together with `delivered` (valid once it is non-zero).
    delivered_ts: AtomicU32,
    /// Highest presentation timestamp (MPEG-TS PTS) of a video access unit
    /// actually written by the unicast burst. The RTP timestamp is only a
    /// packet sampling clock and cannot measure the amount of missing picture
    /// time; this is the real presentation anchor for clock repair.
    delivered_video_pts: AtomicU64,
    /// First multicast frame seen after the join, +1 (diagnostics).
    first_seq: AtomicU32,
    first_ts: AtomicU32,
    /// Latest multicast frame seen, +1 — the multicast's live progress, used to
    /// measure the residual hole when the rendezvous is missed.
    last_seq: AtomicU32,
    last_ts: AtomicU32,
    /// Oldest multicast frame still in the hold queue, +1 (0 = empty).
    queue_first: AtomicU32,
    /// Its media clock: the frame the flush will actually hand over next (the
    /// alignment check must compare *that* one, not the newest received frame,
    /// whose distance is just the buffer depth).
    queue_first_ts: AtomicU32,
    /// The first frame the flush actually handed over, +1 (0 = unset).
    ///
    /// This is what the session reports to the operator as the FMT5 stop
    /// sequence: it is the real continuation of the client's stream, whereas
    /// `first()` (the oldest frame *observed*) only equals it while the flush
    /// happens to skip exactly two frames.
    flush_first: AtomicU32,
    /// Media-clock alignment measured **at the flush** (biased by +1 so 0 = unset):
    /// the queue is empty by the time the session logs its verdict, so the value
    /// has to be captured while the frame is still known.
    align_ms_biased: AtomicU32,
    /// Set when the multicast has caught up (`d <= 1`): the session stops the
    /// unicast on this.
    armed: AtomicBool,
    /// Production FCC hand-overs require the unicast to prove it can carry the
    /// channel for a minimum dwell before the multicast is allowed to take over.
    soak_required: AtomicBool,
    /// Set by the unicast supervisor once that dwell is satisfied (or its
    /// fallback triggered), so the rx side may arm the rendezvous.
    soak_ready: AtomicBool,
    /// Set when the frame that actually continues the stream has been handed
    /// over (`d == 1`): only then does the subscriber take every following frame.
    released: AtomicBool,
    /// Set **only** by a real rendezvous, never by the fallback — this is what
    /// tells a seamless handover from a forced one.
    met: AtomicBool,
    /// Multicast frames dropped while waiting for the burst to catch up.
    held_drops: AtomicU64,
    /// Serialises the two writers of the client socket at the hand-over.
    ///
    /// The unicast session writes + publishes progress under this gate; the
    /// multicast rx thread takes the same gate before flushing. Without it the
    /// rx could flush from a stale `delivered` while the session was still
    /// sending the same final RTP frame, duplicating it on the wire.
    write_gate: Mutex<()>,
    /// Last PAT/PMT seen on either feed (see [`PsiCache`]).
    psi: Mutex<PsiCache>,
    /// How the handover treats the frames the burst did not deliver
    /// (`?fcc_handover=live` asks the engine never to make the client catch up).
    live_jump: bool,
}

/// Free room in the handover buffer by discarding the frames the unicast burst has
/// **already delivered**: the client has them, so they are duplicates, and this is
/// the only kind of eviction that is free.
///
/// The head of the queue is the rendezvous reference ("the frame that continues
/// the burst"), so it may only be dropped when it is provably useless
/// (`seq <= delivered`). Popping it unconditionally — what the first version did
/// when the queue hit its cap — moves the reference forward, makes
/// `delivered + 1 >= head` permanently false, and turns a handover that was about
/// to be seamless into a NOT-seamless release with a real content hole.
fn prune_hold_queue(queue: &mut VecDeque<(RtpStamp, Vec<u8>)>, delivered: Option<u16>) {
    let Some(d) = delivered else { return };
    while let Some((stamp, _)) = queue.front() {
        if stamp.seq.wrapping_sub(d) as i16 <= 0 {
            queue.pop_front();
        } else {
            break;
        }
    }
}

/// True when the frame carries a TS packet whose adaptation field sets the
/// `random_access_indicator` — the flag encoders put on the packets that start a
/// decodable unit (I-frame). Used to make a deliberate jump land on a restart
/// point instead of mid-GOP, and by the FCC burst report (public), which states
/// whether the operator's burst **starts** on such a frame.
pub fn has_random_access(frame: &[u8]) -> bool {
    frame.chunks_exact(TS_PACKET_SIZE).any(|pkt| {
        if pkt[0] != 0x47 {
            return false;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc != 2 && afc != 3 {
            return false;
        }
        // adaptation_field_length at [4]; the flags are its first byte.
        pkt[4] >= 1 && (pkt[5] & 0x40) != 0
    })
}

/// True when the frame opens a **video access unit whose first slice is an IDR**.
///
/// [`has_random_access`] reads the TS adaptation-field flag, and an operator may
/// simply never set it: the field log of 2026-10-04 says
/// `first random-access (I-frame) at NONE observed in 9014 frames` for **both**
/// hand-overs of that day. Every "restart on a decodable frame" decision then
/// degenerates to a mid-GOP cut — and a mid-GOP cut *is* 花屏 until the next
/// I-frame, which is the whole reason the alignment exists.
///
/// So look at the payload instead: the first packet of a PES (`PUSI`) whose
/// `stream_id` is a video stream, then the elementary stream's start codes. H.264
/// IDR (NAL type 5) and HEVC IDR/CRA (NAL types 19/20/21) both count.
///
/// Cheap enough for the paths it is used on: a frame carries a handful of 188-byte
/// TS packets, and only the `PUSI` packet of an access unit can carry its first
/// slice, so everything else is skipped by one byte test.
fn is_idr_access_unit(frame: &[u8]) -> bool {
    for pkt in frame.chunks_exact(TS_PACKET_SIZE) {
        // Only the packet that starts the PES can carry the NAL header we want.
        if pkt[0] != TS_SYNC_BYTE || pkt[1] & 0x40 == 0 {
            continue;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 {
            continue;
        }
        // Adaptation field (if any) sits between the header and the payload.
        let off = if afc == 2 || afc == 3 {
            5 + pkt[4] as usize
        } else {
            4
        };
        if off + 9 > pkt.len() || pkt[off] != 0 || pkt[off + 1] != 0 || pkt[off + 2] != 1 {
            continue;
        }
        // PES `stream_id`: 0xE0..=0xEF is video (audio/PSI would otherwise be
        // scanned for start codes and could match by accident). The range bounds
        // are spelled `u8` on purpose: `RangeInclusive::contains` is generic over
        // the item type, so bare literals would fall back to `i32` and not compile.
        if !(0xE0u8..=0xEFu8).contains(&pkt[off + 3]) {
            continue;
        }
        let es_start = off + 9 + pkt[off + 8] as usize;
        if es_start >= pkt.len() {
            continue;
        }
        let es = &pkt[es_start..];
        for i in 0..es.len().saturating_sub(3) {
            if es[i] != 0 || es[i + 1] != 0 || es[i + 2] != 1 {
                continue;
            }
            let nal = es[i + 3];
            // H.264: 1-byte NAL header, `nal_unit_type = byte & 0x1F`, IDR = 5.
            // HEVC: 2-byte NAL header, type = first byte >> 1, IDR_W_RADL/IDR_N_LP/CRA.
            if (nal & 0x1F) == 5 || matches!(nal >> 1, 19 | 20 | 21) {
                return true;
            }
        }
    }
    false
}

/// "Could the decoder restart here?" — the question every deliberate jump in this
/// crate asks: the TS random-access flag when the stream sets it, plus the
/// payload-level IDR for the streams that do not ([`is_idr_access_unit`]).
///
/// Public because the FCC burst report asks the same question (whether the burst
/// starts on a decodable frame), and it must give the same answer there: the
/// 2026-10-04 field log said `first random-access (I-frame) at NONE observed in
/// 9014 frames` for a stream that does carry IDRs, just without the flag.
pub fn is_restart_frame(frame: &[u8]) -> bool {
    has_random_access(frame) || is_idr_access_unit(frame)
}

/// Finds the RTP datagrams that open a video access unit containing an IDR.
///
/// [`is_restart_frame`] deliberately looks only inside one datagram. That is
/// enough for fixtures with a tiny PES, but a real HEVC access unit starts with
/// AUD/VPS/SPS/PPS and several prefix SEI NALs, and its IDR slice can begin in a
/// later RTP datagram. The operator's 50 fps 4K stream (`239.77.0.244:5146`) is
/// exactly that shape: no TS random-access flag and the IDR is hundreds of
/// bytes into the PES. A stateless per-datagram check therefore reports no
/// restart point for the whole stream.
///
/// This scanner follows the video PES across datagrams. It remembers the frame
/// that opened the access unit and reports that frame once an IDR/CRA NAL is
/// found, so a jump lands on the AUD/VPS/SPS/PPS prefix as well. Start codes may
/// straddle RTP or TS boundaries; the rolling three-byte window handles both.
fn video_access_unit_scan(frames: &[(RtpStamp, Vec<u8>)]) -> (Vec<usize>, Vec<usize>) {
    fn scan(
        bytes: &[u8],
        tail: &mut u32,
        want_nal: &mut bool,
        candidate: Option<usize>,
        restarts: &mut Vec<usize>,
    ) {
        for &b in bytes {
            if *want_nal {
                *want_nal = false;
                let nal = b;
                if (nal & 0x1f) == 5 || matches!(nal >> 1, 19 | 20 | 21) {
                    if let Some(frame) = candidate {
                        if restarts.last() != Some(&frame) {
                            restarts.push(frame);
                        }
                    }
                }
            }
            *tail = (*tail << 8 | b as u32) & 0x00ff_ffff;
            if *tail == 0x0000_0001 {
                *want_nal = true;
            }
        }
    }
    let mut starts = Vec::new();
    let mut restarts = Vec::new();
    let mut candidate = None;
    let mut video_pid = None;
    let mut tail = 0u32;
    let mut want_nal = false;
    for (index, (_, bytes)) in frames.iter().enumerate() {
        for pkt in bytes.chunks_exact(TS_PACKET_SIZE) {
            if pkt[0] != TS_SYNC_BYTE {
                continue;
            }
            let pid = ((pkt[1] & 0x1f) as u16) << 8 | pkt[2] as u16;
            let pusi = pkt[1] & 0x40 != 0;
            let afc = (pkt[3] >> 4) & 0x03;
            if afc == 0 || afc == 2 {
                continue;
            }
            if pusi {
                // Every PES start begins a new access unit. Only a video PES
                // is scanned; PSI/audio payloads must not contribute NAL bytes.
                let off = if afc == 3 { 5 + pkt[4] as usize } else { 4 };
                let video = off + 9 <= pkt.len()
                    && pkt[off] == 0
                    && pkt[off + 1] == 0
                    && pkt[off + 2] == 1
                    && (0xE0u8..=0xEFu8).contains(&pkt[off + 3]);
                if !video {
                    // Audio/PSI PES starts are multiplexed between the video
                    // packets of the same access unit. They contribute no NAL
                    // bytes, but must not forget which PID we are following.
                    continue;
                }
                video_pid = Some(pid);
                if starts.last() != Some(&index) {
                    starts.push(index);
                }
                candidate = Some(index);
                tail = 0;
                want_nal = false;
                let es_start = off + 9 + pkt[off + 8] as usize;
                if es_start >= pkt.len() {
                    continue;
                }
                scan(
                    &pkt[es_start..],
                    &mut tail,
                    &mut want_nal,
                    candidate,
                    &mut restarts,
                );
            } else if video_pid == Some(pid) {
                let off = if afc == 3 { 5 + pkt[4] as usize } else { 4 };
                if off >= pkt.len() {
                    continue;
                }
                scan(
                    &pkt[off..],
                    &mut tail,
                    &mut want_nal,
                    candidate,
                    &mut restarts,
                );
            }
        }
    }
    (starts, restarts)
}

fn restart_frame_indices(frames: &[(RtpStamp, Vec<u8>)]) -> Vec<usize> {
    let (_, scanned) = video_access_unit_scan(frames);
    let mut scanned = scanned.into_iter().peekable();
    let mut restarts = Vec::new();
    for (index, (_, bytes)) in frames.iter().enumerate() {
        while scanned.peek().is_some_and(|&frame| frame <= index) {
            let frame = scanned.next().expect("peeked");
            if restarts.last() != Some(&frame) {
                restarts.push(frame);
            }
        }
        if has_random_access(bytes) && restarts.last() != Some(&index) {
            restarts.push(index);
        }
    }
    for frame in scanned {
        if restarts.last() != Some(&frame) {
            restarts.push(frame);
        }
    }
    restarts
}

/// How many leading frames of a backlog to **skip** so that at most `keep`
/// frames remain, preferring to restart on a decodable frame.
///
/// Returns the number of frames to drop from the front (0 = keep everything).
/// Used when a client has shown it cannot drain the catch-up: it keeps a short
/// window near live instead of a backlog it will never finish.
///
/// Test-only since 2026-12-12: the live hand-over path uses [`live_skip_len`],
/// which never falls back to an exact (mid-GOP) cut. This one stays as the
/// reference for the old policy and as the fixture the restart-point tests use.
#[cfg(test)]
fn catchup_cut(frames: &[(RtpStamp, Vec<u8>)], keep: usize) -> usize {
    if frames.len() <= keep {
        return 0;
    }
    let drop_from = frames.len() - keep;
    let search_end = (drop_from + HANDOVER_IFRAME_SEARCH).min(frames.len());
    for (i, (_, bytes)) in frames.iter().enumerate().take(search_end).skip(drop_from) {
        if is_restart_frame(bytes) {
            return i;
        }
    }
    drop_from
}

/// How many leading frames of a live-edge backlog to drop so that at most
/// `target` frames remain **and the client restarts on a decodable frame**.
///
/// Returns `None` when no random-access frame exists within `search` frames of
/// the cut point: the caller then keeps queueing and tries again on a later
/// batch. This is the difference from [`catchup_cut`], which falls back to an
/// exact (mid-GOP) cut: for a client that is *permanently* behind, a mid-GOP cut
/// happens over and over, and each one costs the decoder up to a full GOP of
/// visible corruption. One more GOP of latency is the cheaper trade.
fn live_skip_len(frames: &[(RtpStamp, Vec<u8>)], target: usize, search: usize) -> Option<usize> {
    if frames.len() <= target {
        return None;
    }
    let start = frames.len() - target;
    let end = start.saturating_add(search).min(frames.len());
    restart_frame_indices(frames)
        .into_iter()
        .find(|&i| i >= start && i < end)
}

/// The first datagram of the newest decodable video access unit in `frames`.
///
/// Handing the complete multicast hold queue to the socket is not a hand-over:
/// the multicast keeps running while the unicast burst catches up, so by the
/// rendezvous that queue is already several seconds ahead of the burst. Writing
/// all of it at once overflows the client's player buffer and the engine's
/// pending queue, after which dropped reference frames show up as decoder
/// errors. Jump to the newest IDR instead and keep only its (short) GOP.
fn latest_decodable_cut(frames: &[(RtpStamp, Vec<u8>)]) -> Option<usize> {
    restart_frame_indices(frames).into_iter().last()
}

/// True when a held multicast window must **not** be handed to the decoder.
///
/// 2026-12-12: any missing frame counts. The old rule was "≥256 frames or ≥5% of
/// the window", so smaller holes were delivered — and a decoder shows a hole as
/// 花屏 until the next random-access frame. The 4K field capture of that day had
/// 1–47 missing TS packets at the seam and the picture stayed broken to the next
/// IDR (≈1 s). A short freeze is the cheaper trade.
fn handover_window_is_holey(expected: i32, held: usize) -> bool {
    expected > 0 && (held as i32) < expected
}

/// What can be rescued from a multicast hold window that has RTP holes.
///
/// `prefix_end` is exclusive; `[start, prefix_end)` starts at the exact
/// datagram after the unicast hand-over point and ends on a complete video
/// access-unit boundary before the first hole. `tail_start` is a payload IDR
/// after the last hole, so everything from it to the end of `frames` is a
/// contiguous, independently decodable suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HandoverSalvage {
    prefix_end: usize,
    tail_start: Option<usize>,
}

/// MPEG-TS timestamps use 33-bit 90 kHz clocks.
const TS_CLOCK_MODULUS: i128 = 1_i128 << 33;
const TS_CLOCK_MASK: u64 = (TS_CLOCK_MODULUS as u64) - 1;

fn parse_ts_timestamp(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 5 || bytes[0] & 1 == 0 || bytes[2] & 1 == 0 || bytes[4] & 1 == 0 {
        return None;
    }
    Some(
        (((bytes[0] >> 1) as u64 & 0x07) << 30)
            | ((bytes[1] as u64) << 22)
            | (((bytes[2] >> 1) as u64 & 0x7f) << 15)
            | ((bytes[3] as u64) << 7)
            | ((bytes[4] >> 1) as u64 & 0x7f),
    )
}

fn write_ts_timestamp(bytes: &mut [u8], value: u64) {
    let value = value & ((1_u64 << 33) - 1);
    // Keep the original four-bit prefix (PTS-only/PTS+DTS variants) and the
    // marker bits; only the 33 payload bits change.
    bytes[0] = (bytes[0] & 0xf0) | (((value >> 30) as u8 & 0x07) << 1) | 1;
    bytes[1] = (value >> 22) as u8;
    bytes[2] = (((value >> 15) as u8 & 0x7f) << 1) | 1;
    bytes[3] = (value >> 7) as u8;
    bytes[4] = (((value as u8) & 0x7f) << 1) | 1;
}

fn subtract_ts_clock(value: u64, shift: i64) -> u64 {
    ((value as i128 - shift as i128).rem_euclid(TS_CLOCK_MODULUS)) as u64
}

/// Move a subscriber's PES clocks and PCR forward-compressed after a salvage
/// skips lost multicast time.
///
/// The first complete prefix and the buffered IDR suffix are byte-for-byte
/// decodable, but their original PTS values are separated by the hole (for
/// example 0.88 s). A player obeys that jump by holding the last picture until
/// the new clock arrives. Shifting every suffix packet (audio and video PTS/DTS
/// plus PCR) by the same amount preserves their relative timing and makes the
/// IDR follow the prefix at the stream's normal frame interval, turning a long
/// freeze into a short content skip.
fn shift_ts_timestamps(frame: &[u8], shift: i64) -> Vec<u8> {
    let mut out = frame.to_vec();
    if shift == 0 {
        return out;
    }
    for pkt in out.chunks_exact_mut(TS_PACKET_SIZE) {
        if pkt[0] != TS_SYNC_BYTE {
            continue;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc & 0x02 != 0 {
            let adaptation_len = pkt[4] as usize;
            if adaptation_len >= 7 && pkt[5] & 0x10 != 0 {
                let pcr = &mut pkt[6..12];
                // 33-bit base: 7+8+8+8+2 bits, with a reserved bit between
                // the first seven and the next byte, plus the 9-bit extension.
                let base = (((pcr[0] >> 1) as u64) << 26)
                    | ((pcr[1] as u64) << 18)
                    | ((pcr[2] as u64) << 10)
                    | ((pcr[3] as u64) << 2)
                    | ((pcr[4] as u64) >> 7);
                let ext = (((pcr[4] & 1) as u64) << 8) | pcr[5] as u64;
                let modulus = TS_CLOCK_MODULUS as u64 * 300;
                let total = (base * 300 + ext) as i128;
                let shifted = (total - (shift as i128) * 300).rem_euclid(modulus as i128) as u64;
                let new_base = shifted / 300;
                let new_ext = shifted % 300;
                pcr[0] = (((new_base >> 26) as u8) << 1) | (pcr[0] & 1);
                pcr[1] = (new_base >> 18) as u8;
                pcr[2] = (new_base >> 10) as u8;
                pcr[3] = (new_base >> 2) as u8;
                pcr[4] = (((new_base as u8) & 0x03) << 6) | 0x7e | ((new_ext >> 8) as u8 & 1);
                pcr[5] = new_ext as u8;
            }
        }
        if afc & 0x01 == 0 || pkt[1] & 0x40 == 0 {
            continue;
        }
        let off = if afc & 0x02 != 0 {
            5 + pkt[4] as usize
        } else {
            4
        };
        if off + 9 > TS_PACKET_SIZE || pkt[off] != 0 || pkt[off + 1] != 0 || pkt[off + 2] != 1 {
            continue;
        }
        let flags = pkt[off + 7];
        let header_len = pkt[off + 8] as usize;
        let stamps = off + 9;
        if flags & 0xc0 == 0 || stamps + header_len > TS_PACKET_SIZE {
            continue;
        }
        if flags & 0x80 != 0 {
            if let Some(old) = parse_ts_timestamp(&pkt[stamps..stamps + 5]) {
                let new = subtract_ts_clock(old, shift);
                write_ts_timestamp(&mut pkt[stamps..stamps + 5], new);
            }
        }
        if flags & 0x40 != 0 && stamps + 10 <= TS_PACKET_SIZE {
            if let Some(old) = parse_ts_timestamp(&pkt[stamps + 5..stamps + 10]) {
                let new = subtract_ts_clock(old, shift);
                write_ts_timestamp(&mut pkt[stamps + 5..stamps + 10], new);
            }
        }
    }
    out
}

/// Output continuity state for a subscriber whose stream has been spliced.
///
/// A salvage drops the RTP datagrams between the prefix and suffix, so their
/// MPEG-TS continuity counters no longer meet at the seam even though the
/// video access units are complete. Rewriting only the four-bit counter (the
/// payload is untouched) keeps strict demuxers from classifying the new IDR as
/// a corrupt continuation. The offset is re-anchored once per PID at a splice;
/// discontinuities inside a contiguous source range remain visible.
#[derive(Debug, Default)]
struct TsContinuity {
    generation: u64,
    pids: HashMap<u16, CcCursor>,
}

#[derive(Debug, Clone, Copy)]
struct CcCursor {
    delta: u8,
    last_out: u8,
    generation: u64,
}

impl TsContinuity {
    /// The next payload packet of every PID must follow the last output packet
    /// of that PID, irrespective of how many source datagrams the splice skipped.
    fn begin_splice(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn repair(&mut self, frame: &mut [u8]) {
        let generation = self.generation;
        for pkt in frame.chunks_exact_mut(TS_PACKET_SIZE) {
            if pkt[0] != TS_SYNC_BYTE {
                continue;
            }
            let pid = ((pkt[1] & 0x1f) as u16) << 8 | pkt[2] as u16;
            if pid == 0x1fff {
                continue;
            }
            let afc = (pkt[3] >> 4) & 0x03;
            if afc & 0x01 == 0 {
                // Adaptation-only packets carry no payload. Once a PID is known,
                // repeat its last payload counter instead of preserving an old
                // value from before the splice.
                if let Some(cursor) = self.pids.get(&pid) {
                    pkt[3] = (pkt[3] & 0xf0) | cursor.last_out;
                }
                continue;
            }
            let original = pkt[3] & 0x0f;
            let cursor = self.pids.entry(pid).or_insert(CcCursor {
                delta: 0,
                last_out: original,
                generation,
            });
            if cursor.generation != generation {
                let next = cursor.last_out.wrapping_add(1) & 0x0f;
                cursor.delta = next.wrapping_sub(original) & 0x0f;
                cursor.last_out = next;
                cursor.generation = generation;
            } else {
                cursor.last_out = original.wrapping_add(cursor.delta) & 0x0f;
            }
            pkt[3] = (pkt[3] & 0xf0) | cursor.last_out;
        }
    }
}

/// Video PES presentation clocks, in transport order, for a frame range.
fn video_presentation_clocks(
    frames: &[(RtpStamp, Vec<u8>)],
    range: std::ops::Range<usize>,
) -> Vec<u64> {
    let mut values = Vec::new();
    for (_, bytes) in &frames[range] {
        collect_video_presentation_clocks(bytes, &mut values);
    }
    values
}

fn collect_video_presentation_clocks(bytes: &[u8], values: &mut Vec<u64>) {
    for pkt in bytes.chunks_exact(TS_PACKET_SIZE) {
        if pkt[0] != TS_SYNC_BYTE || pkt[1] & 0x40 == 0 {
            continue;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 {
            continue;
        }
        let off = if afc & 0x02 != 0 {
            5 + pkt[4] as usize
        } else {
            4
        };
        if off + 14 > TS_PACKET_SIZE
            || pkt[off] != 0
            || pkt[off + 1] != 0
            || pkt[off + 2] != 1
            || !(0xe0u8..=0xefu8).contains(&pkt[off + 3])
            || pkt[off + 7] & 0x80 == 0
        {
            continue;
        }
        if let Some(pts) = parse_ts_timestamp(&pkt[off + 9..off + 14]) {
            values.push(pts);
        }
    }
}

/// Nominal display interval from consecutive video PES clocks. Sorting removes
/// reorder effects; the median ignores the occasional encoder timestamp jitter.
fn nominal_frame_ticks(frames: &[(RtpStamp, Vec<u8>)]) -> Option<i64> {
    let mut pts = video_presentation_clocks(frames, 0..frames.len());
    pts.sort_unstable();
    pts.dedup();
    let mut deltas: Vec<i64> = pts
        .windows(2)
        .filter_map(|w| {
            let d = w[1].checked_sub(w[0])? as i64;
            (300..=18_000).contains(&d).then_some(d)
        })
        .collect();
    if deltas.is_empty() {
        return None;
    }
    deltas.sort_unstable();
    Some(deltas[deltas.len() / 2])
}

/// How much to subtract from the suffix clocks so the rescued IDR follows the
/// last picture the client already has at one normal frame interval.
fn salvage_clock_shift(
    frames: &[(RtpStamp, Vec<u8>)],
    start: usize,
    prefix_end: usize,
    tail_start: usize,
    delivered_video_pts: Option<u64>,
) -> Option<i64> {
    let tick = nominal_frame_ticks(frames)?;
    let tail_pts = *video_presentation_clocks(frames, tail_start..frames.len()).first()? as i64;
    let anchor = if prefix_end > start {
        // Transport order is not presentation order (B-frames carry earlier
        // PTS values after later ones). Anchor on the newest picture time
        // actually queued, not on the last PES header encountered.
        let prefix_pts = *video_presentation_clocks(frames, start..prefix_end)
            .iter()
            .max()? as i64;
        prefix_pts.checked_add(tick)?
    } else {
        // No usable video prefix: the last picture is the tail of the unicast
        // burst. Use the real presentation clock the burst delivered; the RTP
        // sampling timestamp is not wall-clock and made the repaired gap
        // 165–680 ms instead of one frame on the field streams.
        delivered_video_pts? as i64 + tick
    };
    // Only forward jumps are salvageable. Ignore implausible clocks (a source
    // reset may make PTS and RTP disagree by hours rather than one hole).
    let shift = tail_pts.checked_sub(anchor)?;
    (shift > 0 && shift <= 90_000 * 60).then_some(shift)
}

fn salvage_handover_window(
    frames: &[(RtpStamp, Vec<u8>)],
    start: usize,
    seam_ok: bool,
) -> Option<HandoverSalvage> {
    if frames.len().saturating_sub(start) < 2 {
        return None;
    }
    let mut first_gap_end = None;
    let mut last_gap_end = None;
    for i in start..frames.len() - 1 {
        if frames[i + 1].0.seq != frames[i].0.seq.wrapping_add(1) {
            first_gap_end.get_or_insert(i);
            last_gap_end = Some(i);
        }
    }
    let last_gap_end = last_gap_end?;

    // Never finish the prefix mid-access-unit: feeding only the start of an AU
    // is just as corrupt as the hole. The byte before a later PES start is the
    // last safe cut. A PES start *after* a hole cannot certify the preceding
    // AU: the missing datagrams may have carried that AU's trailing slices.
    // A missing seam packet means the unicast tail is already incomplete, so
    // only the clean suffix may be rescued in that case.
    let prefix_end = if seam_ok {
        let (starts, _) = video_access_unit_scan(frames);
        starts
            .into_iter()
            .filter(|&s| s > start && s <= first_gap_end.expect("a gap exists"))
            .max()
            .unwrap_or(start)
    } else {
        start
    };
    let tail_offset = last_gap_end + 1;
    // Only the payload scanner can certify a decodable restart. The transport
    // random-access flag is advisory and can sit on a non-IDR or mid-AU
    // datagram; trusting it here handed the decoder a broken suffix.
    let (_, restarts) = video_access_unit_scan(&frames[tail_offset..]);
    let tail_start = restarts.into_iter().next().map(|i| i + tail_offset);
    let result = HandoverSalvage {
        prefix_end,
        tail_start,
    };
    (result.prefix_end > start || result.tail_start.is_some()).then_some(result)
}

impl Handover {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// `live` mode (`?fcc_handover=live`): never make the client catch up — the
    /// held backlog is trimmed to a short window near the live edge instead.
    pub fn with_live_jump(live: bool) -> Arc<Self> {
        Self::with_policy(live, false)
    }

    /// Production hand-over: keep the healthy unicast in charge for a minimum
    /// dwell while multicast is held. Unit tests keep the immediate rendezvous
    /// via [`Self::new`].
    pub(crate) fn with_policy(live: bool, soak_required: bool) -> Arc<Self> {
        Arc::new(Self {
            live_jump: live,
            soak_required: AtomicBool::new(soak_required),
            ..Self::default()
        })
    }

    fn handover_permitted(&self) -> bool {
        !self.soak_required.load(Ordering::Acquire) || self.soak_ready.load(Ordering::Acquire)
    }

    /// True once the dwell requirement has been lifted (or was never set).
    pub fn soak_ready(&self) -> bool {
        self.handover_permitted()
    }

    /// Lift the dwell gate: the healthy soak elapsed, or unicast is ending and
    /// the normal rendezvous/fallback must be allowed to take over.
    pub fn open_handover_gate(&self) {
        self.soak_ready.store(true, Ordering::Release);
    }

    /// True when this handover should jump to the live edge instead of handing
    /// over the whole backlog.
    pub fn live_jump(&self) -> bool {
        self.live_jump
    }

    fn delivered_raw(&self) -> Option<(u16, u32)> {
        let raw = self.delivered.load(Ordering::Acquire);
        if raw == 0 {
            return None;
        }
        Some(((raw - 1) as u16, self.delivered_ts.load(Ordering::Relaxed)))
    }

    /// Hold the unicast/multicast write hand-over gate.
    ///
    /// The unicast side checks [`Self::armed`] after entering the gate and
    /// publishes [`Self::set_delivered`] before leaving it. The rx side only
    /// enters to flush after arming, so the delivered sequence it reads is the
    /// final one the client actually received.
    pub fn lock_write(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publish the last unicast frame handed to the client (session side).
    pub fn set_delivered(&self, stamp: RtpStamp) {
        self.delivered_ts.store(stamp.ts, Ordering::Relaxed);
        self.delivered
            .store(stamp.seq as u32 + 1, Ordering::Release);
    }

    /// Record the presentation clock carried by a delivered burst packet.
    pub fn note_delivered_video_clock(&self, bytes: &[u8]) {
        let mut pts = Vec::new();
        collect_video_presentation_clocks(bytes, &mut pts);
        for value in pts {
            // Bias by one so the zero-initialised atomic can represent "unset".
            self.delivered_video_pts
                .fetch_max(value + 1, Ordering::Relaxed);
        }
    }

    pub fn delivered_video_pts(&self) -> Option<u64> {
        self.delivered_video_pts
            .load(Ordering::Relaxed)
            .checked_sub(1)
    }

    /// True once the multicast has taken over (rendezvous or fallback).
    pub fn armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// True once the frame that continues the stream has been handed over; from
    /// here on every following frame goes to the client.
    pub fn released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    /// Mark the hold finished (the rx thread does this after flushing).
    fn mark_released(&self) {
        self.released.store(true, Ordering::Release);
    }

    /// What the burst has delivered so far (the flush uses it to pick the frames
    /// the client still needs).
    pub fn delivered_seq(&self) -> Option<u16> {
        self.delivered_raw().map(|(seq, _)| seq)
    }

    /// True only when the takeover was the arithmetic continuation of the burst
    /// (no gap, no duplicate); false after a fallback.
    pub fn met(&self) -> bool {
        self.met.load(Ordering::Acquire)
    }

    /// The rx thread records a continuous handover (the frame right after the
    /// burst's progress was still buffered, so the flush closes the gap).
    fn mark_met(&self) {
        self.met.store(true, Ordering::Release);
    }

    /// Release the subscriber without a rendezvous (session-side deadline). The
    /// rx thread still flushes whatever it buffered, so this is "stop waiting",
    /// not "drop the buffered content".
    pub fn force_arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// First multicast frame observed, if any (diagnostics).
    pub fn first(&self) -> Option<RtpStamp> {
        let raw = self.first_seq.load(Ordering::Acquire);
        if raw == 0 {
            return None;
        }
        Some(RtpStamp {
            seq: (raw - 1) as u16,
            ts: self.first_ts.load(Ordering::Relaxed),
        })
    }

    pub fn held_drops(&self) -> u64 {
        self.held_drops.load(Ordering::Relaxed)
    }

    /// Remember any PAT/PMT in a forwarded frame, from **either** feed.
    pub fn note_psi(&self, payload: &[u8]) {
        self.psi.lock().unwrap().observe(payload);
    }

    /// PSI to write before the resumed stream when the handover window has none.
    pub fn psi_injection(&self) -> Vec<Vec<u8>> {
        self.psi.lock().unwrap().injection()
    }

    /// The rx thread's reference-based rendezvous: the unicast has caught up with
    /// the oldest multicast frame still buffered, so flushing from
    /// `delivered + 1` continues the client's stream with no hole. This is the
    /// reference implementation's `mcast_first_seq + 2` rule, adapted to a
    /// sliding buffer (the "first" is what we still hold).
    fn arm_from_queue(&self) {
        if self.handover_permitted() {
            self.armed.store(true, Ordering::Release);
        }
    }

    /// The oldest multicast frame still buffered, +1 (0 = queue empty). Published
    /// by the rx thread so the session can report the *real* hole and the
    /// alignment of the frame it is about to hand over.
    fn set_queue_first(&self, first: Option<RtpStamp>) {
        match first {
            Some(s) => {
                self.queue_first_ts.store(s.ts, Ordering::Relaxed);
                self.queue_first.store(s.seq as u32 + 1, Ordering::Release);
            }
            None => self.queue_first.store(0, Ordering::Release),
        }
    }

    /// Record the first frame the flush handed over (rx thread). Published
    /// **before** `mark_released`, so the session's bounded wait on `released`
    /// also waits for the real switch point.
    fn set_flush_first(&self, stamp: RtpStamp) {
        self.flush_first
            .store(stamp.seq as u32 + 1, Ordering::Release);
    }

    /// The sequence the client's stream continues at — the first frame the flush
    /// handed over — once the flush has published it.
    pub fn flush_first_seq(&self) -> Option<u16> {
        let raw = self.flush_first.load(Ordering::Acquire);
        if raw == 0 {
            None
        } else {
            Some((raw - 1) as u16)
        }
    }

    /// Frames that were never delivered by either feed (the hole the player
    /// sees). Measured against the oldest buffered frame, **not** against the
    /// multicast's live position: the buffered frames are content the flush will
    /// deliver, so counting them as a hole overstated it by an order of magnitude
    /// in the field (1122 reported vs 150 real).
    pub fn hole_packets(&self) -> Option<i32> {
        let (target, _) = self.delivered_raw()?;
        let first = match self.queue_first.load(Ordering::Acquire) {
            0 => self.last_seq.load(Ordering::Acquire),
            raw => raw,
        };
        if first == 0 {
            return None;
        }
        let gap = (first - 1) as u16;
        Some(gap.wrapping_sub(target).wrapping_add(1) as i16 as i32)
    }

    /// Record the alignment measured at the flush (rx thread).
    fn set_alignment_ms(&self, ms: i32) {
        self.align_ms_biased
            .store((ms + 32_768 + 1) as u32, Ordering::Release);
    }

    /// The burst's last delivered media clock (for the alignment measurement).
    pub fn delivered_ts(&self) -> Option<u32> {
        self.delivered_raw().map(|(_, ts)| ts)
    }

    /// Media-clock difference between the burst's last delivered frame and the
    /// multicast frame the flush is about to hand over, in milliseconds.
    ///
    /// This is the cross-check the sequence rendezvous cannot provide: the whole
    /// mechanism assumes both feeds number the **same content timeline**, and an
    /// operator that re-stamps the unicast RTP sequence numbers would make the arm
    /// fire at the wrong content position — the byte stream stays "continuous"
    /// while the picture jumps, which is exactly 花屏 with no visible gap. The
    /// 90 kHz timestamp is content-derived, so a small value (about one frame)
    /// confirms the alignment and a large one exposes the misalignment.
    ///
    /// Compare against the **oldest buffered** frame, not the newest received one:
    /// the newest is simply `buffer depth` ahead, which is what a first version of
    /// this check got wrong (it reported 308 ms — exactly the 278 held frames —
    /// and would have sent the field chasing a phantom).
    pub fn ts_gap_ms(&self) -> Option<i32> {
        match self.align_ms_biased.load(Ordering::Acquire) {
            0 => None,
            v => Some(v as i32 - 32_768 - 1),
        }
    }

    /// `(delivered unicast frame, latest multicast frame)` — both sides of the
    /// rendezvous, for the handover diagnostics.
    pub fn progress(&self) -> (Option<RtpStamp>, Option<RtpStamp>) {
        let delivered = self.delivered_raw().map(|(seq, ts)| RtpStamp { seq, ts });
        let last = match self.last_seq.load(Ordering::Acquire) {
            0 => None,
            raw => Some(RtpStamp {
                seq: (raw - 1) as u16,
                ts: self.last_ts.load(Ordering::Relaxed),
            }),
        };
        (delivered, last)
    }

    /// How far the multicast's live progress is ahead of what the burst has
    /// delivered, in RTP packets and in media milliseconds. Read *before* the
    /// fallback release: that difference is the hole the player is about to see.
    pub fn switch_gap(&self) -> Option<(i32, i32)> {
        let (target, target_ts) = self.delivered_raw()?;
        let raw = self.last_seq.load(Ordering::Acquire);
        if raw == 0 {
            return None;
        }
        let ahead = (raw - 1) as u16;
        let seq_gap = ahead.wrapping_sub(target) as i16 as i32;
        let ts_gap = self.last_ts.load(Ordering::Relaxed).wrapping_sub(target_ts) as i32;
        Some((seq_gap, ts_gap / 90))
    }

    /// Multicast side: feed one frame; the caller acts on the returned verdict.
    fn observe(&self, stamp: RtpStamp) -> Observe {
        if self.first_seq.load(Ordering::Relaxed) == 0 {
            self.first_ts.store(stamp.ts, Ordering::Relaxed);
            let _ = self.first_seq.compare_exchange(
                0,
                stamp.seq as u32 + 1,
                Ordering::Release,
                Ordering::Relaxed,
            );
        }
        self.last_ts.store(stamp.ts, Ordering::Relaxed);
        self.last_seq.store(stamp.seq as u32 + 1, Ordering::Release);
        let Some((target, _)) = self.delivered_raw() else {
            // The burst has not delivered anything yet: nothing to rendezvous with.
            return Observe::Hold;
        };
        if !self.handover_permitted() {
            // Soaking: multicast that is level with or behind the unicast is
            // content the burst already carried (or is about to). Never arm
            // early; let the rx side discard duplicates while it keeps holding
            // only genuinely future frames.
            return if stamp.seq.wrapping_sub(target) as i16 <= 1 {
                Observe::Caught
            } else {
                Observe::Hold
            };
        }
        match stamp.seq.wrapping_sub(target) as i16 {
            // Exactly the next frame: the continuation. This is the seamless
            // switch — the burst ends here and the multicast carries on.
            1 => {
                self.met.store(true, Ordering::Release);
                self.armed.store(true, Ordering::Release);
                Observe::Take
            }
            // Caught up, but this frame is what the client already has (the burst
            // stepped over 1 because it runs faster than real time): stop the
            // burst now and take the *next* multicast frame.
            d if d <= 1 => {
                self.armed.store(true, Ordering::Release);
                Observe::Caught
            }
            // Still ahead of the burst: the burst will deliver this content
            // itself, forwarding it now would skip the difference.
            _ => Observe::Hold,
        }
    }

    fn note_held_drop(&self) {
        self.held_drops.fetch_add(1, Ordering::Relaxed);
    }
}

/// Does `payload` look like MPEG-TS? Mirrors what rtp2httpd checks before
/// accepting a bare-TS datagram: 188-byte alignment plus the 0x47 sync byte at
/// the start and at up to three successive packet boundaries.
///
/// Public because the FCC unicast path must apply the **same** gate: forwarding
/// whatever a datagram happens to contain put control/garbage bytes straight
/// into the client's TS stream.
pub fn looks_like_mpegts(payload: &[u8]) -> bool {
    if payload.len() < TS_PACKET_SIZE || payload[0] != TS_SYNC_BYTE {
        return false;
    }
    if payload.len() % TS_PACKET_SIZE != 0 {
        return false;
    }
    let mut checked = 0;
    let mut offset = 0;
    while offset + TS_PACKET_SIZE <= payload.len() && checked < 3 {
        if payload[offset] != TS_SYNC_BYTE {
            return false;
        }
        checked += 1;
        offset += TS_PACKET_SIZE;
    }
    true
}

/// Classify one datagram: the mode it votes for plus the payload range when the
/// datagram is RTP.
///
/// Content first (RTP whose payload is MPEG-TS → `Rtp`; a datagram that itself
/// looks like MPEG-TS → `RawTs`), then the historical first-byte heuristic as a
/// fallback so exotic streams keep behaving exactly as before: the RTP v2 bit
/// means "strip", anything else means "raw".
fn classify_datagram(data: &[u8]) -> (ChannelMode, Option<(usize, usize)>) {
    let rtp = rtp_payload(data).filter(|(s, e)| e > s);
    if let Some((s, e)) = rtp {
        if looks_like_mpegts(&data[s..e]) {
            return (ChannelMode::Rtp, Some((s, e)));
        }
    }
    if looks_like_mpegts(data) {
        return (ChannelMode::RawTs, None);
    }
    if !data.is_empty() && (data[0] & 0xC0) == 0x80 {
        (ChannelMode::Rtp, rtp)
    } else {
        (ChannelMode::RawTs, None)
    }
}

/// Map channel lifecycle + last-data recency to the shared verdict vocabulary.
fn verdict_of(lifecycle: Lifecycle, last_data_at: Option<Instant>, now: Instant) -> &'static str {
    match lifecycle {
        Lifecycle::Joining => "starting",
        Lifecycle::Draining | Lifecycle::Dying => "ended",
        Lifecycle::Active => match last_data_at {
            Some(at) if now.duration_since(at) < VERDICT_STALLED_AFTER => "ok",
            Some(_) => "stalled",
            None => "starting",
        },
    }
}

/// Upstream sessions held for a registry channel.
///
/// The rx thread *takes* the UDP fd out of the channel state while streaming
/// (`channel_rx_loop_inner`), so "is `udp_fd` in the state?" is not a valid
/// "is the join held?" signal — lifecycle is. Active/Draining always hold the
/// IGMP join; Joining holds it only once the fd has been stored (join
/// completed, rx thread not started yet); Dying has already released it.
fn upstream_sessions_of(lifecycle: Lifecycle, fd_in_state: bool) -> usize {
    match lifecycle {
        Lifecycle::Dying => 0,
        Lifecycle::Joining => usize::from(fd_in_state),
        Lifecycle::Active | Lifecycle::Draining => 1,
    }
}

/// Source-plane kind of a registry channel. The registry only ever holds IGMP
/// joins today; T-11/T-13 generalise the key so unicast producers register
/// here too, at which point this returns their real kind.
const SOURCE_KIND_MULTICAST: &str = "multicast";

/// Position semantics of a registry channel: live streams only for now
/// (catchup positions arrive with the source model, T-11).
const POSITION_LIVE: &str = "live";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// IGMP join in progress (on the subscribing client thread).
    Joining,
    /// UDP socket open, rx thread running.
    Active,
    /// Zero subscribers; waiting out the drain window.
    Draining,
    /// Socket closed; waiting to be dropped from the map.
    Dying,
}

/// Mutable per-channel state, guarded by [`Channel::state`].
struct ChannelState {
    lifecycle: Lifecycle,
    /// Owned UDP fd (closed on teardown → kernel sends IGMP leave).
    udp_fd: Option<OwnedFd>,
    /// Subscribed clients.
    subscribers: Vec<Subscriber>,
    /// Absolute deadline for the current drain window (set when entering
    /// Draining). Probe connections get a short window, real viewers the
    /// full `leave_delay` (re-zap cache).
    drain_until: Option<Instant>,
    /// Stream format as last observed by the rx thread (`Unknown` until the
    /// first datagram). Diagnostics only.
    mode: ChannelMode,
    /// Datagrams forwarded since the channel was created.
    packets_total: u64,
    /// Payload bytes forwarded since the channel was created.
    bytes_total: u64,
    /// Slow/dead subscribers reaped by the rx thread (diagnostics).
    dropped_subs_total: u64,
    /// Last time a datagram was forwarded to subscribers. `None` until the
    /// first datagram arrives. Diagnostics only (drives the `verdict` field of
    /// the source-plane snapshot); the failover decision itself lives in the
    /// web-api watchdog and does not read this.
    last_data_at: Option<Instant>,
    /// Reason attached to the current non-streaming state (e.g. why the
    /// channel is draining). Reserved/optional — nothing depends on it yet.
    last_reason: Option<String>,
    /// Mode re-decisions during the probe window (T-05 diagnostics).
    mode_switches_total: u64,
    /// Datagrams dropped because they did not look like MPEG-TS / RTP (T-05).
    probe_drops_total: u64,
    /// Datagrams dropped for being duplicates / out of order (window-late).
    late_drops_total: u64,
    /// Frames the reorder window delivered out of arrival order (rescued).
    reorder_recovered_total: u64,
    /// Gaps wider than the reorder window, declared lost.
    reorder_lost_total: u64,
    /// Slots the reorder window had to recycle (their occupant belonged to an
    /// earlier lap). 0 on a healthy feed; a rising value means the window is
    /// being starved by network loss.
    reorder_recycled_total: u64,
    /// Receive-buffer size the kernel actually granted to this channel's
    /// multicast socket, read back after the join (`SO_RCVBUF`). Diagnostics —
    /// and the *only* place the "I asked for 16 MB but got 0.34 MB" class of
    /// failure is visible without reading the join-time log line: compare it
    /// with the configured `[network] recv_buffer_size`.
    recv_buffer_effective: u64,
    /// FEC media packets fed to the SMPTE 2022-1 decoder (diagnostics).
    fec_packets_total: u64,
    /// Media packets recovered by FEC and handed to the reorder window.
    fec_recovered_total: u64,
    /// Frames dropped because a client's backlog hit its ceiling — the live cap
    /// ([`PENDING_FRAMES_MAX`]), or the bigger hand-over cap
    /// ([`HANDOVER_BACKLOG_MAX`]) while a hand-over backlog was draining.
    pending_drops_total: u64,
    /// Times a client's socket was full when a frame was due (backpressure
    /// events). Non-zero with `pending_drops_total == 0` is the healthy case:
    /// the player hiccuped and the engine absorbed it without losing a frame.
    pending_stalls_total: u64,
    /// Measured payload rate of the stream over the last diagnostics window
    /// (kbit/s). Compared per client with `SubscriberInfo::client_kbps`.
    stream_kbps: u32,
    /// FCC phase of the *client-facing* stream (see [`ChannelSnapshot::fcc`]).
    /// Diagnostics only: it exists so `/status` can show that a zap is being
    /// served from the operator's unicast burst before the multicast takes over.
    fcc_phase: u8,
    /// FCC burst byte counters (see [`FccTraffic`]) — shared with the front
    /// server's burst loop through [`ChannelRegistry::fcc_traffic`].
    fcc: Arc<FccTraffic>,
    /// Snapshot source: the newest I-frame of this channel (see [`GopCache`]).
    gop: GopCache,
}

/// A takeover that is **not** the arithmetic continuation is still handed over
/// when the gap is small: a decoder rides through a few missing frames. Above
/// this many packets it is a line jump, and a jump must land on a random-access
/// frame or the decoder shows garbage until the next one (field 2026-10-04:
/// `NOT seamless — the player loses 6825 packets` after a premature FMT 4 switch).
const REANCHOR_MIN_HOLE_PACKETS: i32 = 512;
/// Any hole in the held multicast window is now a reason to re-anchor instead of
/// handing the window over (2026-12-12). The thresholds used to be "≥256 frames
/// or ≥5% of the window"; anything smaller was delivered, and the decoder showed
/// it as 花屏 until the next random-access frame. The 4K capture of 2026-12-12 is
/// the field case: a switch left 1–47 missing TS packets at the seam, the frame
/// straddling it broke, and the picture stayed corrupted until the next IDR
/// (≈1 s of 4K). A short freeze is the cheaper trade.
///
/// How long a re-anchored subscriber waits for a random-access frame before
/// taking whatever arrives: a freeze has to end.
const REANCHOR_WAIT: Duration = Duration::from_secs(3);
/// How many recently arrived datagrams are retained while waiting for a
/// decodable restart. An IDR's NAL header can follow its AUD/parameter-set
/// prefix in a later RTP datagram, so the prefix has to stay available until
/// the slice is confirmed. 300 frames covers three seconds at 100 fps; the
/// normal wait is at most one GOP.
const REANCHOR_PROBE_FRAMES: usize = 300;

struct Subscriber {
    id: u64,
    /// Write end owned by the channel (rx thread writes here).
    pipe_w: OwnedFd,
    dead: bool,
    /// Single-viewer fast path: while this subscriber is the channel's only
    /// viewer, the rx thread sends frames straight to a duplicated copy of the
    /// client's TCP socket — no pipe hop, no per-datagram splice-thread wake.
    /// Set at attach time iff the channel was empty and a direct-capable fd was
    /// offered; the next subscriber to attach demotes every existing direct
    /// subscriber back to the shared pipe fan-out.
    direct: bool,
    /// Dup'd client TCP fd, used by the rx thread only while `direct`.
    direct_fd: Option<OwnedFd>,
    /// Bytes accepted by the client's TCP socket on the direct path, shared
    /// with the connection's stream guard. The splice loop sees no pipe data
    /// while this subscriber is sole viewer, so without this counter the guard
    /// would treat a healthy direct stream as zero-throughput and cut it after
    /// the grace+window period. Ticks swap it to zero; `None` in tests/pipe.
    direct_progress: Option<Arc<AtomicU64>>,
    /// Latched after the client's HTTP response headers are on the wire; the
    /// rx thread must not send before that or TS bytes would precede the 200.
    direct_ready: bool,
    /// FCC handover rendezvous: while set, the rx thread holds multicast frames
    /// back until the unicast burst has caught up with them (see [`Handover`]).
    /// `None` for ordinary subscribers — the common case, zero extra cost.
    hold: Option<Arc<Handover>>,
    /// Peer address of the connected client (diagnostics).
    peer: SocketAddr,
    /// Last time a frame was successfully written to this subscriber. Used to
    /// reap zombie clients (TCP half-open / stopped reading) whose pipe stays
    /// full, without ever killing a merely-slow-but-alive player.
    last_success: std::time::Instant,
    /// When this connection attached; short-lived (probe) connections get a
    /// shortened drain so a scanning player does not pile up IGMP joins.
    attached_at: std::time::Instant,
    /// Multicast frames buffered while an FCC handover is pending (see
    /// [`HOLD_QUEUE_FRAMES`]); empty for every ordinary subscriber.
    hold_queue: VecDeque<(RtpStamp, Vec<u8>)>,
    /// Frames this client is **owed** but whose socket would not take them right
    /// now — the handover burst, plus anything it falls behind on afterwards.
    /// Drained opportunistically (non-blocking) on every batch, so the rx thread
    /// never blocks on one viewer: a blocked rx thread stops reading the
    /// multicast socket, and a router's default `rmem_max` caps that receive
    /// buffer at ~0.3 MB (≈250 ms of a 9 Mbps stream), so blocking drops live
    /// packets for **every** viewer of the channel.
    pending: VecDeque<(RtpStamp, Vec<u8>)>,
    /// Bytes of `pending.front()` already on the wire (non-zero only after a
    /// partial write). Kept so a frame the client's socket cut in half is
    /// **resumed** instead of being truncated — a truncated frame breaks the
    /// client's 188-byte TS alignment for the rest of the stream.
    pending_sent: usize,
    /// PTS/DTS/PCR offset applied to every frame written to this subscriber
    /// after a holey hand-over is salvaged. Zero until that splice.
    ts_shift: i64,
    /// Continuity-counter repair, enabled at the same salvage. `None` on the
    /// ordinary path keeps the per-packet hot path free of counter bookkeeping.
    continuity: Option<TsContinuity>,
    /// True while this subscriber is draining a **hand-over backlog**: the flush
    /// moved the whole hold window into `pending` at once, so the backlog is
    /// bounded by [`HANDOVER_BACKLOG_MAX`] instead of [`PENDING_FRAMES_MAX`].
    /// Cleared lazily (in `queue_pending`) once the backlog is back under the live
    /// cap, which keeps a slow live client bounded by the live ceiling again.
    handover_backlog: bool,
    /// Frames thrown away because `pending` hit its ceiling
    /// ([`PENDING_FRAMES_MAX`] on the live path, [`HANDOVER_BACKLOG_MAX`] while a
    /// hand-over backlog is draining).
    pending_dropped: u64,
    /// How many times the backlog drain hit a full socket and had to wait for
    /// the next batch (i.e. the client pushed back). Non-zero with
    /// `pending_dropped == 0` is the healthy case: the player hiccuped and the
    /// engine absorbed it **without losing a frame**.
    pending_stalls: u64,
    /// When the current catch-up backlog started (watchdog, see
    /// [`CATCHUP_GRACE`]); `None` while nothing is owed.
    pending_since: Option<Instant>,
    /// High-water mark of `pending` since `pending_since`, so "no progress at
    /// all" can be told apart from "draining slowly".
    pending_peak: usize,
    /// Frames successfully written to this client (drain-rate diagnostic).
    frames_sent: u64,
    /// Payload bytes handed to this client's sink since it attached: the bytes
    /// `send()` accepted on the single-viewer direct path, or the bytes written
    /// into this client's pipe for the shared splice fan-out. Counted at the one
    /// point both paths pass through, so the panel reports a **measured** 上行 TX
    /// instead of the old estimate (`frames_sent` × average frame size).
    bytes_sent: u64,
    /// Frames the client's socket would not take **when they were due** — the
    /// backpressure events. They are *deferred*, not lost: the frame goes to
    /// [`Subscriber::pending`] and is written as soon as the socket drains. A
    /// non-zero value with `pending_dropped == 0` is therefore the healthy
    /// "the player hiccuped and the engine absorbed it" case.
    frames_deferred: u64,
    /// Frames the engine genuinely **threw away** for this client: either the
    /// backlog hit its ceiling (the oldest frames are discarded to stay near the
    /// live edge) or a catch-up jump skipped them deliberately.
    /// Any non-zero value is visible damage in the client's picture — unlike
    /// `frames_deferred`, which is recovered.
    frames_dropped: u64,
    /// Set once this client has shown it cannot drain a handover backlog
    /// (see [`CATCHUP_GRACE`]). From then on the client is in **live-edge
    /// tracking**: its backlog is kept between [`LIVE_TARGET_FRAMES`] and
    /// [`LIVE_HIGH_WATER_FRAMES`] by skipping forward onto decodable frames,
    /// instead of one big jump per [`LIVE_SKIP_MIN_INTERVAL`]-throttled cut.
    live_track: bool,
    /// When the last live-edge skip happened (thrash guard).
    /// Set when a hand-over could not continue the client's stream (see the flush
    /// branch that sets it): every frame is withheld until a random-access frame
    /// arrives, so the viewer gets a short freeze instead of decoding a mid-GOP
    /// jump. Holds the deadline — the wait must not last forever.
    await_restart: Option<Instant>,
    /// Recent frames retained while `await_restart` is active, so a restart
    /// found across RTP datagrams can be replayed from its very first frame
    /// (including AUD/VPS/SPS/PPS) instead of starting mid-access-unit.
    reanchor_probe: VecDeque<(RtpStamp, Vec<u8>)>,
    last_skip_at: Option<Instant>,
    /// Live-edge skips performed for this client (diagnostics).
    live_skips: u64,
    /// Last `frames_sent` sampled by the diagnostics window, so the client's
    /// real drain rate can be derived without a second counter.
    win_prev_frames_sent: u64,
    /// Client drain rate measured over the last diagnostics window (frames/s).
    client_fps: u32,
    /// Client drain rate in kbit/s, derived from [`Subscriber::client_fps`] and
    /// the channel's measured average frame size. This is the number to compare
    /// with the stream's rate: a client below it **cannot** be served without
    /// dropping content, whatever the engine does.
    client_kbps: u32,
    /// Consecutive diagnostics windows in which this client took less than 90%
    /// of what the stream delivered (a sustained deficit, i.e. a bandwidth- or
    /// CPU-limited client rather than a transient hiccup).
    deficit_windows: u8,
    /// `frames_sent` at the previous [`CATCHUP_GRACE`] check, so phase 1 can tell
    /// "reading, but never enough" (structurally slow → live-edge tracking) from
    /// "not reading at all" (stalled → leave it alone, it will catch up).
    grace_prev_frames_sent: u64,
    /// Consecutive grace windows that were "reading but not progressing"
    /// (see [`GRACE_WINDOWS_TO_CLASSIFY`]).
    slow_windows: u8,
}

/// What happened to one frame handed to [`Subscriber::write_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteOutcome {
    /// Fully written.
    Written,
    /// The client's buffer filled up mid-frame: `n` bytes are already on the
    /// wire and the rest must be written later, **in order**.
    ///
    /// A TCP `send` that cannot take the whole frame writes as much as it can
    /// and then reports `EAGAIN`. Treating that as "frame dropped" (what this
    /// did before) both loses the tail of the frame and desynchronises the
    /// client's 188-byte TS alignment for everything that follows — the frame
    /// must be resumed, never truncated.
    Short(usize),
    /// The client's buffer is full and nothing was written: the frame must be
    /// deferred (a slow-but-alive player must never be disconnected).
    Dropped,
    /// The subscriber is gone and must be reaped.
    Dead,
}

impl Subscriber {
    /// Write one frame (or the remainder of one) to this client: the dup'd TCP
    /// socket when this is the channel's sole viewer (single-viewer fast path),
    /// else its private pipe.
    ///
    /// A full pipe or socket buffer only **defers** the frame: a slow-but-alive
    /// player must never be disconnected (that made players zap away
    /// mid-stream), and only a long-idle zombie is reaped.
    ///
    /// The write is all-or-nothing *in intent*: when the socket takes only part
    /// of the frame, the number of bytes already on the wire comes back as
    /// [`WriteOutcome::Short`] so the caller can resume exactly there. Returning
    /// a plain drop for that case (the previous behaviour) threw the tail away
    /// **after** having put the head on the wire, which shifts every following
    /// TS packet off the 188-byte boundary.
    ///
    /// Callers that need the whole frame on the wire pass the slice they still
    /// owe (see [`Subscriber::drain_pending`]).
    fn write_frame(&mut self, frame: &[u8], now: Instant, zombie_after: Duration) -> WriteOutcome {
        if self.direct {
            if !self.direct_ready {
                // HTTP headers not yet on the wire — not a client problem, and
                // not a reason to lose the frames: defer them (the queue is
                // drained once `mark_direct_ready` latches), or TS bytes would
                // precede the 200 response.
                return WriteOutcome::Dropped;
            }
            let Some(fd) = self.direct_fd.as_ref().map(|f| f.as_raw_fd()) else {
                return WriteOutcome::Dead;
            };
            let mut sent = 0usize;
            let mut err: Option<io::Error> = None;
            while sent < frame.len() {
                let w = unsafe {
                    libc::send(
                        fd,
                        frame[sent..].as_ptr() as *const libc::c_void,
                        frame.len() - sent,
                        libc::MSG_DONTWAIT,
                    )
                };
                if w < 0 {
                    err = Some(io::Error::last_os_error());
                    break;
                }
                if w == 0 {
                    err = Some(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "send() returned 0",
                    ));
                    break;
                }
                sent += w as usize;
            }
            // Count what actually left for this client before deciding the
            // outcome: a `Short(sent)` frame put `sent` bytes on the wire and the
            // caller resumes the rest, so those bytes belong in the ledger too.
            self.bytes_sent = self.bytes_sent.saturating_add(sent as u64);
            if sent > 0 {
                if let Some(progress) = &self.direct_progress {
                    progress.fetch_add(sent as u64, Ordering::Relaxed);
                }
            }
            if err.is_none() {
                self.last_success = now;
                self.frames_sent = self.frames_sent.saturating_add(1);
                return WriteOutcome::Written;
            }
            if sent > 0 {
                // Part of the frame is on the wire: the caller must resume it.
                return WriteOutcome::Short(sent);
            }
            return match err.map(|e| e.kind()).unwrap_or(io::ErrorKind::Other) {
                io::ErrorKind::Interrupted => WriteOutcome::Dropped,
                io::ErrorKind::WouldBlock => {
                    if now.duration_since(self.last_success) > zombie_after {
                        WriteOutcome::Dead
                    } else {
                        WriteOutcome::Dropped
                    }
                }
                _ => WriteOutcome::Dead,
            };
        }
        let w = unsafe {
            libc::write(
                self.pipe_w.as_raw_fd(),
                frame.as_ptr() as *const libc::c_void,
                frame.len(),
            )
        };
        if w < 0 {
            return match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => WriteOutcome::Dropped,
                io::ErrorKind::WouldBlock => {
                    if now.duration_since(self.last_success) > zombie_after {
                        WriteOutcome::Dead
                    } else {
                        WriteOutcome::Dropped
                    }
                }
                _ => WriteOutcome::Dead,
            };
        }
        // Bytes that entered this client's pipe are bytes the splice thread will
        // put on that client's socket (the pipe is a bounded 1 MiB staging
        // buffer, not a queue we can lose from), so the ledger counts them here.
        self.bytes_sent = self.bytes_sent.saturating_add(w as u64);
        if (w as usize) != frame.len() {
            // Only possible for a write larger than `PIPE_BUF` (frames are
            // smaller, so this is unreachable in practice). Resume it like the
            // socket path rather than splicing a torn frame into the stream.
            return WriteOutcome::Short(w as usize);
        }
        self.last_success = now;
        self.frames_sent = self.frames_sent.saturating_add(1);
        WriteOutcome::Written
    }

    /// Queue a frame the client is owed but whose socket would not take it.
    ///
    /// Bounded by the subscriber's current ceiling — [`PENDING_FRAMES_MAX`] on the
    /// live path, [`HANDOVER_BACKLOG_MAX`] while a hand-over backlog is draining.
    /// At the ceiling the **oldest** frame is dropped (and counted): a client that
    /// far behind is not playing this stream live anyway, and dropping the oldest
    /// makes the backlog converge on the live edge instead of drifting further
    /// behind forever.
    ///
    /// The two ceilings mean two different things, and the log has to say which one
    /// was hit: over the **live** cap is a client that cannot drain what it is owed;
    /// over the **hand-over** cap means even the whole hand-over window did not fit,
    /// i.e. content is lost at the switch — an engine-side defect, not a slow client
    /// (the 2026-10-04 field log read the old wording as "the client is too slow"
    /// while in fact the flush was trimming its own head).
    fn queue_pending(&mut self, stamp: Option<RtpStamp>, frame: &[u8]) {
        if self.ts_shift != 0 || self.continuity.is_some() {
            let mut outbound = shift_ts_timestamps(frame, self.ts_shift);
            if let Some(continuity) = self.continuity.as_mut() {
                continuity.repair(&mut outbound);
            }
            self.queue_pending_raw(stamp, &outbound);
        } else {
            self.queue_pending_raw(stamp, frame);
        }
    }

    /// Store a frame whose clocks are already on this subscriber's timeline.
    fn queue_pending_raw(&mut self, stamp: Option<RtpStamp>, frame: &[u8]) {
        let ceiling = if self.handover_backlog {
            HANDOVER_BACKLOG_MAX
        } else {
            PENDING_FRAMES_MAX
        };
        if self.pending.len() >= ceiling {
            let over_handover = self.handover_backlog;
            let head = self.pending.front().map(|(s, _)| s.seq);
            self.pending.pop_front();
            // The frame that was partially on the wire is gone with it: the
            // next one starts a fresh write.
            self.pending_sent = 0;
            self.pending_dropped = self.pending_dropped.saturating_add(1);
            self.frames_dropped = self.frames_dropped.saturating_add(1);
            if over_handover {
                if self.pending_dropped % 256 == 1 {
                    warn!(
                        "subscriber #{}: hand-over backlog hit its ceiling ({} frames, ceiling \
                         {}) — dropping the oldest frame (seq {:?}, {} dropped so far): content is \
                         lost at the switch, and this is the engine running out of backlog room, \
                         not the client being slow",
                        self.id,
                        self.pending.len(),
                        ceiling,
                        head,
                        self.pending_dropped
                    );
                }
            } else if self.pending_dropped % 512 == 1 {
                warn!(
                    "subscriber #{}: client is {} frames behind and not draining \
                     (socket buffer full) — dropping the oldest frames to stay near \
                     the live edge ({} dropped so far)",
                    self.id,
                    self.pending.len(),
                    self.pending_dropped
                );
            }
        }
        self.pending
            .push_back((stamp.unwrap_or(RtpStamp { seq: 0, ts: 0 }), frame.to_vec()));
    }

    /// Defer a frame the client's socket would not take — whole (`sent` = 0) or
    /// from `sent` bytes on (a partial write) — and try to drain it again.
    ///
    /// Returns `false` when the subscriber turned out to be dead. Only called
    /// with an **empty** backlog (the fast path), so the frame is always kept.
    fn defer_frame(
        &mut self,
        stamp: Option<RtpStamp>,
        frame: &[u8],
        sent: usize,
        now: Instant,
        zombie_after: Duration,
    ) -> bool {
        self.frames_deferred = self.frames_deferred.saturating_add(1);
        self.queue_pending_raw(stamp, frame);
        self.pending_sent = sent;
        self.drain_pending(now, zombie_after)
    }

    /// Write as much of the backlog as this client's socket takes **right now**.
    ///
    /// Returns `false` when the subscriber is dead. On backpressure it simply
    /// stops and keeps the rest for the next batch: the rx thread must never
    /// block on one viewer (see [`Subscriber::pending`]).
    fn drain_pending(&mut self, now: Instant, zombie_after: Duration) -> bool {
        let alive = self.drain_pending_inner(now, zombie_after);
        // Draining is the only way a backlog shrinks, so this is where a subscriber
        // goes back to the live ceiling once its hand-over backlog is under it again
        // (which also hands it back to the rx loop's catch-up watchdog).
        self.maybe_end_handover_backlog();
        alive
    }

    /// A hand-over backlog that has fallen back under the live cap is a live
    /// backlog again — see [`HANDOVER_BACKLOG_MAX`].
    fn maybe_end_handover_backlog(&mut self) {
        if self.handover_backlog && self.pending.len() <= PENDING_FRAMES_MAX {
            self.handover_backlog = false;
        }
    }

    /// [`Subscriber::drain_pending`] without the ceiling bookkeeping.
    fn drain_pending_inner(&mut self, now: Instant, zombie_after: Duration) -> bool {
        // The frame is taken **out** of the queue for the duration of the write:
        // `write_frame` needs `&mut self`, so holding a `front()` borrow across
        // the call does not compile. Putting it back on backpressure keeps the
        // head position (and therefore the byte order) exactly as it was.
        while let Some((stamp, bytes)) = self.pending.pop_front() {
            // `pending_sent` can only have been set from a partial write of this
            // very frame; clamping keeps a logic slip from panicking the rx
            // thread (which would kill the channel for every viewer).
            let offset = self.pending_sent.min(bytes.len());
            match self.write_frame(&bytes[offset..], now, zombie_after) {
                WriteOutcome::Written => {
                    // `write_frame` already counted it (both paths share it).
                    self.pending_sent = 0;
                }
                WriteOutcome::Short(n) => {
                    // Still alive, socket filled up mid-frame: resume it exactly
                    // where it stopped, on the next batch.
                    self.pending_sent = offset + n;
                    self.pending.push_front((stamp, bytes));
                    self.pending_stalls = self.pending_stalls.saturating_add(1);
                    return true;
                }
                WriteOutcome::Dropped => {
                    // Still alive, socket full: keep the frame at the head and
                    // stop.
                    self.pending.push_front((stamp, bytes));
                    self.pending_stalls = self.pending_stalls.saturating_add(1);
                    return true;
                }
                WriteOutcome::Dead => return false,
            }
        }
        true
    }
}

struct Channel {
    key: ChannelKey,
    cfg: ChannelCfg,
    /// Live IGMP leave delay (ms), shared with the registry — drain windows
    /// read this at drain-start time, so a runtime update (web console save)
    /// takes effect on the very next viewer leave without a restart.
    leave_delay_ms: Arc<AtomicU64>,
    state: Mutex<ChannelState>,
    state_cond: Condvar,
    stop: AtomicBool,
    /// When this channel was created (diagnostics).
    created_at: std::time::Instant,
    /// Weak back-reference so the rx thread can evict itself from the map.
    registry: Weak<ChannelRegistry>,
}

/// A client being served by an FCC unicast burst, before the multicast join.
///
/// The FCC path deliberately joins the group only **after** the burst, so during
/// those ~2 seconds there is no channel entry at all and the viewer was invisible
/// on /status. This is a diagnostics-only row: no IGMP join, no traffic, just the
/// client and the phase, dropped the moment the multicast takes over.
#[derive(Debug, Clone)]
struct FccPending {
    peer: SocketAddr,
    since: Instant,
    /// 1 = request sent, 2 = burst playing (`ChannelSnapshot.fcc`).
    phase: u8,
}

/// The registry of live channels, shared by all front-server threads.
pub struct ChannelRegistry {
    channels: Mutex<HashMap<ChannelKey, Arc<Channel>>>,
    /// Clients in the FCC unicast phase (see [`FccPending`]).
    fcc_pending: Mutex<HashMap<ChannelKey, FccPending>>,
    /// Per-channel FCC single-flight claim: one operator unicast burst at a
    /// time. HTTP players retry and open parallel connections; without this
    /// every connection fired its own FMT 2 and pulled a duplicate ~1.4x burst
    /// over the same uplink (3 concurrent connections measured 2.6-2.8x
    /// unicast+multicast pull, and rapid reconnects ended in `refused`).
    fcc_claims: Mutex<HashMap<ChannelKey, Instant>>,
    cfg: ChannelCfg,
    /// Live IGMP leave delay (ms), seeded from `cfg.leave_delay` and shared
    /// with every channel. Runtime-updatable (`set_leave_delay_ms`) so the
    /// web console can change the drain window without a restart.
    leave_delay_ms: Arc<AtomicU64>,
    next_sub_id: AtomicU64,
    /// Live subscription count (each costs a TCP fd + 2 pipe fds).
    active_subs: AtomicUsize,
    /// Draining channels shed under channel-cap pressure (diagnostics).
    shed_total: AtomicUsize,
    /// Stale IGMP joins re-issued because no data arrived (diagnostics).
    join_refreshes_total: AtomicU64,
    /// Failed stale-join re-issues (diagnostics).
    join_refresh_failures: AtomicU64,
    /// Orphan channels whose join the rx thread released itself (diagnostics;
    /// see [`RegistrySnapshot::orphans_reaped_total`]).
    orphans_reaped_total: AtomicU64,
    /// Aggregate FCC fast-zap diagnostics (see [`RegistrySnapshot`]).
    fcc_requests_total: AtomicU64,
    fcc_seamless_total: AtomicU64,
    fcc_degraded_total: AtomicU64,
    fcc_refused_total: AtomicU64,
    fcc_aborted_total: AtomicU64,
    fcc_handover_ms_total: AtomicU64,
    fcc_handover_ms_max: AtomicU64,
    /// Live snapshot engine: JPEG cache, decoder concurrency and counters.
    /// Shared with the web API (`/api/diag`, settings page toggle).
    snapshot_hub: Arc<crate::snapshot::SnapshotHub>,
}

/// A client's handle on a channel.
pub struct Subscription {
    /// Read end of this client's private pipe.
    pub rx_pipe_r: OwnedFd,
    channel: Arc<Channel>,
    sub_id: u64,
    done: AtomicBool,
    /// Set for a subscriber that must wait for the FCC rendezvous (see
    /// [`Handover`]); shared with the rx thread.
    handover: Option<Arc<Handover>>,
}

impl Subscription {
    /// Arm the single-viewer direct path once the client's HTTP response
    /// headers are on the wire (see [`Subscriber::direct`]); the rx thread
    /// must not send TS before the 200 response. No-op when the channel
    /// already runs the shared pipe fan-out (e.g. a second viewer attached
    /// while the headers were being written).
    pub fn mark_direct_ready(&self) {
        let mut st = self.channel.state.lock().unwrap();
        if let Some(sub) = st.subscribers.iter_mut().find(|s| s.id == self.sub_id) {
            if sub.direct {
                sub.direct_ready = true;
            }
        }
    }

    /// The FCC handover rendezvous for this subscriber, when it was created by
    /// [`ChannelRegistry::subscribe_direct_hold`].
    pub fn handover(&self) -> Option<Arc<Handover>> {
        self.handover.clone()
    }
}

/// Diagnostics view of one subscribed client.
#[derive(Debug, Clone)]
pub struct SubscriberInfo {
    pub id: u64,
    /// Client peer address (IP:port).
    pub peer: SocketAddr,
    /// Seconds since this client attached.
    pub connected_secs: u64,
    /// Seconds since a frame was last successfully written to this client.
    pub idle_secs: u64,
    /// Frames this client is still owed (its socket would not take them yet).
    /// Rising depth means the client is draining slower than the stream — the
    /// answer to "is the player too slow or is the line losing packets?".
    pub pending_frames: usize,
    /// Frames successfully written to this client since it attached. Sample it
    /// twice to get the client's real drain rate.
    pub frames_sent: u64,
    /// Payload bytes successfully written to this client since it attached —
    /// the **measured** counterpart of `client_kbps` (which is estimated from
    /// the average frame size). This is what the playback traffic ledger reports
    /// as the channel's 上行 TX.
    pub bytes_sent: u64,
    /// Frames dropped for this client (backlog overflow / catch-up cut).
    /// **Every** increment is a visible hole in this client's picture.
    pub pending_drops: u64,
    /// Frames the client's socket would not take when they were due. These are
    /// **deferred, not lost** (they are queued and resumed). Non-zero with
    /// `frames_sent` still advancing is the healthy "the player hiccuped and the
    /// engine absorbed it" case; a frozen `frames_sent` with `pending_frames`
    /// rising means the client stopped reading altogether.
    pub frames_deferred: u64,
    /// Frames the engine genuinely threw away for this client (backlog
    /// overflow / catch-up jump) — the same events as `pending_drops`.
    pub frames_dropped: u64,
    /// What this client actually took over the last diagnostics window
    /// (kbit/s of payload), measured from `frames_sent`. Compare with
    /// [`ChannelSnapshot::stream_kbps`]: a client below the stream rate
    /// **cannot** be served without dropping content.
    pub client_kbps: u32,
    /// `true` when the client took less than 90% of the stream rate in the last
    /// few diagnostics windows — a sustained deficit (link/CPU), not a hiccup.
    pub behind: bool,
    /// Live-edge skips already performed for this client (each one is a short,
    /// I-frame aligned hop that keeps it near live).
    pub live_skips: u64,
    /// Whether the client is in live-edge tracking (it failed to drain a
    /// hand-over backlog at least once).
    pub live_track: bool,
    /// FCC handover state of this client's stream: frames discarded while the
    /// handover was still waiting (or filtered as "older than the burst once
    /// released"), and whether the hold was released.
    pub handover_held_drops: u64,
    pub handover_released: bool,
    pub handover_armed: bool,
}

/// Byte counters of one channel's **FCC unicast burst** (operator fast-start).
///
/// Why atomics and not plain fields in [`ChannelState`]: the burst loop runs in
/// the front server's connection thread while the multicast rx thread already
/// holds the channel state lock per frame, and the 1 s playback-traffic sampler
/// reads this from a third thread. Two `Relaxed` adds per burst datagram are
/// cheap enough to sit in that path; taking the channel lock per datagram would
/// put the zap-time burst in contention with the fan-out of the very same
/// channel.
///
/// `omni_compat::AtomicU64` (not `std::sync::atomic::AtomicU64`) because mipsel
/// has no 64-bit atomics — the same shim every other long counter here uses. On
/// mipsel that shim is a `Mutex<u64>` and its docs steer away from per-packet
/// use; here the scope is deliberately the FCC burst alone (a zap lasts a couple
/// of seconds, while the multicast steady state counts under the channel lock it
/// already holds), where two uncontended locks per datagram cost a few tens of
/// nanoseconds each (~0.02 % CPU at burst rates) — far less than the contention
/// the alternative would add.
///
/// `rx_bytes` counts what the operator's burst sent us (datagram bytes, RTP
/// header included), `tx_bytes` what of it reached the player. Both are
/// cumulative for the channel's lifetime, like `bytes_total`.
#[derive(Debug, Default)]
pub struct FccTraffic {
    rx_bytes: AtomicU64,
    tx_bytes: AtomicU64,
}

impl FccTraffic {
    pub fn add_rx(&self, n: usize) {
        if n > 0 {
            self.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    pub fn add_tx(&self, n: usize) {
        if n > 0 {
            self.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> (u64, u64) {
        (
            self.rx_bytes.load(Ordering::Relaxed),
            self.tx_bytes.load(Ordering::Relaxed),
        )
    }
}

/// Playback-traffic view (T-RX/TX) of one live channel: just the counters the
/// 1 s ledger diffs, without the `/api/diag` payload (subscriber list, strings,
/// per-client rates). Kept separate so the sampler never clones a full
/// diagnostics snapshot once per second.
#[derive(Debug, Clone)]
pub struct ChannelTraffic {
    pub multicast_ip: Ipv4Addr,
    pub port: u16,
    /// Payload bytes received from the multicast since the channel started
    /// (same counter `/api/diag` reports as `bytes_total`).
    pub rx_bytes: u64,
    /// Payload bytes handed to **all** of this channel's clients
    /// (`Subscriber::bytes_sent` summed) — the channel's egress.
    pub tx_bytes: u64,
    /// FCC unicast burst bytes received from the operator (0 without `?fcc=`).
    pub fcc_rx_bytes: u64,
    /// FCC unicast burst bytes delivered to the player.
    pub fcc_tx_bytes: u64,
}

/// Diagnostics view of one active (or draining) multicast channel.
#[derive(Debug, Clone)]
pub struct ChannelSnapshot {
    pub interface: Option<String>,
    pub multicast_ip: Ipv4Addr,
    pub port: u16,
    /// One of "joining" | "active" | "draining" | "dying".
    pub lifecycle: &'static str,
    /// One of [`ChannelMode::as_str`] values.
    pub mode: &'static str,
    pub subscriber_count: usize,
    pub subscribers: Vec<SubscriberInfo>,
    pub packets_total: u64,
    pub bytes_total: u64,
    pub dropped_subs_total: u64,
    /// Seconds since the channel was created.
    pub age_secs: u64,
    // --- unified source-plane fields (T-00): identical shape for every kind
    // of source once unicast producers register here (T-13/T-14) ---
    /// `"multicast"` today; `"udp"` / `"rtsp"` / `"http_ts"` / `"hls"` later.
    pub source_kind: &'static str,
    /// `"live"` today; `"catchup:<start>-<end>"` once catchup sources exist.
    pub position: String,
    /// One of `"starting" | "ok" | "degraded" | "stalled" | "failed" | "ended"`
    /// (see the vocabulary note above `verdict_of`). Diagnostics only.
    pub verdict: &'static str,
    /// Upstream sessions/fetches currently held (multicast: 1 while the IGMP
    /// join's socket is open, else 0).
    pub upstream_sessions: usize,
    /// Seconds since the last forwarded datagram (`None` = nothing forwarded).
    pub last_data_secs_ago: Option<u64>,
    /// Why the channel is in its current state (nullable, best-effort).
    pub last_reason: Option<String>,
    /// Mode re-decisions during the probe window (T-05). Non-zero means the
    /// first datagram did not represent the stream; a growing value is worth
    /// investigating at the source.
    pub mode_switches_total: u64,
    /// Datagrams dropped because they did not look like MPEG-TS / RTP (T-05).
    pub probe_drops_total: u64,
    /// Duplicates / out-of-order RTP datagrams dropped (window-late).
    pub late_drops_total: u64,
    /// Frames delivered out of arrival order by the reorder window (rescued
    /// rather than discarded — the multicast path's answer to network reordering).
    pub reorder_recovered_total: u64,
    /// Gaps wider than the reorder window, declared lost.
    pub reorder_lost_total: u64,
    /// Slots recycled because their occupant belonged to an earlier lap. Stays 0
    /// on a healthy feed; a rising value means the window is being starved.
    pub reorder_recycled_total: u64,
    /// `SO_RCVBUF` the kernel actually granted the multicast socket (bytes).
    /// Compare with `[network] recv_buffer_size`: a much smaller value means the
    /// receive buffer cannot absorb a stall and the kernel will drop packets.
    pub recv_buffer_effective: u64,
    /// FEC media packets fed to the SMPTE 2022-1 decoder (0 when FEC is off).
    pub fec_packets_total: u64,
    /// Media packets recovered by FEC and handed to the reorder window.
    pub fec_recovered_total: u64,
    /// Frames dropped because one client's owed-frame backlog overflowed
    /// (`client too slow to drain`, never the network's fault).
    pub pending_drops_total: u64,
    /// Backpressure events: the client's socket was full when a frame was due.
    pub pending_stalls_total: u64,
    /// Measured payload rate of this channel's stream over the last diagnostics
    /// window (kbit/s). The per-client `client_kbps` is what each viewer takes of
    /// it: `client_kbps < stream_kbps` sustained is a bandwidth/CPU limit on the
    /// client side, which the engine cannot queue away.
    pub stream_kbps: u32,
    /// FCC (fast zapping) phase of this channel:
    /// `"none"` (no `?fcc=`), `"requesting"` (FMT 2 sent), `"unicast"` (the
    /// player is being served the operator's burst), `"multicast"` (switched),
    /// `"refused"` (server would not serve it — plain multicast from the start).
    pub fcc: &'static str,
    /// Bytes the operator's FCC unicast burst delivered to us (cumulative; 0
    /// without `?fcc=` or once the burst ends). Part of the playback RX ledger:
    /// during a zap the picture comes from this unicast feed, not the multicast,
    /// so counting only `bytes_total` would under-report playback RX exactly when
    /// the user is zapping.
    pub fcc_rx_bytes_total: u64,
    /// Bytes of that burst handed to the player (cumulative).
    pub fcc_tx_bytes_total: u64,
}

/// Diagnostics view of the whole registry.
#[derive(Debug, Clone)]
pub struct RegistrySnapshot {
    pub channel_count: usize,
    pub subscription_count: usize,
    pub max_channels: usize,
    pub max_subscriptions: usize,
    /// Draining channels shed under channel-cap pressure.
    pub shed_total: usize,
    /// Stale IGMP joins re-issued because no data arrived.
    pub join_refreshes_total: u64,
    /// Failed stale-join re-issues.
    pub join_refresh_failures: u64,
    /// Orphan channels (Active with zero subscribers) whose join the rx thread
    /// had to release itself — i.e. drains that some path failed to start.
    /// Expected to stay 0; a growing value means a subscriber-removal path is
    /// missing its `Active → Draining` transition.
    pub orphans_reaped_total: u64,
    /// Aggregate FCC fast-zap outcomes since process start (diagnostics):
    /// requests = unicast bursts actually started; seamless = sequence
    /// rendezvous met; degraded = handed over with a residual hole; refused =
    /// operator server refused/failed and the viewer fell back to multicast;
    /// aborted = client left before the burst finished.
    pub fcc_requests_total: u64,
    pub fcc_seamless_total: u64,
    pub fcc_degraded_total: u64,
    pub fcc_refused_total: u64,
    pub fcc_aborted_total: u64,
    /// Hand-over duration (burst start -> final phase) across non-aborted FCC
    /// attempts.
    pub fcc_handover_ms_total: u64,
    pub fcc_handover_ms_max: u64,
    pub channels: Vec<ChannelSnapshot>,
}

impl ChannelRegistry {
    pub fn new(cfg: ChannelCfg) -> Self {
        let leave_delay_ms = Arc::new(AtomicU64::new(cfg.leave_delay.as_millis() as u64));
        let snapshot_hub = crate::snapshot::SnapshotHub::new(cfg.snapshot.clone());
        Self {
            channels: Mutex::new(HashMap::new()),
            fcc_pending: Mutex::new(HashMap::new()),
            fcc_claims: Mutex::new(HashMap::new()),
            cfg,
            leave_delay_ms,
            next_sub_id: AtomicU64::new(1),
            active_subs: AtomicUsize::new(0),
            shed_total: AtomicUsize::new(0),
            join_refreshes_total: AtomicU64::new(0),
            join_refresh_failures: AtomicU64::new(0),
            orphans_reaped_total: AtomicU64::new(0),
            fcc_requests_total: AtomicU64::new(0),
            fcc_seamless_total: AtomicU64::new(0),
            fcc_degraded_total: AtomicU64::new(0),
            fcc_refused_total: AtomicU64::new(0),
            fcc_aborted_total: AtomicU64::new(0),
            fcc_handover_ms_total: AtomicU64::new(0),
            fcc_handover_ms_max: AtomicU64::new(0),
            snapshot_hub,
        }
    }

    /// Runtime-updatable IGMP leave delay (ms): how long a channel's multicast
    /// join is retained after its last viewer leaves (drain window). Live for
    /// every channel — including ones joined before the update — with no
    /// restart (the web console applies this on config save).
    pub fn set_leave_delay_ms(&self, ms: u64) {
        self.leave_delay_ms.store(ms, Ordering::Relaxed);
    }

    /// Current effective IGMP leave delay (ms).
    pub fn leave_delay_ms(&self) -> u64 {
        self.leave_delay_ms.load(Ordering::Relaxed)
    }

    /// The snapshot engine (counters, live switch, JPEG cache).
    pub fn snapshot_hub(&self) -> &Arc<crate::snapshot::SnapshotHub> {
        &self.snapshot_hub
    }

    /// Is the channel-snapshot feature on right now?
    pub fn snapshot_enabled(&self) -> bool {
        self.snapshot_hub.enabled()
    }

    /// Apply the settings page's snapshot master switch **live** (shared with
    /// every channel through [`ChannelCfg::snapshot_enabled`]).
    pub fn set_snapshot_enabled(&self, on: bool) {
        self.cfg.snapshot_enabled.store(on, Ordering::Release);
        self.snapshot_hub.set_enabled(on);
    }

    /// Apply the whole snapshot configuration live (decoder path, arguments,
    /// timeout, cache TTL, concurrency and the switch take effect on the next
    /// snapshot; `gop_cache_kb` sizes channels created afterwards).
    pub fn set_snapshot_cfg(&self, cfg: crate::snapshot::SnapshotCfg) {
        self.cfg
            .snapshot_enabled
            .store(cfg.enabled, Ordering::Release);
        self.snapshot_hub.set_cfg(cfg);
    }

    /// The newest decodable window (PAT/PMT + newest IDR + following frames) of
    /// an **active** channel — snapshot source 1, which costs no extra uplink.
    /// `None` when nobody is watching the group or no IDR was seen yet.
    pub fn snapshot_blob(&self, key: &ChannelKey) -> Option<Vec<u8>> {
        let ch = self.channels.lock().unwrap().get(key).cloned();
        ch.and_then(|c| c.state.lock().unwrap().gop.blob())
    }

    /// Is this group joined **with at least one viewer**? The snapshot path uses
    /// this to prefer waiting for that channel's I-frame cache over pulling a
    /// second copy of the stream.
    pub fn is_active(&self, key: &ChannelKey) -> bool {
        let ch = self.channels.lock().unwrap().get(key).cloned();
        match ch {
            Some(c) => {
                let st = c.state.lock().unwrap();
                st.lifecycle == Lifecycle::Active && !st.subscribers.is_empty()
            }
            None => false,
        }
    }

    /// Snapshot counters for `/api/diag`.
    pub fn snapshot_stats(&self) -> crate::snapshot::SnapshotStats {
        self.snapshot_hub.stats()
    }

    /// The channel's last PAT/PMT as injectable TS packets (empty when unseen).
    pub fn snapshot_psi(&self, key: &ChannelKey) -> Vec<Vec<u8>> {
        let ch = self.channels.lock().unwrap().get(key).cloned();
        ch.map(|c| c.state.lock().unwrap().gop.psi_injection())
            .unwrap_or_default()
    }

    /// Record the FCC phase of a channel for `/status` (diagnostics only; the
    /// front server drives it while handling `/rtp/…?fcc=`):
    /// 1 = requesting, 2 = unicast, 3 = switched to multicast, 4 = refused.
    pub fn set_fcc_phase(&self, key: &ChannelKey, phase: u8) {
        let channel = self.channels.lock().unwrap().get(key).cloned();
        if let Some(ch) = channel {
            ch.state.lock().unwrap().fcc_phase = phase;
        }
    }

    /// A viewer has started an FCC unicast burst (no multicast join yet).
    pub fn mark_fcc_pending(&self, key: &ChannelKey, peer: SocketAddr) {
        self.fcc_pending.lock().unwrap().insert(
            key.clone(),
            FccPending {
                peer,
                since: Instant::now(),
                phase: 1,
            },
        );
    }

    /// The burst is playing (phase 2) or still being requested (phase 1).
    pub fn set_fcc_pending_phase(&self, key: &ChannelKey, phase: u8) {
        if let Some(e) = self.fcc_pending.lock().unwrap().get_mut(key) {
            e.phase = phase;
        }
    }

    /// The multicast took over (or the client left): drop the pending row.
    pub fn clear_fcc_pending(&self, key: &ChannelKey) {
        self.fcc_pending.lock().unwrap().remove(key);
    }

    /// Claim the single FCC fast-zap slot for a channel.
    ///
    /// Returns `true` when this connection owns the burst; `false` when another
    /// connection is already running one for the same multicast group (the
    /// caller then joins the plain multicast instead of firing a duplicate
    /// FMT 2 / pulling a second unicast feed). `ttl` bounds a claim whose owner
    /// never got to release it (crash/abandoned path).
    pub fn try_claim_fcc(&self, key: &ChannelKey, ttl: Duration) -> bool {
        let now = Instant::now();
        let mut claims = self.fcc_claims.lock().unwrap();
        claims.retain(|_, at| now.duration_since(*at) < ttl);
        if claims.contains_key(key) {
            return false;
        }
        claims.insert(key.clone(), now);
        true
    }

    /// Count one FCC unicast burst that actually started (diagnostics).
    pub fn note_fcc_start(&self) {
        self.fcc_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record the final outcome of an FCC attempt (diagnostics).
    ///
    /// Outcomes are mutually exclusive: `aborted` (client left) wins over
    /// `refused` (operator refused / fell back to multicast), then `seamless`
    /// (rendezvous met), else `degraded` (handed over with a residual hole).
    pub fn note_fcc_result(&self, seamless: bool, refused: bool, aborted: bool, elapsed_ms: u64) {
        if aborted {
            self.fcc_aborted_total.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if refused {
            self.fcc_refused_total.fetch_add(1, Ordering::Relaxed);
        } else if seamless {
            self.fcc_seamless_total.fetch_add(1, Ordering::Relaxed);
        } else {
            self.fcc_degraded_total.fetch_add(1, Ordering::Relaxed);
        }
        self.fcc_handover_ms_total
            .fetch_add(elapsed_ms, Ordering::Relaxed);
        self.fcc_handover_ms_max
            .fetch_max(elapsed_ms, Ordering::Relaxed);
    }

    /// Release the FCC claim once the unicast phase is over (handed over,
    /// refused, client gone or join failed) so the next zap may use FCC again.
    pub fn release_fcc_claim(&self, key: &ChannelKey) {
        self.fcc_claims.lock().unwrap().remove(key);
    }

    /// Datagrams forwarded since the channel was created (diagnostics + the FCC
    /// handover: the front server watches this to know when the multicast has
    /// actually started after the join).
    pub fn packets_total(&self, key: &ChannelKey) -> u64 {
        let channel = self.channels.lock().unwrap().get(key).cloned();
        channel
            .map(|ch| ch.state.lock().unwrap().packets_total)
            .unwrap_or(0)
    }

    /// Live channel count (diagnostics).
    pub fn channel_count(&self) -> usize {
        self.channels.lock().unwrap().len()
    }

    /// The FCC burst byte counters of one channel, shared with the front
    /// server's burst loop (see [`FccTraffic`]). `None` once the channel is gone,
    /// which the front thread treats as "nothing to account for".
    ///
    /// Lock order: the channel map is released before the state lock is taken
    /// (same order as [`ChannelRegistry::snapshot`]), so this cannot deadlock
    /// against the rx thread.
    pub fn fcc_traffic(&self, key: &ChannelKey) -> Option<Arc<FccTraffic>> {
        let channel = self.channels.lock().unwrap().get(key).cloned();
        let channel = channel?;
        let fcc = Arc::clone(&channel.state.lock().unwrap().fcc);
        Some(fcc)
    }

    /// Playback-traffic counters of every live channel (see [`ChannelTraffic`]).
    ///
    /// Deliberately narrower than [`ChannelRegistry::snapshot`]: the 1 s ledger
    /// only needs four monotonic byte counters per channel, so it must not clone
    /// every subscriber row (with its peer strings) once per second.
    pub fn traffic_snapshot(&self) -> Vec<ChannelTraffic> {
        let channels: Vec<Arc<Channel>> = {
            let map = self.channels.lock().unwrap();
            map.values().cloned().collect()
        };
        let mut out = Vec::with_capacity(channels.len());
        for ch in channels {
            let st = ch.state.lock().unwrap();
            let (fcc_rx, fcc_tx) = st.fcc.snapshot();
            out.push(ChannelTraffic {
                multicast_ip: ch.key.mcast_ip,
                port: ch.key.port,
                rx_bytes: st.bytes_total,
                tx_bytes: st
                    .subscribers
                    .iter()
                    .fold(0u64, |a, s| a.saturating_add(s.bytes_sent)),
                fcc_rx_bytes: fcc_rx,
                fcc_tx_bytes: fcc_tx,
            });
        }
        out
    }

    /// Live subscription count (diagnostics).
    pub fn subscription_count(&self) -> usize {
        self.active_subs.load(Ordering::Relaxed)
    }

    /// Tear down every live channel bound to the given multicast address
    /// (console “断开” action): subscribers' pipes are closed, so the players
    /// see EOF and the IGMP join is released. Returns the number of groups
    /// kicked.
    pub fn kick_addr(&self, ip: Ipv4Addr, port: u16) -> usize {
        let targets: Vec<Arc<Channel>> = {
            let map = self.channels.lock().unwrap();
            map.iter()
                .filter(|(k, _)| k.mcast_ip == ip && k.port == port)
                .map(|(_, ch)| Arc::clone(ch))
                .collect()
        };
        let n = targets.len();
        for ch in targets {
            channel_finish(&ch, "kicked by console");
        }
        n
    }

    /// Disconnect one specific viewer (`peer`) from the live group identified
    /// by the multicast address. Closes that subscriber's pipe (its client
    /// thread sees EOF and ends the stream) and releases its subscription
    /// slot. Returns whether a subscriber was removed.
    pub fn kick_peer(&self, ip: Ipv4Addr, port: u16, peer: SocketAddr) -> bool {
        let ch = {
            let map = self.channels.lock().unwrap();
            map.iter()
                .find(|(k, _)| k.mcast_ip == ip && k.port == port)
                .map(|(_, c)| Arc::clone(c))
        };
        let Some(ch) = ch else {
            return false;
        };
        let (before, after) = {
            let mut st = ch.state.lock().unwrap();
            let before = st.subscribers.len();
            st.subscribers.retain(|s| s.peer != peer);
            let after = st.subscribers.len();
            // Last viewer left → start the normal drain window.
            if after != before {
                start_drain_if_last_viewer_left(
                    &mut *st,
                    ch.leave_delay_ms.load(Ordering::Relaxed),
                    false,
                );
            }
            (before, after)
        };
        if after != before {
            if let Some(reg) = ch.registry.upgrade() {
                reg.active_subs.fetch_sub(before - after, Ordering::Relaxed);
            }
            return true;
        }
        false
    }

    /// Point-in-time diagnostics snapshot of the whole registry (channels +
    /// counters + caps).
    ///
    /// Locking: the channel map is copied under its own lock, then each
    /// channel's state is read one at a time — the map lock is never held
    /// while taking a channel state lock.
    pub fn snapshot(&self) -> RegistrySnapshot {
        let channels: Vec<Arc<Channel>> = {
            let map = self.channels.lock().unwrap();
            map.values().cloned().collect()
        };
        let now = std::time::Instant::now();
        let channel_count = channels.len();
        let mut snaps = Vec::with_capacity(channel_count);
        for ch in channels {
            let st = ch.state.lock().unwrap();
            let fcc_totals = st.fcc.snapshot();
            let lifecycle = match st.lifecycle {
                Lifecycle::Joining => "joining",
                Lifecycle::Active => "active",
                Lifecycle::Draining => "draining",
                Lifecycle::Dying => "dying",
            };
            snaps.push(ChannelSnapshot {
                interface: ch.key.interface.clone(),
                multicast_ip: ch.key.mcast_ip,
                port: ch.key.port,
                lifecycle,
                mode: st.mode.as_str(),
                subscriber_count: st.subscribers.len(),
                subscribers: st
                    .subscribers
                    .iter()
                    .map(|s| SubscriberInfo {
                        id: s.id,
                        peer: s.peer,
                        connected_secs: now.duration_since(s.attached_at).as_secs(),
                        idle_secs: now.duration_since(s.last_success).as_secs(),
                        pending_frames: s.pending.len(),
                        frames_sent: s.frames_sent,
                        bytes_sent: s.bytes_sent,
                        pending_drops: s.pending_dropped,
                        frames_deferred: s.frames_deferred,
                        frames_dropped: s.frames_dropped,
                        client_kbps: s.client_kbps,
                        behind: s.deficit_windows >= DEFICIT_WINDOWS_TO_WARN,
                        live_skips: s.live_skips,
                        live_track: s.live_track,
                        handover_held_drops: s.hold.as_ref().map(|h| h.held_drops()).unwrap_or(0),
                        handover_released: s.hold.as_ref().map(|h| h.released()).unwrap_or(false),
                        handover_armed: s.hold.as_ref().map(|h| h.armed()).unwrap_or(false),
                    })
                    .collect(),
                packets_total: st.packets_total,
                bytes_total: st.bytes_total,
                dropped_subs_total: st.dropped_subs_total,
                age_secs: now.duration_since(ch.created_at).as_secs(),
                // Unified source-plane fields (T-00). `source_kind` / `position`
                // are constant for the multicast registry; T-11/T-13 will carry
                // the real kind and the catchup position key here.
                source_kind: SOURCE_KIND_MULTICAST,
                position: POSITION_LIVE.to_string(),
                verdict: verdict_of(st.lifecycle, st.last_data_at, now),
                upstream_sessions: upstream_sessions_of(st.lifecycle, st.udp_fd.is_some()),
                last_data_secs_ago: st.last_data_at.map(|at| now.duration_since(at).as_secs()),
                last_reason: st.last_reason.clone(),
                mode_switches_total: st.mode_switches_total,
                probe_drops_total: st.probe_drops_total,
                late_drops_total: st.late_drops_total,
                reorder_recovered_total: st.reorder_recovered_total,
                reorder_lost_total: st.reorder_lost_total,
                reorder_recycled_total: st.reorder_recycled_total,
                recv_buffer_effective: st.recv_buffer_effective,
                fec_packets_total: st.fec_packets_total,
                fec_recovered_total: st.fec_recovered_total,
                pending_drops_total: st.pending_drops_total,
                pending_stalls_total: st.pending_stalls_total,
                stream_kbps: st.stream_kbps,
                fcc: match st.fcc_phase {
                    1 => "requesting",
                    2 => "unicast",
                    3 => "multicast",
                    4 => "refused",
                    _ => "none",
                },
                fcc_rx_bytes_total: fcc_totals.0,
                fcc_tx_bytes_total: fcc_totals.1,
            });
        }
        // FCC unicast phases (no IGMP join yet): append them as diagnostics-only
        // rows so the panel shows the burst from the very first moment instead of
        // popping a row into existence only when the multicast is joined.
        let pending: Vec<(ChannelKey, FccPending)> = {
            let map = self.fcc_pending.lock().unwrap();
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        for (key, p) in pending {
            let already_listed = snaps.iter().any(|s| {
                s.interface == key.interface && s.multicast_ip == key.mcast_ip && s.port == key.port
            });
            if already_listed {
                continue;
            }
            snaps.push(ChannelSnapshot {
                interface: key.interface.clone(),
                multicast_ip: key.mcast_ip,
                port: key.port,
                lifecycle: "fcc",
                mode: "unknown",
                subscriber_count: 1,
                subscribers: vec![SubscriberInfo {
                    id: 0,
                    peer: p.peer,
                    connected_secs: now.duration_since(p.since).as_secs(),
                    idle_secs: 0,
                    pending_frames: 0,
                    frames_sent: 0,
                    bytes_sent: 0,
                    pending_drops: 0,
                    frames_deferred: 0,
                    frames_dropped: 0,
                    client_kbps: 0,
                    behind: false,
                    live_skips: 0,
                    live_track: false,
                    handover_held_drops: 0,
                    handover_released: false,
                    handover_armed: false,
                }],
                packets_total: 0,
                bytes_total: 0,
                dropped_subs_total: 0,
                age_secs: now.duration_since(p.since).as_secs(),
                source_kind: SOURCE_KIND_MULTICAST,
                position: POSITION_LIVE.to_string(),
                verdict: "starting",
                upstream_sessions: 0,
                last_data_secs_ago: None,
                last_reason: Some(if p.phase >= 2 {
                    "FCC 单播快刷中（尚未 join 组播）".to_string()
                } else {
                    "FCC 请求中（尚未 join 组播）".to_string()
                }),
                mode_switches_total: 0,
                probe_drops_total: 0,
                late_drops_total: 0,
                reorder_recovered_total: 0,
                reorder_lost_total: 0,
                reorder_recycled_total: 0,
                recv_buffer_effective: 0,
                fec_packets_total: 0,
                fec_recovered_total: 0,
                pending_drops_total: 0,
                pending_stalls_total: 0,
                stream_kbps: 0,
                fcc: if p.phase >= 2 {
                    "unicast"
                } else {
                    "requesting"
                },
                // No channel object yet (this row exists precisely because the
                // multicast join has not happened), so there is nothing to read
                // the burst counters from; the real row takes over once joined.
                fcc_rx_bytes_total: 0,
                fcc_tx_bytes_total: 0,
            });
        }
        RegistrySnapshot {
            channel_count,
            subscription_count: self.active_subs.load(Ordering::Relaxed),
            max_channels: self.cfg.max_channels,
            max_subscriptions: self.cfg.max_subscriptions,
            shed_total: self.shed_total.load(Ordering::Relaxed),
            join_refreshes_total: self.join_refreshes_total.load(Ordering::Relaxed),
            join_refresh_failures: self.join_refresh_failures.load(Ordering::Relaxed),
            orphans_reaped_total: self.orphans_reaped_total.load(Ordering::Relaxed),
            fcc_requests_total: self.fcc_requests_total.load(Ordering::Relaxed),
            fcc_seamless_total: self.fcc_seamless_total.load(Ordering::Relaxed),
            fcc_degraded_total: self.fcc_degraded_total.load(Ordering::Relaxed),
            fcc_refused_total: self.fcc_refused_total.load(Ordering::Relaxed),
            fcc_aborted_total: self.fcc_aborted_total.load(Ordering::Relaxed),
            fcc_handover_ms_total: self.fcc_handover_ms_total.load(Ordering::Relaxed),
            fcc_handover_ms_max: self.fcc_handover_ms_max.load(Ordering::Relaxed),
            channels: snaps,
        }
    }

    /// Subscribe a TCP client to a channel, joining the group on first use.
    /// Takes `&Arc<Self>` so channels can hold a `Weak<ChannelRegistry>` back
    /// reference for self-eviction (breaks the Arc cycle registry→channel→rx).
    /// `peer` identifies the connected client for diagnostics.
    pub fn subscribe(
        self: &Arc<Self>,
        key: &ChannelKey,
        peer: SocketAddr,
    ) -> io::Result<Subscription> {
        self.subscribe_impl(key, peer, None, None, None)
    }

    /// Like [`subscribe`], but the caller hands over a duplicated copy of its
    /// TCP socket so a sole viewer can receive frames straight from the rx
    /// thread (single-viewer fast path). The fd is closed when the subscriber
    /// attaches to a busy channel, on failure, or when the channel drops.
    /// Call [`Subscription::mark_direct_ready`] once the HTTP response headers
    /// are on the wire to arm the direct path. `direct_progress` lets the
    /// caller's stream guard observe bytes accepted by that direct socket.
    pub fn subscribe_direct(
        self: &Arc<Self>,
        key: &ChannelKey,
        peer: SocketAddr,
        direct_fd: OwnedFd,
        direct_progress: Option<Arc<AtomicU64>>,
    ) -> io::Result<Subscription> {
        self.subscribe_impl(key, peer, Some(direct_fd), None, direct_progress)
    }

    /// Subscribe **before** an FCC burst plays, joining the group early so the
    /// rendezvous has live sequence numbers to compare against, while holding
    /// every multicast frame back until the burst has caught up with it (see
    /// [`Handover`]). Without the early join the switch can only happen after
    /// the burst and therefore skips the join latency worth of content.
    pub fn subscribe_direct_hold(
        self: &Arc<Self>,
        key: &ChannelKey,
        peer: SocketAddr,
        direct_fd: Option<OwnedFd>,
        live_jump: bool,
        direct_progress: Option<Arc<AtomicU64>>,
    ) -> io::Result<Subscription> {
        self.subscribe_impl(
            key,
            peer,
            direct_fd,
            Some(Handover::with_policy(live_jump, true)),
            direct_progress,
        )
    }

    fn subscribe_impl(
        self: &Arc<Self>,
        key: &ChannelKey,
        peer: SocketAddr,
        offered_direct_fd: Option<OwnedFd>,
        hold: Option<Arc<Handover>>,
        direct_progress: Option<Arc<AtomicU64>>,
    ) -> io::Result<Subscription> {
        // Admission control: refuse new subscriptions when at capacity so a
        // player scanning many channels cannot exhaust the process fd limit
        // (which previously caused accept()/join() EMFILE storms).
        let max_subs = self.cfg.max_subscriptions;
        let max_chans = self.cfg.max_channels;

        // The joiner (the thread that inserted the fresh Arc) performs the
        // IGMP join itself; concurrent subscribers wait for it to finish.
        loop {
            // Admission control lives at the top of every iteration so a
            // would-be joiner fails fast *before* burning an IGMP join, and
            // no half-created channel is left behind.
            if self.active_subs.load(Ordering::Relaxed) >= max_subs {
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "too many active subscriptions",
                ));
            }

            let (channel, created) = {
                let map = self.channels.lock().unwrap();
                let existing = map.get(key).cloned();
                match existing {
                    Some(ch) => (ch, false),
                    None => {
                        // New channel needed — enforce channel cap.
                        if map.len() >= max_chans {
                            drop(map);
                            // Prefer shedding an idle *draining* channel (zero
                            // subscribers, only waiting out leave_delay) over
                            // refusing the new viewer: a live zap matters more
                            // than preserving a re-zap cache, and drain windows
                            // are the only removable load under a scan storm.
                            // If nothing can be shed, wait briefly for a slot —
                            // a map full of genuinely-watched channels clears
                            // within seconds as viewers leave / drains elapse.
                            let wait_deadline = Instant::now() + CHANNEL_SLOT_WAIT;
                            loop {
                                if self.shed_one_draining() {
                                    break; // a drain freed a slot
                                }
                                if Instant::now() >= wait_deadline {
                                    return Err(io::Error::new(
                                        io::ErrorKind::AddrNotAvailable,
                                        "too many active channels",
                                    ));
                                }
                                std::thread::sleep(CHANNEL_SLOT_POLL);
                            }
                            continue; // re-resolve (map entry may have changed)
                        }
                        drop(map);
                        let mut map = self.channels.lock().unwrap();
                        // Re-check under lock (another thread may have won).
                        if let Some(ch) = map.get(key) {
                            (Arc::clone(ch), false)
                        } else {
                            let weak = Arc::downgrade(self);
                            let ch = Arc::new(Channel::new(
                                key.clone(),
                                self.cfg.clone(),
                                Arc::clone(&self.leave_delay_ms),
                                weak,
                            ));
                            map.insert(key.clone(), Arc::clone(&ch));
                            (ch, true)
                        }
                    }
                }
            };

            if created {
                if let Err(e) = self.join_channel(&channel) {
                    // Mark dying + wake any waiters, then evict our own entry.
                    {
                        let mut st = channel.state.lock().unwrap();
                        st.lifecycle = Lifecycle::Dying;
                        channel.state_cond.notify_all();
                    }
                    self.evict_if_present(&channel);
                    return Err(e);
                }
            } else {
                // Wait until the joiner finished (Active) or the entry died.
                self.wait_active(&channel);
                // A concurrent teardown may have evicted it between our map
                // lookup and here — loop and re-resolve.
                if channel.is_dying() {
                    continue;
                }
            }

            // Attach this subscriber under the state lock.
            let sub_id = self.next_sub_id.fetch_add(1, Ordering::Relaxed);

            // Enforce the subscription cap.
            let subs = self.active_subs.fetch_add(1, Ordering::Relaxed);
            if subs >= max_subs {
                self.active_subs.fetch_sub(1, Ordering::Relaxed);
                return Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "too many active subscriptions",
                ));
            }

            // Create the pipe *before* taking the state lock (pipe() is a
            // blocking syscall; holding the lock across it would stall the
            // whole channel). On failure we must not leave an orphaned
            // 0-subscriber channel behind.
            let (rx_pipe_r, pipe_w) = match new_pipe() {
                Ok(p) => p,
                Err(e) => {
                    // Roll back the subscription counter we reserved.
                    self.active_subs.fetch_sub(1, Ordering::Relaxed);
                    // If nobody else subscribed while we were joining, tear
                    // the channel down so it does not linger in the map.
                    let empty = {
                        let st = channel.state.lock().unwrap();
                        st.subscribers.is_empty()
                    };
                    if empty {
                        channel_finish(&channel, "pipe allocation failed");
                    }
                    return Err(e);
                }
            };

            let mut st = channel.state.lock().unwrap();
            // Another teardown could have raced us; re-check (drop the fresh
            // pipe so it does not leak, then retry the whole subscribe).
            if st.lifecycle == Lifecycle::Dying {
                drop(st);
                drop(rx_pipe_r);
                drop(pipe_w);
                // Roll back the subscription counter we reserved.
                self.active_subs.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            // A second (or later) viewer forces the shared pipe fan-out: any
            // existing direct subscriber is demoted (its dup'd socket closes)
            // and the rx thread resumes writing its pipe, which the parked
            // splice thread picks up on the next frame.
            let was_empty = st.subscribers.is_empty();
            if !was_empty {
                for s in st.subscribers.iter_mut() {
                    if s.direct {
                        s.direct = false;
                        s.direct_fd = None; // close the dup → pipe fan-out
                        info!(
                            "subscriber #{} of {}:{} demoted to pipe fan-out",
                            s.id, key.mcast_ip, key.port
                        );
                    }
                }
            }
            // The direct path is granted only to the sole viewer of an empty
            // channel; otherwise the offered fd (if any) is dropped here.
            let (direct, direct_fd) = if was_empty {
                match offered_direct_fd {
                    Some(fd) => (true, Some(fd)),
                    None => (false, None),
                }
            } else {
                (false, None)
            };
            st.subscribers.push(Subscriber {
                id: sub_id,
                pipe_w,
                dead: false,
                peer,
                last_success: std::time::Instant::now(),
                attached_at: std::time::Instant::now(),
                direct,
                direct_fd,
                direct_progress,
                direct_ready: false,
                hold: hold.clone(),
                hold_queue: VecDeque::new(),
                pending: VecDeque::new(),
                pending_sent: 0,
                ts_shift: 0,
                continuity: None,
                handover_backlog: false,
                pending_dropped: 0,
                pending_stalls: 0,
                pending_since: None,
                pending_peak: 0,
                frames_sent: 0,
                bytes_sent: 0,
                frames_deferred: 0,
                frames_dropped: 0,
                live_track: false,
                await_restart: None,
                reanchor_probe: VecDeque::new(),
                last_skip_at: None,
                live_skips: 0,
                win_prev_frames_sent: 0,
                client_fps: 0,
                client_kbps: 0,
                deficit_windows: 0,
                grace_prev_frames_sent: 0,
                slow_windows: 0,
            });
            if direct {
                info!(
                    "subscriber #{} of {}:{} armed direct (sole viewer)",
                    sub_id, key.mcast_ip, key.port
                );
            }
            // A subscriber joining during Draining cancels the drain.
            if st.lifecycle == Lifecycle::Draining {
                st.lifecycle = Lifecycle::Active;
                st.drain_until = None;
            }
            drop(st);
            self.state_cond_notify(&channel);

            debug!(
                "subscribed #{} to {}:{} (iface {:?})",
                sub_id, key.mcast_ip, key.port, key.interface
            );
            crate::live_rev::bump();
            return Ok(Subscription {
                rx_pipe_r,
                channel,
                sub_id,
                done: AtomicBool::new(false),
                handover: hold,
            });
        }
    }

    /// Run the IGMP join for a freshly created channel and start its rx
    /// thread. The channel is not flipped to Active until the rx thread is
    /// successfully spawned; a spawn failure tears the channel down so
    /// concurrent waiters can never attach to a thread-less zombie.
    fn join_channel(&self, channel: &Arc<Channel>) -> io::Result<()> {
        let (fd, recv_effective) = join_multicast_raw(
            channel.key.mcast_ip,
            channel.key.port,
            self.cfg.multicast_interface.clone(),
            self.cfg.recv_buffer_size,
            self.cfg.multicast_ttl,
        )
        .map_err(|e| {
            warn!(
                "IGMP join {}:{} failed: {}",
                channel.key.mcast_ip, channel.key.port, e
            );
            e
        })?;

        // Store the fd (still Joining). Waiters only proceed after Active.
        {
            let mut st = channel.state.lock().unwrap();
            st.udp_fd = Some(fd);
            // Publish what the kernel actually granted: the field cannot tell a
            // working 16 MB buffer from a silently clamped 0.34 MB any other way
            // (see `iface::set_socket_buffer`).
            st.recv_buffer_effective = recv_effective;
        }

        // Spawn the rx thread first. Dropping the JoinHandle detaches it —
        // the thread lives until it tears the channel down on its own.
        let ch = Arc::clone(channel);
        let spawn_result = std::thread::Builder::new()
            .name(format!("chan-rx-{}", channel.key.port))
            .spawn(move || channel_rx_loop(&ch));
        let handle = match spawn_result {
            Ok(h) => h,
            Err(e) => {
                // Spawn failed: full teardown so nothing is left behind.
                {
                    let mut st = channel.state.lock().unwrap();
                    st.lifecycle = Lifecycle::Dying;
                    st.udp_fd.take(); // close → IGMP leave
                    channel.state_cond.notify_all();
                }
                self.evict_if_present(channel);
                return Err(io::Error::other(e.to_string()));
            }
        };
        drop(handle);

        // Now safe to flip Active and wake the waiters.
        {
            let mut st = channel.state.lock().unwrap();
            if st.lifecycle == Lifecycle::Joining {
                st.lifecycle = Lifecycle::Active;
                st.drain_until = None;
            }
        }
        channel.state_cond.notify_all();

        info!(
            "channel {}:{} active (join OK)",
            channel.key.mcast_ip, channel.key.port
        );
        Ok(())
    }

    /// Block until `channel` leaves Joining (either Active or Dying).
    fn wait_active(&self, channel: &Arc<Channel>) {
        let mut st = channel.state.lock().unwrap();
        while st.lifecycle == Lifecycle::Joining {
            st = channel.state_cond.wait(st).unwrap();
        }
    }

    fn state_cond_notify(&self, channel: &Arc<Channel>) {
        channel.state_cond.notify_all();
    }

    /// Remove `channel` from the map if it is still the current entry.
    fn evict_if_present(&self, channel: &Arc<Channel>) {
        let mut map = self.channels.lock().unwrap();
        if let Some(existing) = map.get(&channel.key) {
            if Arc::ptr_eq(existing, channel) {
                map.remove(&channel.key);
                crate::live_rev::bump();
                info!(
                    "channel {}:{} evicted",
                    channel.key.mcast_ip, channel.key.port
                );
            }
        }
    }

    /// Under channel-cap pressure, evict one *draining* channel — zero
    /// subscribers, merely waiting out `leave_delay` to serve a fast re-zap —
    /// to make room for a new viewer. Returns `true` when a channel was shed.
    ///
    /// Lock order: candidate state locks are taken one at a time without the
    /// map lock (a snapshot is copied first), and `evict_if_present` takes
    /// the map lock after the state lock is released — no path in this file
    /// acquires them in the opposite order.
    fn shed_one_draining(&self) -> bool {
        let candidates: Vec<Arc<Channel>> = {
            let map = self.channels.lock().unwrap();
            map.values().cloned().collect()
        };
        for ch in candidates {
            {
                let mut st = ch.state.lock().unwrap();
                if st.lifecycle != Lifecycle::Draining {
                    continue; // someone re-attached or it is already dying
                }
                st.lifecycle = Lifecycle::Dying;
            }
            ch.state_cond.notify_all();
            self.evict_if_present(&ch);
            self.shed_total.fetch_add(1, Ordering::Relaxed);
            info!(
                "channel {}:{} drain shed under load (channel cap)",
                ch.key.mcast_ip, ch.key.port
            );
            return true;
        }
        false
    }
}

/// Full teardown + eviction from the registry map. `state` must already be
/// set to `Dying` (subscribers cleared) by the caller; the registry lookup is
/// done under its own lock (no lock ordering issue: state is released before
/// this is called).
fn evict_and_finish(channel: &Arc<Channel>, reason: &str) {
    channel.stop.store(true, Ordering::Relaxed);
    // Wake any subscribe() that is blocked waiting on a dying channel so it
    // re-resolves instead of hanging.
    channel.state_cond.notify_all();

    debug!(
        "channel {}:{} finishing: {}",
        channel.key.mcast_ip, channel.key.port, reason
    );

    if let Some(reg) = channel.registry.upgrade() {
        reg.evict_if_present(channel);
    }
}

/// The single place that turns "this channel has no viewers left" into the
/// `Active → Draining` transition. Caller holds the state lock; returns `true`
/// when a drain window was started.
///
/// Two paths remove subscribers on their own: `Channel::remove_subscriber`
/// (a `Subscription` drop — the TCP session ending — and `kick_peer`) and the
/// rx thread's slow/dead-subscriber reaper in `channel_rx_loop_inner`. The
/// reaper once removed the entry and decremented the counters *without*
/// starting the drain, so a channel whose last subscriber was reaped there
/// stayed `Active` with zero subscribers forever: the UDP fd stayed open (the
/// kernel never sent IGMP leave), the rx thread kept polling, and the entry was
/// immune to channel-cap shedding (`shed_one_draining` only sheds `Draining`
/// channels) — so the stale join survived until a process restart. In the
/// field that showed up as "换台后旧频道断不开" (observed once per ~26 zaps, and
/// the leaked join held on for 3m42s until the next restart).
///
/// `probe` marks a connection that lived < `PROBE_VIEW_LIFETIME` (channel-list
/// probe / wall tile): it only gets the short `PROBE_DRAIN` window so a
/// scanning player cannot pile up hundreds of concurrent IGMP joins, which
/// collides with the ONT's concurrent-multicast limit.
fn start_drain_if_last_viewer_left(
    st: &mut ChannelState,
    leave_delay_ms: u64,
    probe: bool,
) -> bool {
    if !st.subscribers.is_empty() || st.lifecycle != Lifecycle::Active {
        return false;
    }
    st.lifecycle = Lifecycle::Draining;
    // Diagnostic reason for the source-plane snapshot (`last_reason`).
    st.last_reason = Some(if probe {
        "probe left (short drain)".to_string()
    } else {
        "last viewer left".to_string()
    });
    // Read the live knob at drain-start so a runtime change (web console save)
    // applies to the very next viewer leave.
    st.drain_until = Some(
        Instant::now()
            + if probe {
                PROBE_DRAIN
            } else {
                Duration::from_millis(leave_delay_ms)
            },
    );
    true
}

/// Called by the rx thread when a fatal error occurs (poll/recv). Unlike the
/// drain path, this one does its own full state teardown.
fn channel_finish(channel: &Arc<Channel>, reason: &str) {
    let reaped = {
        let mut st = channel.state.lock().unwrap();
        if st.lifecycle == Lifecycle::Dying {
            return; // already tearing down
        }
        st.lifecycle = Lifecycle::Dying;
        // Closing every subscriber write end makes their pipe reads return 0.
        let n = st.subscribers.len();
        st.subscribers.clear();
        st.udp_fd.take(); // drop → close → IGMP leave
        n
    };
    // Their Subscription drops will run remove_subscriber (idempotent no-op)
    // once the pipes hit EOF — but we already cleared them, so release the
    // global subscription counter here.
    if reaped > 0 {
        if let Some(reg) = channel.registry.upgrade() {
            reg.active_subs.fetch_sub(reaped, Ordering::Relaxed);
        }
    }
    evict_and_finish(channel, reason);
}

/// Panic-safe wrapper for the rx loop. If the loop body ever panics (future
/// bug), we still tear the channel down so subscribers are not left attached
/// to a dead channel with pipes that never close.
fn channel_rx_loop(channel: &Arc<Channel>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        channel_rx_loop_inner(channel);
    }));
    if result.is_err() {
        warn!(
            "channel {}:{} rx thread panicked; tearing down",
            channel.key.mcast_ip, channel.key.port
        );
        // channel_finish is idempotent against Dying.
        channel_finish(channel, "rx panic");
    }
}

/// Poll the UDP socket and fan datagrams out to all subscribers.
fn channel_rx_loop_inner(channel: &Arc<Channel>) {
    let key = channel.key.clone();
    // Take ownership of the UDP fd. If a concurrent teardown (channel_finish
    // from a pipe-failure path) already removed it, exit gracefully instead
    // of panicking on a missing fd.
    let mut udp_fd = {
        let mut st = channel.state.lock().unwrap();
        match st.udp_fd.take() {
            Some(fd) => fd,
            None => {
                info!(
                    "channel {}:{} rx thread skipped (no udp fd)",
                    key.mcast_ip, key.port
                );
                return;
            }
        }
    };
    let mut udp_raw = udp_fd.as_raw_fd();

    // Optional SMPTE 2022-1 FEC side channel (`[qos] fec_enabled`): join the
    // column/row FEC ports of the same multicast group and feed media + FEC
    // packets to the qos_engine matrix decoder. Recovered media packets are
    // pushed back into the reorder window below.
    let fec_cfg = channel.cfg.qos_fec.clone();
    let mut fec_col_fd: Option<OwnedFd> = None;
    let mut fec_row_fd: Option<OwnedFd> = None;
    let mut fec = fec_cfg
        .as_ref()
        .map(|c| omni_qos_engine::fec::FecMatrixDecoder::new(c.rows, c.cols));
    if let Some(c) = fec_cfg.as_ref() {
        match join_multicast_raw(
            key.mcast_ip,
            c.primary_port,
            channel.cfg.multicast_interface.clone(),
            channel.cfg.recv_buffer_size,
            channel.cfg.multicast_ttl,
        ) {
            Ok((fd, _)) => fec_col_fd = Some(fd),
            Err(e) => warn!(
                "channel {}:{} FEC column port {} join failed: {}",
                key.mcast_ip, key.port, c.primary_port, e
            ),
        }
        match join_multicast_raw(
            key.mcast_ip,
            c.secondary_port,
            channel.cfg.multicast_interface.clone(),
            channel.cfg.recv_buffer_size,
            channel.cfg.multicast_ttl,
        ) {
            Ok((fd, _)) => fec_row_fd = Some(fd),
            Err(e) => warn!(
                "channel {}:{} FEC row port {} join failed: {}",
                key.mcast_ip, key.port, c.secondary_port, e
            ),
        }
        if fec_col_fd.is_none() && fec_row_fd.is_none() {
            fec = None;
        } else {
            info!(
                "channel {}:{} FEC enabled (column {}, row {}, matrix {}x{})",
                key.mcast_ip, key.port, c.primary_port, c.secondary_port, c.rows, c.cols
            );
        }
    }
    let mut fec_packets: u64 = 0;
    let mut fec_recovered: u64 = 0;
    let mut fec_pending: Vec<(u16, Bytes)> = Vec::new();

    // Batch receive structures. recvmmsg() fills up to RX_BATCH queued
    // datagrams per syscall, so one poll + one recvmmsg per wake replaces the
    // former poll + recvfrom per datagram — the dominant syscall cost while
    // several channels stream at once. Datagrams land in fixed 4 KiB slots
    // carved from one flat buffer: TS/RTP-over-UDP frames are <= MTU, so a
    // larger datagram (never seen on TS/RTP multicast) is flagged MSG_TRUNC
    // and dropped rather than corrupting the stream.
    const RX_BATCH: usize = 32;
    const RX_SLOT_LEN: usize = 4096;
    let mut batch_buf = vec![0u8; RX_BATCH * RX_SLOT_LEN];
    let mut iovs: Vec<libc::iovec> = Vec::with_capacity(RX_BATCH);
    let mut msgv: Vec<libc::mmsghdr> = Vec::with_capacity(RX_BATCH);
    for i in 0..RX_BATCH {
        let base = unsafe { batch_buf.as_mut_ptr().add(i * RX_SLOT_LEN) as *mut libc::c_void };
        iovs.push(libc::iovec {
            iov_base: base,
            iov_len: RX_SLOT_LEN,
        });
        msgv.push(unsafe { std::mem::zeroed() });
    }
    let mut mode = ChannelMode::Unknown;
    // Mode-probe bookkeeping (T-05): while `probe_left > 0` contradicting
    // datagrams can still re-decide the mode; after that it is frozen.
    let strict_ts_probe = channel.cfg.strict_ts_probe;
    let mut probe_left: u32 = if strict_ts_probe {
        MODE_PROBE_DATAGRAMS
    } else {
        0
    };
    let mut probe_votes: u32 = 0;
    // Diagnostics accumulated locally, folded into the channel state under the
    // existing per-datagram lock (no extra lock, no extra allocation).
    let mut mode_switches: u64 = 0;
    let mut probe_drops: u64 = 0;
    // Reorder window for the multicast RTP path (see [ReorderWindow]): the
    // late-drop policy now lives there, so out-of-order frames are reordered
    // instead of discarded.
    let mut reorder = ReorderWindow::new();
    // Frames delivered out of arrival order (the reorder win, for /status).
    let mut reorder_recovered: u64 = 0;
    // Datagrams dropped for being duplicates / out of order.
    let mut late_drops: u64 = 0;
    // Frames dropped because a client's owed-frame backlog overflowed.
    let mut pending_dropped_batch: u64 = 0;
    // Times a backlog drain had to wait for the client (backpressure events).
    let mut pending_stalls_batch: u64 = 0;
    // Stale-join refresh bookkeeping (see JOIN_REFRESH_INTERVAL above).
    let mut refresh_attempts: u32 = 0;
    let mut refresh_deadline = Instant::now() + JOIN_REFRESH_INTERVAL;
    // Our own IGMP reports (see IGMP_REPORT_INTERVAL): fire one straight away so
    // the switch has seen us before the first query, then keep the cadence.
    let mut igmp_report_deadline = Instant::now();
    let mut igmp_report_failed = false;
    let mut igmp_report_logged = false;
    // Loss-window diagnostics (see [`DIAG_INTERVAL`]).
    let mut diag_deadline = Instant::now() + DIAG_INTERVAL;
    let mut diag_recv: u64 = 0;
    let mut diag_sent: u64 = 0;
    let mut diag_backpressure: u64 = 0;
    let mut diag_pending_drops: u64 = 0;
    let mut diag_lost: u64 = 0;
    let mut diag_recycled: u64 = 0;
    // Last diagnostics sample of the channel's own counters: the delta over a
    // window is the *measured* stream rate (frames and payload bytes), which the
    // per-client verdict compares against what that client actually takes.
    let mut win_prev_packets: u64 = 0;
    let mut win_prev_bytes: u64 = 0;
    // Orphan-guard bookkeeping: when this channel was last observed `Active`
    // with zero subscribers (see the lifecycle check below). Re-armed as soon
    // as the channel is seen Active with viewers again.
    let mut empty_since: Option<Instant> = None;

    loop {
        if channel.stop.load(Ordering::Relaxed) {
            break;
        }

        // Poll cadence tracks the live leave delay (min 1 ms, capped at 250 ms)
        // so drain deadlines are honored promptly even after a runtime change.
        let tick_ms = 250.min(channel.leave_delay_ms.load(Ordering::Relaxed).max(1)) as libc::c_int;

        // Poll the UDP socket (plus the optional FEC ports) with a short tick so
        // lifecycle changes are seen.
        let mut fds = [
            libc::pollfd {
                fd: udp_raw,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
        ];
        let mut nfds = 1usize;
        if let Some(fd) = fec_col_fd.as_ref() {
            fds[nfds] = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        if let Some(fd) = fec_row_fd.as_ref() {
            fds[nfds] = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
        }
        let r = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, tick_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            warn!("channel {}:{} poll error: {}", key.mcast_ip, key.port, e);
            channel_finish(channel, "poll error");
            break;
        }

        // Observe lifecycle: enforce the drain deadline. Teardown is atomic
        // under the state lock so a concurrent subscribe() (which flips
        // Draining → Active) cannot be torn down right after it attaches.
        {
            let mut st = channel.state.lock().unwrap();
            match st.lifecycle {
                Lifecycle::Draining => {
                    // drain_until is the absolute release deadline (probe
                    // connections get 1 s, real viewers the full leave_delay).
                    let expired = st.drain_until.map(|t| Instant::now() >= t).unwrap_or(true);
                    if expired {
                        st.lifecycle = Lifecycle::Dying;
                        st.subscribers.clear(); // close write ends → EOF
                        drop(st);
                        channel.state_cond.notify_all();
                        evict_and_finish(channel, "drain elapsed");
                        return;
                    }
                }
                Lifecycle::Dying => {
                    drop(st);
                    return;
                }
                Lifecycle::Active => {
                    // Orphan guard (safety net): `Active` with zero subscribers
                    // is an invalid state — no path may leave a joined channel
                    // without a viewer. The root-cause fix is that every
                    // subscriber-removal path starts the drain window via
                    // `start_drain_if_last_viewer_left`; this re-check releases
                    // the join anyway should some future/unknown path (or the
                    // reap path's own bookkeeping) ever miss it. Starting a
                    // *drain* (not a teardown) is race-free: a subscribing
                    // thread that attaches in the meantime flips Draining back
                    // to Active under this same lock.
                    if st.subscribers.is_empty() {
                        let leaked = match empty_since {
                            None => {
                                empty_since = Some(Instant::now());
                                false
                            }
                            Some(t) => t.elapsed() >= ORPHAN_GRACE,
                        };
                        if leaked {
                            st.lifecycle = Lifecycle::Draining;
                            st.drain_until = Some(Instant::now() + PROBE_DRAIN);
                            if let Some(reg) = channel.registry.upgrade() {
                                reg.orphans_reaped_total.fetch_add(1, Ordering::Relaxed);
                            }
                            drop(st);
                            channel.state_cond.notify_all();
                            warn!(
                                "channel {}:{} orphaned (active with 0 subscribers, no drain started); releasing join",
                                key.mcast_ip, key.port
                            );
                        }
                    } else {
                        empty_since = None;
                    }
                }
                Lifecycle::Joining => empty_since = None,
            }
        }

        // Re-announce the group ourselves (see IGMP_REPORT_INTERVAL). Done before
        // the "no data" branch so a group that a switch pruned is refreshed even
        // while the socket is delivering nothing.
        if Instant::now() >= igmp_report_deadline {
            igmp_report_deadline = Instant::now() + IGMP_REPORT_INTERVAL;
            match crate::igmp::send_membership_report(
                key.mcast_ip,
                channel.cfg.multicast_interface.as_deref(),
            ) {
                Ok(()) => {
                    if !igmp_report_logged {
                        igmp_report_logged = true;
                        info!(
                            "channel {}:{} sending our own IGMPv2 reports every {} s (egress {}) — \
                             a switch that prunes the group quickly only refreshes on reports it sees",
                            key.mcast_ip,
                            key.port,
                            IGMP_REPORT_INTERVAL.as_secs(),
                            channel
                                .cfg
                                .multicast_interface
                                .as_deref()
                                .unwrap_or("default route")
                        );
                    }
                }
                Err(e) => {
                    if !igmp_report_failed {
                        igmp_report_failed = true;
                        warn!(
                            "channel {}:{} cannot send our own IGMP reports ({}); relying on the \
                             kernel's membership — if this network prunes groups after a few seconds, \
                             run the engine as root so it can use a raw IGMP socket",
                            key.mcast_ip, key.port, e
                        );
                    }
                }
            }
        }

        if r == 0 {
            // No data this tick. A joined channel that still has not produced
            // a single datagram usually means the modem/switch dropped our
            // IGMP report. Re-issue the join (fresh socket + membership) so
            // the group starts flowing — a fresh join of a stuck group was
            // observed to deliver within ~200 ms vs. 45 s+ for the stale one.
            if mode == ChannelMode::Unknown
                && refresh_attempts < MAX_JOIN_REFRESHES
                && Instant::now() >= refresh_deadline
                && channel_has_waiting_subscriber(channel)
                && channel_count_within_refresh_limit(channel)
            {
                refresh_attempts += 1;
                refresh_deadline = Instant::now() + JOIN_REFRESH_INTERVAL;
                match join_multicast_raw(
                    key.mcast_ip,
                    key.port,
                    channel.cfg.multicast_interface.clone(),
                    channel.cfg.recv_buffer_size,
                    channel.cfg.multicast_ttl,
                ) {
                    Ok((new_fd, recv_effective)) => {
                        if let Some(reg) = channel.registry.upgrade() {
                            reg.join_refreshes_total.fetch_add(1, Ordering::Relaxed);
                        }
                        info!(
                            "channel {}:{} re-issuing IGMP join (no data); attempt {}/{}",
                            key.mcast_ip, key.port, refresh_attempts, MAX_JOIN_REFRESHES
                        );
                        let old = std::mem::replace(&mut udp_fd, new_fd);
                        udp_raw = udp_fd.as_raw_fd();
                        drop(old); // close stale socket → IGMP leave for it
                        {
                            // The fresh socket may have been granted a different
                            // buffer size: keep the published value honest.
                            let mut st = channel.state.lock().unwrap();
                            st.recv_buffer_effective = recv_effective;
                        }
                    }
                    Err(e) => {
                        if let Some(reg) = channel.registry.upgrade() {
                            reg.join_refresh_failures.fetch_add(1, Ordering::Relaxed);
                        }
                        warn!(
                            "channel {}:{} join refresh failed: {}",
                            key.mcast_ip, key.port, e
                        );
                    }
                }
            }
            continue; // tick elapsed, no data
        }
        // Drain the optional FEC ports first: recovered packets are queued and
        // pushed into the reorder window with this tick's media batch.
        if let Some(dec) = fec.as_mut() {
            for (idx, is_column) in [(1usize, true), (2usize, false)] {
                if idx >= nfds || fds[idx].revents & libc::POLLIN == 0 {
                    continue;
                }
                let fd = fds[idx].fd;
                let mut buf = vec![0u8; 4096];
                loop {
                    let n = unsafe {
                        libc::recv(
                            fd,
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    let data = &buf[..n as usize];
                    let Some(st) = RtpStamp::parse(data) else {
                        continue;
                    };
                    let payload = strip_rtp_payload(data);
                    if payload.is_empty() {
                        continue;
                    }
                    fec_packets += 1;
                    let owned = Bytes::copy_from_slice(payload);
                    if is_column {
                        dec.on_column_fec_packet(st.seq, owned);
                    } else {
                        dec.on_row_fec_packet(st.seq, owned);
                    }
                    fec_pending.extend(dec.try_decode());
                }
            }
        }

        if fds[0].revents & libc::POLLIN == 0 {
            continue;
        }

        // Repoint each message header at its slot iovec and reset the fields
        // recvmmsg may rewrite (msg_len / msg_flags / msg_namelen).
        for i in 0..RX_BATCH {
            let h = &mut msgv[i];
            h.msg_hdr.msg_name = ptr::null_mut();
            h.msg_hdr.msg_namelen = 0;
            h.msg_hdr.msg_iov = unsafe { iovs.as_mut_ptr().add(i) };
            h.msg_hdr.msg_iovlen = 1;
            h.msg_hdr.msg_control = ptr::null_mut();
            h.msg_hdr.msg_controllen = 0;
            h.msg_hdr.msg_flags = 0;
            h.msg_len = 0;
        }

        // Batch-receive up to RX_BATCH queued datagrams in one syscall. The
        // socket is O_NONBLOCK, so recvmmsg returns immediately with whatever
        // is queued; one poll + one recvmmsg per wake replaces the former
        // poll + recvfrom per datagram.
        let got = unsafe {
            libc::syscall(
                libc::SYS_recvmmsg,
                udp_raw as libc::c_long,
                msgv.as_mut_ptr() as *mut libc::c_void,
                RX_BATCH as libc::c_long,
                0 as libc::c_long,
                ptr::null_mut::<libc::timespec>(),
            )
        };
        if got < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                continue;
            }
            warn!("channel {}:{} recv error: {}", key.mcast_ip, key.port, e);
            channel_finish(channel, "recv error");
            break;
        }
        if got == 0 {
            continue;
        }
        let got = got as usize;

        // Frames this batch must deliver, in order (reorder output + pass-through).
        let mut ready: Vec<ReadyFrame> = Vec::with_capacity(RX_BATCH + REORDER_WINDOW);
        for (i, m) in msgv.iter().take(got).enumerate() {
            let n = m.msg_len as usize;
            if n == 0 {
                continue;
            }
            // A datagram larger than RX_SLOT_LEN would be truncated by the
            // kernel (sets MSG_TRUNC). TS/RTP-over-UDP datagrams are <= MTU,
            // so this never happens in practice; drop the frame rather than
            // stream garbage past the slot boundary.
            if m.msg_hdr.msg_flags & libc::MSG_TRUNC != 0 {
                debug!(
                    "channel {}:{} datagram > slot ({} B), dropped",
                    key.mcast_ip, key.port, n
                );
                continue;
            }

            let off = i * RX_SLOT_LEN;
            let data = &batch_buf[off..off + n];

            // Classify the stream (T-05). The first datagram decides as before,
            // but the mode is only *provisional* for the first
            // `MODE_PROBE_DATAGRAMS` datagrams: contradicting datagrams can
            // re-decide it, so one odd packet (a stray datagram, a mixed RTCP
            // packet, a mid-frame join) can no longer lock the whole session
            // into the wrong mode. After the probe window the mode is frozen.
            let (vote, payload_range) = classify_datagram(data);
            if mode == ChannelMode::Unknown {
                mode = vote;
                info!(
                    "channel {}:{} stream mode = {:?}",
                    key.mcast_ip, key.port, mode
                );
            } else if probe_left > 0 {
                if vote != mode {
                    probe_votes += 1;
                    if probe_votes >= MODE_PROBE_SWITCH_VOTES {
                        info!(
                            "channel {}:{} stream mode re-decided {:?} → {:?} ({} contradicting datagrams while probing)",
                            key.mcast_ip, key.port, mode, vote, probe_votes
                        );
                        mode = vote;
                        probe_votes = 0;
                        mode_switches += 1;
                    }
                } else {
                    probe_votes = 0;
                }
                probe_left -= 1;
            }

            // Late-loss policy: an RTP datagram that is not *ahead* of the last
            // one accepted is a duplicate or an out-of-order straggler. Feeding it
            // to the client re-orders/duplicates TS packets (visible as artefacts
            // and, worse, as a corrupted continuity counter); dropping it is what
            // every IPTV stack does. Counted so the loss is visible on /status.
            // RTP sequence + timestamp of the frame about to be produced. The
            // FCC rendezvous needs both: the sequence is what the handover
            // compares against the unicast burst's progress, the timestamp is
            // the cross-check that survives a relay that re-stamps sequences.
            let mut stamp: Option<RtpStamp> = None;
            if mode == ChannelMode::Rtp {
                stamp = RtpStamp::parse(data);
            }

            // Produce the frame that subscribers receive (RTP header stripped).
            // With `strict_ts_probe` on, a datagram that does not look like
            // MPEG-TS is dropped instead of being spliced into the output — the
            // 188-byte alignment of the client stream is what a player depends
            // on, so garbage is worse than a gap.
            let frame: &[u8] = if mode == ChannelMode::Rtp {
                match payload_range.or_else(|| rtp_payload(data)) {
                    Some((s, e)) if e > s => &data[s..e],
                    _ => {
                        probe_drops += 1;
                        continue; // malformed RTP datagram
                    }
                }
            } else if strict_ts_probe && !looks_like_mpegts(data) {
                probe_drops += 1;
                continue;
            } else {
                data
            };

            // Feed the FEC decoder with the media payload so a later FEC packet
            // can reconstruct a lost datagram.
            if let (Some(dec), ChannelMode::Rtp, Some(st)) = (fec.as_mut(), mode, stamp) {
                fec_packets += 1;
                dec.on_media_packet(st.seq, Bytes::copy_from_slice(frame));
                fec_pending.extend(dec.try_decode());
            }

            // Reorder before delivering (see [`ReorderWindow`]): an out-of-order
            // datagram is buffered, not dropped, so the multicast path stops
            // losing frames the network merely delivered late. The in-order case
            // stays zero-copy — the frame is handed over as a borrow.
            match (mode, stamp) {
                (ChannelMode::Rtp, Some(s)) => match reorder.feed(s, frame) {
                    ReorderFeed::Now(follow) => {
                        reorder_recovered = reorder_recovered.saturating_add(follow.len() as u64);
                        ready.push(ReadyFrame::Borrowed(frame, Some(s)));
                        for (st, f) in follow {
                            ready.push(ReadyFrame::Owned(st, f));
                        }
                    }
                    ReorderFeed::Started(frames) => {
                        for (st, f) in frames {
                            ready.push(ReadyFrame::Owned(st, f));
                        }
                    }
                    ReorderFeed::Released(frames) => {
                        reorder_recovered = reorder_recovered.saturating_add(frames.len() as u64);
                        for (st, f) in frames {
                            ready.push(ReadyFrame::Owned(st, f));
                        }
                    }
                    ReorderFeed::Buffered => {}
                    ReorderFeed::Late => late_drops += 1,
                },
                _ => ready.push(ReadyFrame::Borrowed(frame, stamp)),
            }
        }

        // Push FEC-recovered packets through the same reorder window: they fill
        // the gap the network dropped, in sequence order, before fan-out.
        if !fec_pending.is_empty() {
            let recovered: Vec<(u16, Bytes)> = fec_pending.drain(..).collect();
            for (seq, data) in recovered {
                let st = RtpStamp { seq, ts: 0 };
                fec_recovered += 1;
                match mode {
                    ChannelMode::Rtp => match reorder.feed(st, &data) {
                        ReorderFeed::Now(follow) => {
                            ready.push(ReadyFrame::Owned(st, data.to_vec()));
                            for (fst, f) in follow {
                                ready.push(ReadyFrame::Owned(fst, f));
                            }
                        }
                        ReorderFeed::Started(frames) | ReorderFeed::Released(frames) => {
                            for (fst, f) in frames {
                                ready.push(ReadyFrame::Owned(fst, f));
                            }
                        }
                        ReorderFeed::Buffered | ReorderFeed::Late => {}
                    },
                    _ => ready.push(ReadyFrame::Owned(st, data.to_vec())),
                }
            }
        }

        // Deliver everything that became deliverable this batch, **in sequence
        // order** — the loop body below is the fan-out, unchanged.
        for item in ready.drain(..) {
            let (frame, stamp): (&[u8], Option<RtpStamp>) = match &item {
                ReadyFrame::Borrowed(f, s) => (f, *s),
                ReadyFrame::Owned(s, f) => (f.as_slice(), Some(*s)),
            };
            let frame = frame;
            let stamp = stamp;

            // Fan out; slow subscribers are dropped, never block the channel.
            // EINTR does not kill a healthy subscriber; a partial write (rare,
            // frames > PIPE_BUF) or a hard error does.
            let mut dropped: Vec<u64> = Vec::new();
            {
                let mut st = channel.state.lock().unwrap();
                let zombie_after = Duration::from_secs(30);
                let now = std::time::Instant::now();
                // Diagnostics: expose the observed mode and running counters.
                st.mode = mode;
                // Snapshot source: cache this channel's newest I-frame once per
                // frame (not once per subscriber), and only while the feature is
                // switched on — one relaxed load when it is off.
                if channel.cfg.snapshot_enabled.load(Ordering::Relaxed) {
                    st.gop.feed(frame);
                }
                st.packets_total = st.packets_total.saturating_add(1);
                st.bytes_total = st.bytes_total.saturating_add(frame.len() as u64);
                st.mode_switches_total = st.mode_switches_total.saturating_add(mode_switches);
                st.probe_drops_total = st.probe_drops_total.saturating_add(probe_drops);
                st.late_drops_total = st.late_drops_total.saturating_add(late_drops);
                // Reorder accounting: how many frames the window rescued from
                // being discarded as "late", and how many gaps were wide enough
                // to be declared lost. Both are the field's answer to "is the
                // multicast path losing frames, and why".
                // Window diagnostics: when something is being lost, say *where* —
                // receive side (`lost` = gaps the reorder window declared lost,
                // i.e. the kernel/network dropped datagrams) or send side
                // (`backlog_drops` = a client stayed behind past the backlog cap,
                // the only case where the engine itself damages the picture).
                // `send_backpressure` counts socket-full events that were
                // **absorbed** (the frame was queued and resumed), so a healthy
                // feed can show a non-zero value without having lost anything.
                // One line per window, and only when something actually happened,
                // so a healthy feed stays silent while a lossy one is
                // attributable from the log alone.
                diag_recv = diag_recv.saturating_add(1);
                if now >= diag_deadline {
                    let lost = reorder.lost.saturating_sub(diag_lost);
                    let recycled = reorder.recycled.saturating_sub(diag_recycled);
                    // A full client socket shows up twice: as a fast-path
                    // deferral (counted per frame) and as a backlog drain that had
                    // to wait (`pending_stalls`, counted per attempt). The field is
                    // about *the socket being full*, so both belong in it.
                    // Reporting only the first is why the field once read
                    // `send_backpressure 0` while the watchdog skipped 1800 frames
                    // every 10 s.
                    diag_backpressure = diag_backpressure.saturating_add(pending_stalls_batch);

                    // Measured stream rate vs each client's measured drain rate.
                    // This is the engine's own answer to "why is content being
                    // dropped": when a client takes less than the stream delivers,
                    // no amount of engine-side queueing helps — the client's path
                    // (or its decoder) is the limit, and the only remaining choice
                    // is *how* the excess is dropped. Published in `/api/diag` and,
                    // after a sustained deficit, stated once in the log.
                    let win_frames = st.packets_total.saturating_sub(win_prev_packets);
                    let win_bytes = st.bytes_total.saturating_sub(win_prev_bytes);
                    win_prev_packets = st.packets_total;
                    win_prev_bytes = st.bytes_total;
                    let avg_frame = if win_frames > 0 {
                        win_bytes as f64 / win_frames as f64
                    } else {
                        0.0
                    };
                    let stream_kbps =
                        (win_bytes as f64 * 8.0 / DIAG_INTERVAL.as_secs_f64() / 1000.0).round()
                            as u32;
                    st.stream_kbps = stream_kbps;
                    let behind_below = stream_kbps.saturating_mul(90) / 100;
                    for sub in st.subscribers.iter_mut() {
                        let sent = sub.frames_sent;
                        let dframes = sent.saturating_sub(sub.win_prev_frames_sent);
                        sub.win_prev_frames_sent = sent;
                        sub.client_fps =
                            (dframes as f64 / DIAG_INTERVAL.as_secs_f64()).round() as u32;
                        sub.client_kbps =
                            (sub.client_fps as f64 * avg_frame * 8.0 / 1000.0).round() as u32;
                        if stream_kbps > 0 && sub.client_kbps < behind_below {
                            sub.deficit_windows = sub.deficit_windows.saturating_add(1);
                            if sub.deficit_windows == DEFICIT_WINDOWS_TO_WARN {
                                warn!(
                                    "channel {}:{} client {} cannot keep up: the stream delivers \
                                     {:.2} Mbps but this client takes only {:.2} Mbps ({:.0}% of it) \
                                     — the deficit cannot be queued away, the engine can only drop \
                                     it in live-edge skips; raise this client's link/CPU or use a \
                                     lower-bitrate source for this channel",
                                    key.mcast_ip,
                                    key.port,
                                    sub.peer,
                                    stream_kbps as f64 / 1000.0,
                                    sub.client_kbps as f64 / 1000.0,
                                    sub.client_kbps as f64 * 100.0 / stream_kbps as f64
                                );
                            }
                        } else {
                            sub.deficit_windows = 0;
                        }
                    }
                    if diag_recv > 0
                        && (lost > 0
                            || diag_backpressure > 0
                            || diag_pending_drops > 0
                            || recycled > 0)
                    {
                        warn!(
                            "channel {}:{} last {} s: received {} frames ({:.2} Mbps), client took \
                             {} — recv_loss {} (reorder window gaps: kernel/network drops), \
                             slot_recycles {}, send_backpressure {} (client socket full; frames \
                             queued, not lost), backlog_drops {} (engine discarded: a client \
                             stayed too far behind)",
                            key.mcast_ip,
                            key.port,
                            DIAG_INTERVAL.as_secs(),
                            diag_recv,
                            stream_kbps as f64 / 1000.0,
                            diag_sent,
                            lost,
                            recycled,
                            diag_backpressure,
                            diag_pending_drops
                        );
                    }
                    diag_recv = 0;
                    diag_sent = 0;
                    diag_backpressure = 0;
                    diag_pending_drops = 0;
                    diag_lost = reorder.lost;
                    diag_recycled = reorder.recycled;
                    diag_deadline = now + DIAG_INTERVAL;
                }
                st.fec_packets_total = st.fec_packets_total.saturating_add(fec_packets);
                st.fec_recovered_total = st.fec_recovered_total.saturating_add(fec_recovered);
                fec_packets = 0;
                fec_recovered = 0;
                st.reorder_recovered_total =
                    st.reorder_recovered_total.saturating_add(reorder_recovered);
                st.reorder_lost_total = reorder.lost;
                st.reorder_recycled_total = reorder.recycled;
                // Backlog overflow: the engine threw frames away because one
                // client stopped draining for seconds — never the network's fault.
                st.pending_drops_total =
                    st.pending_drops_total.saturating_add(pending_dropped_batch);
                diag_pending_drops = diag_pending_drops.saturating_add(pending_dropped_batch);
                st.pending_stalls_total =
                    st.pending_stalls_total.saturating_add(pending_stalls_batch);
                pending_dropped_batch = 0;
                pending_stalls_batch = 0;
                reorder_recovered = 0;
                late_drops = 0;
                mode_switches = 0;
                probe_drops = 0;
                // Recency for the source-plane `verdict` field (T-00); one
                // Instant store per forwarded datagram, no extra syscall.
                st.last_data_at = Some(now);
                for sub in st.subscribers.iter_mut() {
                    if sub.dead {
                        continue;
                    }
                    // FCC handover rendezvous. While the client is still being
                    // fed by the unicast burst, multicast frames are **buffered**
                    // instead of forwarded: they are exactly the content between
                    // the burst's progress and the multicast's live edge — the
                    // reference implementation's pending chain. One of them is the
                    // continuation of the client's stream; handing it over is the
                    // seamless switch (see [`Handover`]). Checked before the
                    // headers gate because a held subscriber must stay silent even
                    // once its 200 is out.
                    //
                    // The Arc is cloned out of the subscriber first: the flush
                    // below needs `&mut sub` to write, and a borrow of
                    // `sub.hold` would still be alive.
                    let hold = sub.hold.clone();
                    if let Some(h) = hold {
                        if !h.released() {
                            let verdict = stamp.map(|s| h.observe(s));
                            // Keep the PAT/PMT cache fresh from the multicast
                            // side too — the burst may end before the first PSI
                            // of the group arrives.
                            h.note_psi(frame);
                            // The unicast dwell gate keeps the rendezvous closed.
                            // Multicast already covered by the healthy burst is
                            // duplicate content: retain only what is still ahead
                            // for a later continuation/fallback, never arm early.
                            if matches!(verdict, Some(Observe::Caught)) && !h.armed() {
                                prune_hold_queue(&mut sub.hold_queue, h.delivered_seq());
                                h.note_held_drop();
                                continue;
                            }
                            // Reference-based rendezvous (rtp2httpd's rule): the
                            // unicast only has to catch up with the *oldest frame
                            // we still hold*. The field's server stops its burst
                            // ~1.3 s before live, so waiting for the live frame
                            // (what `observe` tests) can never succeed, while
                            // this fires as soon as the trickle closes the gap.
                            if !h.armed() && h.soak_ready() {
                                // The long dwell lets the queue span content the
                                // unicast has since delivered. Those entries are
                                // duplicates, not a rendezvous reference; prune
                                // them before asking whether the held head is the
                                // real continuation.
                                prune_hold_queue(&mut sub.hold_queue, h.delivered_seq());
                                if let (Some(first), Some(delivered)) = (
                                    sub.hold_queue.front().map(|(s, _)| s.seq),
                                    h.delivered_seq(),
                                ) {
                                    if delivered.wrapping_add(1).wrapping_sub(first) as i16 >= 0 {
                                        h.arm_from_queue();
                                    }
                                }
                            }
                            if !h.armed() {
                                // Still ahead of the burst: keep it, the client
                                // needs it if the burst stops first.
                                if let Some(s) = stamp {
                                    if sub.hold_queue.len() >= HOLD_QUEUE_FRAMES {
                                        prune_hold_queue(&mut sub.hold_queue, h.delivered_seq());
                                    }
                                    if sub.hold_queue.len() >= HOLD_QUEUE_FRAMES {
                                        // Full of frames the client still needs:
                                        // drop **this newest** arrival (a hole at
                                        // the tail, which the live edge closes after
                                        // the switch) rather than the head — the
                                        // head is the rendezvous reference, and
                                        // popping it made `delivered + 1 >= head`
                                        // permanently false (observed: the arm
                                        // never fired again and the handover fell
                                        // back to a NOT-seamless release with an
                                        // 1104-packet hole).
                                        h.note_held_drop();
                                        continue;
                                    }
                                    sub.hold_queue.push_back((s, frame.to_vec()));
                                    h.set_queue_first(sub.hold_queue.front().map(|(s, _)| *s));
                                }
                                h.note_held_drop();
                                continue;
                            }
                            // Armed (the rendezvous, or the session's deadline):
                            // hand over everything the client still needs, in
                            // sequence order.
                            // Wait for any in-flight unicast write to publish its
                            // final sequence before taking the boundary snapshot.
                            // An armed unicast session stops at that write, so no
                            // later frame can interleave with this flush.
                            let _write_gate = h.lock_write();
                            let target = h.delivered_seq();
                            let queued: Vec<(RtpStamp, Vec<u8>)> =
                                sub.hold_queue.drain(..).collect();
                            // If the queue still holds the frame right after the
                            // burst's progress, the client's stream continues
                            // without a hole — that is a seamless handover even
                            // when the session gave up waiting for the exact
                            // rendezvous (the operator's server often stops on
                            // that very frame).
                            if let (Some(first), Some(t)) =
                                (queued.first().map(|(s, _)| s.seq), target)
                            {
                                if first.wrapping_sub(t) as i16 <= 1 {
                                    h.mark_met();
                                }
                            }
                            // Record the media-clock alignment while the queue head
                            // is still known: this is the cross-check for a
                            // re-stamped unicast sequence space (see `ts_gap_ms`).
                            if let (Some(first), Some(dts)) =
                                (queued.first().map(|(s, _)| *s), h.delivered_ts())
                            {
                                h.set_alignment_ms(first.ts.wrapping_sub(dts) as i32 / 90);
                            }
                            // One line with the exact flush boundaries **and** the
                            // buffer's continuity: `expected = last - first + 1`
                            // against what we actually hold. A shortfall is the
                            // multicast losing packets while the burst was also
                            // running (the early join pulls both streams over the
                            // same IPTV uplink) — the field's smoking gun for
                            // "花屏 even though the rendezvous fired".
                            let (q_first, q_last) = match (queued.first(), queued.last()) {
                                (Some((f, _)), Some((l, _))) => (Some(f.seq), Some(l.seq)),
                                _ => (None, None),
                            };
                            let expected = match (q_first, q_last) {
                                (Some(f), Some(l)) => l.wrapping_sub(f) as i32 + 1,
                                _ => 0,
                            };
                            // PSI first: the switch point is chosen by RTP
                            // sequence, so it can land mid-PSI-interval. When the
                            // window we are about to write carries no PAT/PMT,
                            // send the remembered pair (continuity counters
                            // advanced) so the client's decoder has the program
                            // map from the very first multicast frames.
                            //
                            // Decided **before** the line below is logged: that
                            // line used to claim "PSI injected" unconditionally, so
                            // it could not be used as evidence (in the field it sat
                            // right next to "injecting 0 cached TS packets").
                            let window_has_pat = queued.iter().any(|(_, bytes)| {
                                bytes
                                    .chunks_exact(TS_PACKET_SIZE)
                                    .any(|p| psi_kind(p, None) == Some(PsiKind::Pat))
                            });
                            let window_has_pmt = queued.iter().any(|(_, bytes)| {
                                bytes
                                    .chunks_exact(TS_PACKET_SIZE)
                                    .any(|p| psi_kind(p, None) == Some(PsiKind::Pmt))
                            });
                            let inject = if window_has_pat && window_has_pmt {
                                Vec::new()
                            } else {
                                h.psi_injection()
                            };
                            info!(
                                "handover subscriber #{} flush: target seq {:?}, queue {} frames \
                                 (first {:?} last {:?}, expected {}), window PSI pat={} pmt={} → \
                                 injecting {} cached TS packets, met={}",
                                sub.id,
                                target,
                                queued.len(),
                                q_first,
                                q_last,
                                expected,
                                window_has_pat,
                                window_has_pmt,
                                inject.len(),
                                h.met()
                            );
                            if expected > 0 && (queued.len() as i32) < expected {
                                // A hole in the window is either a stream that **lost**
                                // packets or a stream that **restarted** (operator
                                // source/encoder switch) — and the difference decides
                                // whether the engine can do anything about it. So report
                                // what tells them apart, not just "missing N frames":
                                //   * real loss keeps the RTP timestamp in step with the
                                //     sequence: `ts_delta / seq_delta` ≈ ticks per frame
                                //     (3600 at 25 fps, 1500 at 60 fps — any steady frame
                                //     rate gives a steady ratio);
                                //   * a restart breaks the ratio (the new source has its
                                //     own timeline), and the "missing" frames were never
                                //     sent in the first place.
                                // 2026-10-04 field log: the missing count alone left both
                                // explanations open (55 frames in one hand-over, 251 in
                                // another, no other detail).
                                let mut gaps = 0usize;
                                let mut worst: Option<(usize, i32, i64)> = None;
                                for (i, w) in queued.windows(2).enumerate() {
                                    let seq_delta = w[1].0.seq.wrapping_sub(w[0].0.seq) as i32;
                                    if seq_delta == 1 {
                                        continue;
                                    }
                                    gaps += 1;
                                    let missing = (seq_delta - 1).max(0);
                                    let ts_delta = w[1].0.ts as i64 - w[0].0.ts as i64;
                                    if worst.map(|(_, m, _)| missing > m).unwrap_or(true) {
                                        worst = Some((i, missing, ts_delta));
                                    }
                                }
                                let (worst_off, worst_missing, worst_ts) =
                                    worst.unwrap_or((0, 0, 0));
                                warn!(
                                    "handover subscriber #{}: the buffered multicast is missing {} \
                                     frames in {} gap(s) ({} held of {} expected; largest gap {} \
                                     frames at offset {} → seq_delta {}, ts_delta {} = {:.0} \
                                     ticks/frame; ≈ one steady frame rate means a continuous stream \
                                     that lost packets, a different ratio means the stream itself \
                                     restarted) — so this subscriber re-anchors on the next \
                                     random-access frame instead of handing a broken window to \
                                     the decoder",
                                    sub.id,
                                    expected - queued.len() as i32,
                                    gaps,
                                    queued.len(),
                                    expected,
                                    worst_missing,
                                    worst_off,
                                    worst_missing + 1,
                                    worst_ts,
                                    worst_ts as f64 / (worst_missing + 1).max(1) as f64
                                );
                            }
                            let injected_cached = !inject.is_empty();
                            for pkt in inject {
                                sub.queue_pending(None, &pkt);
                            }
                            // Hand the buffered content over as a **backlog**, not
                            // as a blocking write. Waiting for the client to drain
                            // here would stop the rx thread from reading the
                            // multicast socket for as long as the burst takes to
                            // drain (field: 1140 frames ≈ 1.5 MB ≈ 1.3 s), and a
                            // router's default receive buffer only holds ~0.3 MB
                            // (≈250 ms at 9 Mbps) — everything arriving in the
                            // meantime would be dropped by the kernel, i.e. a hole
                            // right after the switch. Instead the backlog is
                            // drained opportunistically (see `drain_pending`),
                            // interleaved with reception, and the client catches up
                            // as fast as its socket allows.
                            let mut queued_out = 0usize;
                            let mut queued = queued;
                            // A takeover that is **not** the arithmetic continuation and is
                            // far off must not reach the decoder as a mid-GOP jump: frames
                            // whose reference frame the client never received are the 花屏
                            // the field reports (`NOT seamless — the player loses 6825
                            // packets` after a premature FMT 4 switch). Drop this window and
                            // wait for the next random-access frame instead — a short freeze,
                            // then a clean picture.
                            sub.await_restart = None;
                            sub.reanchor_probe.clear();
                            let off_by = h.hole_packets();
                            // `None` = the hole could not be measured (no multicast frame
                            // ever arrived), a negative value = it wrapped: both mean "not
                            // a continuation", and both re-anchor.
                            let off_far = match off_by {
                                Some(p) => p < 0 || p >= REANCHOR_MIN_HOLE_PACKETS,
                                None => true,
                            };
                            // A window with **any** hole is not handed over: the
                            // decoder shows a gap as 花屏 until the next
                            // random-access frame. The thresholds used to be "≥256
                            // frames or ≥5% of the window", so a few lost packets
                            // were delivered anyway — the 4K capture of 2026-12-12
                            // had 1–47 missing TS packets at the seam and the
                            // picture stayed broken until the next IDR. A short
                            // freeze is the cheaper trade.
                            let mut missing = if expected > 0 {
                                (expected - queued.len() as i32).max(0)
                            } else {
                                0
                            };
                            let needed_start = queued
                                .iter()
                                .position(|(s, _)| {
                                    target
                                        .map(|t| s.seq.wrapping_sub(t) as i16 > 0)
                                        .unwrap_or(true)
                                })
                                .unwrap_or(queued.len());
                            let seam_missing = target.is_some()
                                && needed_start < queued.len()
                                && queued[needed_start].0.seq
                                    != target.expect("checked").wrapping_add(1);
                            if seam_missing {
                                missing = missing.saturating_add(1);
                            }
                            let holey =
                                handover_window_is_holey(expected, queued.len()) || seam_missing;
                            if (!h.met() && off_far) || holey {
                                let why = if holey {
                                    format!(
                                        "the window is missing {} of {} frames",
                                        missing, expected
                                    )
                                } else {
                                    format!(
                                        "the multicast is {} the client's stream",
                                        off_by
                                            .map(|p| format!("{} packets off", p))
                                            .unwrap_or_else(|| {
                                                "an unknown distance off".to_string()
                                            })
                                    )
                                };
                                info!(
                                    "handover subscriber #{}: {} — re-anchoring on the next \
                                     random-access frame instead of handing a broken window to \
                                     the decoder",
                                    sub.id, why
                                );
                                let seam_ok = target.is_none()
                                    || (needed_start < queued.len()
                                        && queued[needed_start].0.seq
                                            == target.expect("checked").wrapping_add(1));
                                // A hole used to discard the whole window and freeze
                                // the picture until a new IDR arrived from the live
                                // socket (up to several seconds). Keep the complete
                                // AU prefix before the first hole for continuity, and
                                // jump straight to an already-buffered IDR after the
                                // last hole. Only a contiguous decodable suffix is
                                // eligible; partial AUs and mid-GOP frames are never
                                // handed to the decoder.
                                let salvage = holey
                                    .then(|| {
                                        salvage_handover_window(&queued, needed_start, seam_ok)
                                    })
                                    .flatten()
                                    // A prefix-only plan is still valuable: it keeps
                                    // the picture alive up to the hole and re-anchors
                                    // on the next live IDR instead of freezing from
                                    // now until that IDR arrives.
                                    .filter(|p| {
                                        p.prefix_end > needed_start || p.tail_start.is_some()
                                    });
                                if let Some(plan) = salvage {
                                    let tail_start = plan.tail_start;
                                    let prefix_out = plan.prefix_end.saturating_sub(needed_start);
                                    let tail_out = tail_start
                                        .map(|t| queued.len().saturating_sub(t))
                                        .unwrap_or(0);
                                    let clock_shift = tail_start.and_then(|t| {
                                        salvage_clock_shift(
                                            &queued,
                                            needed_start,
                                            plan.prefix_end,
                                            t,
                                            h.delivered_video_pts(),
                                        )
                                    });
                                    if let Some(t) = tail_start {
                                        info!(
                                            "handover subscriber #{}: salvaging {} contiguous prefix \
                                             frame(s) before the first hole + {} cached decodable \
                                             frames from the IDR suffix after the last hole \
                                             (seq {:?}), avoiding the re-anchor freeze",
                                            sub.id,
                                            prefix_out,
                                            tail_out,
                                            queued.get(t).map(|(s, _)| s.seq)
                                        );
                                    } else {
                                        info!(
                                            "handover subscriber #{}: salvaging {} contiguous prefix \
                                             frame(s) before the first hole; no cached decodable \
                                             suffix — delivering the prefix and re-anchoring on the \
                                             next live IDR",
                                            sub.id, prefix_out
                                        );
                                    }
                                    sub.hold_queue.clear();
                                    sub.reanchor_probe.clear();
                                    sub.await_restart = None;
                                    sub.handover_backlog = true;
                                    h.set_queue_first(None);
                                    if !injected_cached {
                                        let mut has_pat = false;
                                        let mut has_pmt = false;
                                        let tail_range =
                                            tail_start.map(|t| t..queued.len()).unwrap_or(0..0);
                                        for idx in (needed_start..plan.prefix_end).chain(tail_range)
                                        {
                                            for p in queued[idx].1.chunks_exact(TS_PACKET_SIZE) {
                                                match psi_kind(p, None) {
                                                    Some(PsiKind::Pat) => has_pat = true,
                                                    Some(PsiKind::Pmt) => has_pmt = true,
                                                    _ => {}
                                                }
                                            }
                                        }
                                        if !(has_pat && has_pmt) {
                                            for pkt in h.psi_injection() {
                                                sub.queue_pending(None, &pkt);
                                            }
                                        }
                                    }
                                    let mut queued_out = 0usize;
                                    // From here on every emitted packet passes the
                                    // same continuity state: prefix first, then the
                                    // re-anchored suffix and all subsequent live data.
                                    sub.continuity = Some(TsContinuity::default());
                                    for idx in needed_start..plan.prefix_end {
                                        let (entry_stamp, bytes) = &queued[idx];
                                        if queued_out == 0 {
                                            h.set_flush_first(*entry_stamp);
                                        }
                                        sub.queue_pending(Some(*entry_stamp), bytes);
                                        queued_out += 1;
                                    }
                                    if let Some(shift) = clock_shift {
                                        sub.ts_shift = shift;
                                        info!(
                                            "handover subscriber #{}: closing the lost-time clock \
                                             gap by subtracting {} ticks from the rescued suffix \
                                             and all following PTS/DTS/PCR ({} ms)",
                                            sub.id,
                                            shift,
                                            shift / 90
                                        );
                                    }
                                    if let Some(continuity) = sub.continuity.as_mut() {
                                        continuity.begin_splice();
                                    }
                                    if let Some(t) = tail_start {
                                        // From the IDR onward every frame carries the
                                        // subscriber's compressed timeline (including
                                        // audio and PCR, so A/V sync is preserved).
                                        for idx in t..queued.len() {
                                            let (entry_stamp, bytes) = &queued[idx];
                                            if queued_out == 0 {
                                                h.set_flush_first(*entry_stamp);
                                            }
                                            sub.queue_pending(Some(*entry_stamp), bytes);
                                            queued_out += 1;
                                        }
                                        // The frame that triggered this flush is not in
                                        // the hold snapshot yet. Append it after the
                                        // rescued suffix unless the client already has
                                        // it; dropping it would create a fresh seam hole.
                                        let already_delivered = stamp.is_some_and(|s| {
                                            target
                                                .is_some_and(|t| s.seq.wrapping_sub(t) as i16 <= 0)
                                        });
                                        if !matches!(verdict, Some(Observe::Caught))
                                            && !already_delivered
                                        {
                                            if let Some(s) = stamp {
                                                sub.queue_pending(Some(s), frame);
                                            } else {
                                                sub.queue_pending(None, frame);
                                            }
                                            queued_out += 1;
                                        }
                                    } else {
                                        // No decodable suffix in the buffered window:
                                        // after the clean prefix the decoder needs a
                                        // fresh random-access frame. Hand the triggering
                                        // frame to the re-anchor probe (never write it
                                        // mid-GOP) and let the live stream resume on the
                                        // next IDR.
                                        sub.await_restart = Some(now + REANCHOR_WAIT);
                                        let already_delivered = stamp.is_some_and(|s| {
                                            target
                                                .is_some_and(|t| s.seq.wrapping_sub(t) as i16 <= 0)
                                        });
                                        if !matches!(verdict, Some(Observe::Caught))
                                            && !already_delivered
                                        {
                                            sub.reanchor_probe.push_back((
                                                stamp.unwrap_or(RtpStamp { seq: 0, ts: 0 }),
                                                frame.to_vec(),
                                            ));
                                        }
                                    }
                                    sub.pending_since = Some(now);
                                    sub.pending_peak = sub.pending.len();
                                    h.mark_released();
                                    let pending_before = sub.pending_dropped;
                                    let stalls_before = sub.pending_stalls;
                                    let sent_before = sub.frames_sent;
                                    let alive = sub.drain_pending(now, zombie_after);
                                    diag_sent = diag_sent.saturating_add(
                                        sub.frames_sent.saturating_sub(sent_before),
                                    );
                                    pending_dropped_batch = pending_dropped_batch
                                        .saturating_add(sub.pending_dropped - pending_before);
                                    pending_stalls_batch = pending_stalls_batch
                                        .saturating_add(sub.pending_stalls - stalls_before);
                                    if !alive {
                                        dropped.push(sub.id);
                                    }
                                    info!(
                                        "handover subscriber #{}: salvaged {} buffered frame(s) \
                                         for immediate delivery (no decoder wait)",
                                        sub.id, queued_out
                                    );
                                    continue;
                                }
                                queued.clear();
                                sub.hold_queue.clear();
                                sub.reanchor_probe.clear();
                                sub.await_restart = Some(now + REANCHOR_WAIT);
                                h.set_queue_first(None);
                                h.mark_released();
                                continue;
                            }
                            // This is a **hand-over** backlog, not a slow client: the
                            // whole window is handed over at once, so it is bounded by
                            // [`HANDOVER_BACKLOG_MAX`] and not by the live ceiling (see
                            // `queue_pending`).
                            sub.handover_backlog = true;
                            // The rendezvous proves the *media clocks* line up, not
                            // that the held queue is safe to write at once. The
                            // multicast kept advancing while the unicast burst was
                            // arriving faster than real time, so by this point the
                            // queue can be many seconds ahead of the burst's last
                            // frame. Flushing all of it to the player produces a
                            // multi-second burst; its demux/decode buffers fill, the
                            // engine's pending queue drops arbitrary (reference)
                            // frames, and the decoder reports missing references.
                            //
                            // Default mode: hand the complete continuation over.
                            // The unicast burst stops at an arbitrary RTP datagram,
                            // not necessarily at a PES/access-unit boundary. Cutting
                            // the multicast side to a newer IDR removes the rest of
                            // the burst's final PES too: FFmpeg then reports
                            // "Packet corrupt" at the burst's last DTS and the HEVC
                            // decoder skips an undecodable NAL before reaching the
                            // new IDR. A clean IDR cannot repair a truncated AU
                            // that was already put on the wire.
                            //
                            // The hold queue is therefore replayed contiguously from
                            // `delivered + 1`; pending is allowed to hold the whole
                            // hand-over window (HANDOVER_BACKLOG_MAX). The scanner
                            // below is only used by the explicit live mode, which
                            // trades that catch-up latency for a short GOP.
                            let cut = if h.live_jump() {
                                live_skip_len(&queued, HANDOVER_CATCHUP_KEEP, queued.len())
                                    .or_else(|| latest_decodable_cut(&queued))
                                    .unwrap_or(0)
                            } else {
                                0
                            };
                            if cut > 0 {
                                let first = queued.first().map(|(s, _)| s.seq);
                                let skipped_ms = queued
                                    .get(cut)
                                    .zip(queued.first())
                                    .map(|(next, first)| {
                                        next.0.ts.wrapping_sub(first.0.ts) as i32 / 90
                                    })
                                    .unwrap_or(0);
                                pending_dropped_batch =
                                    pending_dropped_batch.saturating_add(cut as u64);
                                sub.pending_dropped =
                                    sub.pending_dropped.saturating_add(cut as u64);
                                queued.drain(..cut);
                                info!(
                                    "handover subscriber #{}: live-edge hand-over — skipped {} \
                                     stale multicast frames (≈{} ms, from seq {:?}) up to the \
                                     newest decodable access unit; keeping {} buffered frames",
                                    sub.id,
                                    cut,
                                    skipped_ms,
                                    first,
                                    queued.len()
                                );
                                // The cut can remove the only PAT/PMT that the kept
                                // tail carried. If the full queue already needed
                                // cached PSI it was queued above; otherwise inject
                                // the remembered pair now so the new IDR starts with
                                // a program map.
                                if !injected_cached {
                                    let has_pat = queued.iter().any(|(_, bytes)| {
                                        bytes
                                            .chunks_exact(TS_PACKET_SIZE)
                                            .any(|p| psi_kind(p, None) == Some(PsiKind::Pat))
                                    });
                                    let has_pmt = queued.iter().any(|(_, bytes)| {
                                        bytes
                                            .chunks_exact(TS_PACKET_SIZE)
                                            .any(|p| psi_kind(p, None) == Some(PsiKind::Pmt))
                                    });
                                    if !(has_pat && has_pmt) {
                                        for pkt in h.psi_injection() {
                                            sub.queue_pending(None, &pkt);
                                        }
                                    }
                                }
                            } else if queued.len() > HANDOVER_CATCHUP_KEEP {
                                info!(
                                    "handover subscriber #{}: {} buffered frames and no complete \
                                     decodable access unit found — handing the backlog over \
                                     instead of cutting mid-GOP",
                                    sub.id,
                                    queued.len()
                                );
                            }
                            for (stamp, bytes) in queued {
                                let seq = stamp.seq;
                                let needed = target
                                    .map(|t| seq.wrapping_sub(t) as i16 > 0)
                                    .unwrap_or(true);
                                if !needed {
                                    continue;
                                }
                                if queued_out == 0 {
                                    // The real continuation of the client's
                                    // stream: the session reports this sequence to
                                    // the operator as the FMT5 stop point, so it
                                    // has to be the frame the flush really hands
                                    // over — not `first()` + 2, which only agrees
                                    // while the flush happens to skip two frames.
                                    h.set_flush_first(stamp);
                                }
                                sub.queue_pending(Some(stamp), &bytes);
                                queued_out += 1;
                            }
                            // Start the catch-up watchdog: a client that cannot
                            // drain this backlog gets fast-forwarded to the live
                            // edge instead of being fed a backlog it will never
                            // finish (see [`CATCHUP_GRACE`]).
                            sub.pending_since = Some(now);
                            sub.pending_peak = sub.pending.len();
                            info!(
                                "handover subscriber #{}: queued {} buffered frames for delivery \
                                 (drained as the client's socket takes them, rx thread never blocks)",
                                sub.id, queued_out
                            );
                            h.set_queue_first(None);
                            sub.hold_queue.shrink_to_fit();
                            h.mark_released();
                            let stalls_before = sub.pending_stalls;
                            if !sub.drain_pending(now, zombie_after) {
                                dropped.push(sub.id);
                                continue;
                            }
                            pending_stalls_batch = pending_stalls_batch
                                .saturating_add(sub.pending_stalls - stalls_before);
                            let already_delivered = stamp.is_some_and(|s| {
                                target.is_some_and(|t| s.seq.wrapping_sub(t) as i16 <= 0)
                            });
                            if matches!(verdict, Some(Observe::Caught)) || already_delivered {
                                // …and this frame is one the client already has.
                                h.note_held_drop();
                                continue;
                            }
                        }
                        // No "older than the burst" filter here any more.
                        //
                        // It used to suppress frames whose RTP sequence sat at or
                        // just behind the burst's progress, to keep the client
                        // from stepping backwards at the switch. Two things make
                        // it both unnecessary and harmful now:
                        //   * the **reorder window** already guarantees monotonic
                        //     delivery — a straggler is dropped as `Late` and
                        //     counted, so ordering is handled once, in one place;
                        //   * the reference is *frozen* at the arm while the live
                        //     stream keeps advancing, and the comparison was done
                        //     in 16 bits. Once the gap exceeded 32767 frames
                        //     (≈30 s at the field's ~1100 frames/s) every arriving
                        //     frame compared as "older" and was discarded:
                        //     playback stopped ~40 s after the switch, the player
                        //     reconnected on its own timeout and the cycle
                        //     repeated. Bounding the test only moved the failure
                        //     to a ~5 s stall once per 16-bit lap (≈74 s) — both
                        //     reproduced locally (`frames_sent` frozen while the
                        //     channel kept receiving, `held_drops` climbing).
                        // The flush itself already skips everything `<= target`,
                        // so the handover boundary stays exact without it.
                    }
                    // A client that is still owed frames must be served in order:
                    // new frames join the tail of the backlog instead of
                    // overtaking it, and the backlog is drained as fast as the
                    // Re-anchoring (see the flush branch that sets it): the client's
                    // decoder needs a random-access frame first, so nothing may go on
                    // the wire before one arrives. The deadline ends the wait even on a
                    // stream that never sets the flag — a freeze must not last forever.
                    if let Some(until) = sub.await_restart {
                        if let Some(s) = stamp {
                            sub.reanchor_probe.push_back((s, frame.to_vec()));
                            let restart_at =
                                restart_frame_indices(sub.reanchor_probe.make_contiguous())
                                    .into_iter()
                                    .next();
                            if let Some(start) = restart_at {
                                let first = sub.reanchor_probe.get(start).map(|(s, _)| s.seq);
                                for _ in 0..start {
                                    sub.reanchor_probe.pop_front();
                                    sub.pending_dropped = sub.pending_dropped.saturating_add(1);
                                    pending_dropped_batch = pending_dropped_batch.saturating_add(1);
                                }
                                sub.await_restart = None;
                                info!(
                                    "subscriber #{}: re-anchored on a decodable video access unit \
                                     (seq {:?}) after discarding {} earlier probe frames",
                                    sub.id, first, start
                                );
                            } else if now >= until {
                                // No decodable start arrived within the deadline. Preserve the
                                // old bounded-freeze fallback, but deliver only the newest frame
                                // rather than replaying a mid-GOP probe as a burst.
                                let drop = sub.reanchor_probe.len().saturating_sub(1);
                                for _ in 0..drop {
                                    sub.reanchor_probe.pop_front();
                                    sub.pending_dropped = sub.pending_dropped.saturating_add(1);
                                    pending_dropped_batch = pending_dropped_batch.saturating_add(1);
                                }
                                sub.await_restart = None;
                                info!(
                                    "subscriber #{}: re-anchored on the first frame after the wait \
                                     (no decodable video access unit arrived)",
                                    sub.id
                                );
                            } else {
                                while sub.reanchor_probe.len() > REANCHOR_PROBE_FRAMES {
                                    sub.reanchor_probe.pop_front();
                                    sub.pending_dropped = sub.pending_dropped.saturating_add(1);
                                    pending_dropped_batch = pending_dropped_batch.saturating_add(1);
                                }
                                continue;
                            }
                            let pending_before = sub.pending_dropped;
                            let stalls_before = sub.pending_stalls;
                            let sent_before = sub.frames_sent;
                            let probe_frames: Vec<_> = sub.reanchor_probe.drain(..).collect();
                            for (probe_stamp, probe_frame) in probe_frames {
                                sub.queue_pending(Some(probe_stamp), &probe_frame);
                            }
                            if !sub.drain_pending(now, zombie_after) {
                                dropped.push(sub.id);
                                continue;
                            }
                            diag_sent = diag_sent
                                .saturating_add(sub.frames_sent.saturating_sub(sent_before));
                            pending_dropped_batch = pending_dropped_batch
                                .saturating_add(sub.pending_dropped.saturating_sub(pending_before));
                            pending_stalls_batch = pending_stalls_batch
                                .saturating_add(sub.pending_stalls.saturating_sub(stalls_before));
                            continue;
                        }
                        let restart = is_restart_frame(frame);
                        if restart || now >= until {
                            sub.await_restart = None;
                            info!(
                                "subscriber #{}: re-anchored{}",
                                sub.id,
                                if restart {
                                    " on a random-access frame"
                                } else {
                                    " on the first frame after the wait (no random-access frame \
                                     arrived)"
                                }
                            );
                        } else {
                            sub.pending_dropped = sub.pending_dropped.saturating_add(1);
                            pending_dropped_batch = pending_dropped_batch.saturating_add(1);
                            continue;
                        }
                    }
                    // socket allows (never blocking the rx thread).
                    if !sub.pending.is_empty() {
                        if let Some(s) = stamp {
                            sub.queue_pending(Some(s), frame);
                        } else {
                            sub.queue_pending(None, frame);
                        }
                        let pending_before = sub.pending_dropped;
                        let stalls_before = sub.pending_stalls;
                        let sent_before = sub.frames_sent;
                        if !sub.drain_pending(now, zombie_after) {
                            dropped.push(sub.id);
                        }
                        diag_sent = diag_sent.saturating_add(sub.frames_sent - sent_before);
                        pending_dropped_batch = pending_dropped_batch
                            .saturating_add(sub.pending_dropped - pending_before);
                        pending_stalls_batch =
                            pending_stalls_batch.saturating_add(sub.pending_stalls - stalls_before);
                        // Two phases for a client that is behind. Phase 1 only
                        // *classifies* it: a client that cannot clear 3/4 of a
                        // hand-over backlog within [`CATCHUP_GRACE`] is switched to
                        // live-edge tracking. Phase 2 keeps such a client's backlog
                        // between [`LIVE_TARGET_FRAMES`] and
                        // [`LIVE_HIGH_WATER_FRAMES`] for the rest of the session.
                        //
                        // This replaced "one big jump per 10 s cooldown". With a
                        // permanent deficit (the field: a ~10 Mbps channel over a
                        // ~7 Mbps client path) the backlog grew for the whole
                        // cooldown and then lost ~1.6 s of picture at once. The
                        // total skipped content is the same — the deficit fixes it —
                        // but it now leaves in short, decodable hops, and the
                        // client's latency stays low instead of oscillating between
                        // ~0.5 s and ~2.6 s behind live.
                        if sub.pending.is_empty() {
                            sub.pending_since = None;
                            sub.pending_peak = 0;
                        } else {
                            if sub.pending.len() > sub.pending_peak {
                                sub.pending_peak = sub.pending.len();
                            }
                            let since = *sub.pending_since.get_or_insert(now);
                            // A direct subscriber whose HTTP response is not on the
                            // wire yet cannot take **any** frame — that is not a
                            // client that failed to keep up, so it must not be
                            // skipped past (it would lose the very beginning of the
                            // stream, PSI included).
                            let writable = sub.direct_ready || !sub.direct;

                            // Phase 1 — classify (runs until it latches).
                            //
                            // The distinction that matters: a client that is
                            // **reading** yet still cannot clear a quarter of its
                            // backlog peak is structurally too slow and will never
                            // catch up (the field case: a ~7 Mbps client path for a
                            // ~10 Mbps channel). A client that is **not reading at
                            // all** is merely stalled — a player priming its buffer,
                            // a WiFi gap — and must *not* be skipped past: it will
                            // drain the backlog itself once it resumes, so it is
                            // given the benefit of the doubt and bounded only by
                            // `PENDING_FRAMES_MAX`. Classifying a stalled client is
                            // what turned "one short stall" into lost content in the
                            // e2e `deep` shape.
                            if writable
                                && !sub.live_track
                                && now.duration_since(since) >= CATCHUP_GRACE
                            {
                                let progressed = sub.pending.len() * CATCHUP_PROGRESS_DEN
                                    < sub.pending_peak * CATCHUP_PROGRESS_NUM;
                                let reading = sub.frames_sent > sub.grace_prev_frames_sent;
                                if progressed || !reading {
                                    // Catching up, or simply not reading: not a
                                    // verdict. A just-resumed client needs a full
                                    // window to show progress, hence the reset.
                                    sub.slow_windows = 0;
                                } else {
                                    sub.slow_windows = sub.slow_windows.saturating_add(1);
                                    if sub.slow_windows >= GRACE_WINDOWS_TO_CLASSIFY {
                                        sub.live_track = true;
                                        warn!(
                                            "subscriber #{}: client is reading but cannot drain the \
                                             hand-over backlog ({} frames left of a {} peak after {} \
                                             windows of {} ms, sent {} frames so far) — switching it \
                                             to live-edge tracking: the backlog stays near {} frames \
                                             from now on and the excess is skipped on decodable \
                                             frames only",
                                            sub.id,
                                            sub.pending.len(),
                                            sub.pending_peak,
                                            sub.slow_windows,
                                            CATCHUP_GRACE.as_millis(),
                                            sub.frames_sent,
                                            LIVE_TARGET_FRAMES
                                        );
                                    }
                                }
                                sub.pending_since = Some(now);
                                sub.pending_peak = sub.pending.len();
                                sub.grace_prev_frames_sent = sub.frames_sent;
                            }

                            // Phase 2 — keep a permanently-behind client near live.
                            if writable
                                && sub.live_track
                                && sub.pending.len() > LIVE_HIGH_WATER_FRAMES
                            {
                                let throttled = sub
                                    .last_skip_at
                                    .map(|t| now.duration_since(t) < LIVE_SKIP_MIN_INTERVAL)
                                    .unwrap_or(false);
                                if !throttled {
                                    sub.pending.make_contiguous();
                                    let cut = live_skip_len(
                                        sub.pending.as_slices().0,
                                        LIVE_TARGET_FRAMES,
                                        LIVE_SKIP_RA_SEARCH,
                                    );
                                    // Rate-limit the **attempt**, not just the success:
                                    // when no decodable frame is in range the scan
                                    // would otherwise run again on every received
                                    // frame (~836/s), walking up to
                                    // `LIVE_SKIP_RA_SEARCH` frames each time — real
                                    // CPU on a router, for a result that cannot change
                                    // until more frames arrive.
                                    sub.last_skip_at = Some(now);
                                    if let Some(cut) = cut {
                                        let behind = sub.pending.len();
                                        let first_seq = sub.pending.front().map(|(s, _)| s.seq);
                                        let ms = cut as u64 * 1000 / 1100;
                                        for _ in 0..cut {
                                            sub.pending.pop_front();
                                            sub.pending_dropped =
                                                sub.pending_dropped.saturating_add(1);
                                        }
                                        pending_dropped_batch =
                                            pending_dropped_batch.saturating_add(cut as u64);
                                        sub.live_skips = sub.live_skips.saturating_add(1);
                                        // First few skips, then every 20th: a client
                                        // that is permanently behind skips for hours,
                                        // and one line per skip would drown the log.
                                        if sub.live_skips <= 3 || sub.live_skips % 20 == 0 {
                                            info!(
                                                "subscriber #{}: live-edge skip #{} — client was {} \
                                                 frames behind live, skipped {} frames (≈{} ms, from \
                                                 seq {:?}) onto a decodable frame, keeping {}",
                                                sub.id,
                                                sub.live_skips,
                                                behind,
                                                cut,
                                                ms,
                                                first_seq,
                                                sub.pending.len()
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    // Single-viewer fast path: hand the frame straight to the
                    // dup'd client socket (one non-blocking send) instead of
                    // the pipe, eliminating the per-datagram splice-thread wake.
                    //
                    // Backpressure **defers** the frame (and any partial write is
                    // resumed from where the wire stopped) instead of discarding
                    // it: a momentarily full client socket is not a reason to put
                    // a hole in the viewer's picture, and it is exactly the
                    // "frames drop every so often, for no visible reason" that a
                    // 0.34 MB send buffer plus a drop-on-EAGAIN policy produced
                    // in the field.
                    let sent_before = sub.frames_sent;
                    let pending_before = sub.pending_dropped;
                    let stalls_before = sub.pending_stalls;
                    let rewritten = (sub.ts_shift != 0 || sub.continuity.is_some()).then(|| {
                        let mut outbound = shift_ts_timestamps(frame, sub.ts_shift);
                        if let Some(continuity) = sub.continuity.as_mut() {
                            continuity.repair(&mut outbound);
                        }
                        outbound
                    });
                    let outbound = rewritten.as_deref().unwrap_or(frame);
                    let outcome = sub.write_frame(outbound, now, zombie_after);
                    match outcome {
                        WriteOutcome::Dead => dropped.push(sub.id),
                        WriteOutcome::Written => {
                            diag_sent = diag_sent.saturating_add(1);
                        }
                        WriteOutcome::Dropped | WriteOutcome::Short(_) => {
                            // `Short(n)`: n bytes are already on the wire and the
                            // frame continues from there — the rest must go out
                            // before anything else, or the client's 188-byte TS
                            // alignment shifts for the remainder of the stream.
                            let already = match outcome {
                                WriteOutcome::Short(n) => n,
                                _ => 0,
                            };
                            diag_backpressure = diag_backpressure.saturating_add(1);
                            if !sub.defer_frame(stamp, outbound, already, now, zombie_after) {
                                dropped.push(sub.id);
                            }
                            diag_sent = diag_sent.saturating_add(sub.frames_sent - sent_before);
                            pending_dropped_batch = pending_dropped_batch
                                .saturating_add(sub.pending_dropped - pending_before);
                            pending_stalls_batch = pending_stalls_batch
                                .saturating_add(sub.pending_stalls - stalls_before);
                        }
                    }
                }
                if !dropped.is_empty() {
                    let before = st.subscribers.len();
                    // A reaped subscriber that lived shorter than
                    // PROBE_VIEW_LIFETIME is a channel-list probe / wall tile
                    // (client closed almost immediately), not a viewer: it must
                    // keep getting the short drain window, otherwise a scan
                    // storm would hold hundreds of joins.
                    let probe = st
                        .subscribers
                        .iter()
                        .filter(|s| dropped.contains(&s.id))
                        .all(|s| s.attached_at.elapsed() < PROBE_VIEW_LIFETIME);
                    st.subscribers.retain(|s| !dropped.contains(&s.id));
                    let after = st.subscribers.len();
                    st.dropped_subs_total = st
                        .dropped_subs_total
                        .saturating_add((before - after) as u64);
                    // This path empties the channel exactly like the drop path
                    // does, so it must start the drain window too — omitting it
                    // left the join held forever (see
                    // `start_drain_if_last_viewer_left`).
                    let drain_started = start_drain_if_last_viewer_left(
                        &mut *st,
                        channel.leave_delay_ms.load(Ordering::Relaxed),
                        probe,
                    );
                    drop(st);
                    // Release the global subscription counter for each reaped sub.
                    if let Some(reg) = channel.registry.upgrade() {
                        reg.active_subs.fetch_sub(before - after, Ordering::Relaxed);
                    }
                    warn!(
                        "channel {}:{} dropped {} slow/dead subscriber(s) ({} → {})",
                        key.mcast_ip,
                        key.port,
                        dropped.len(),
                        before,
                        after
                    );
                    if drain_started {
                        info!(
                            "channel {}:{} draining (last subscriber reaped{}, {} ms)",
                            key.mcast_ip,
                            key.port,
                            if probe { " as probe" } else { " as slow/dead" },
                            if probe {
                                PROBE_DRAIN.as_millis()
                            } else {
                                channel.leave_delay_ms.load(Ordering::Relaxed) as u128
                            }
                        );
                    }
                }
            }
        }
    }

    // Per-channel loss attribution at teardown. The periodic `DIAG_INTERVAL` (10 s)
    // line never fires for a zap-happy session — every channel in the 2026-10-04
    // field log lived 6–8 s — so the one moment every channel *does* pass through is
    // where the counters have to be reported. Without this, "the group lost packets"
    // and "the engine discarded them" stay indistinguishable in the field.
    info!(
        "channel {}:{} rx thread exiting — reorder window: loss {} (gaps the window stepped over: \
         kernel/network drops or a sequence restart), recovered {} (out-of-order rescued), \
         slot_recycles {}",
        key.mcast_ip, key.port, reorder.lost, reorder.reordered, reorder.recycled
    );
}

/// Parse the RTP payload range (12B header + CSRC + extension + padding).
fn rtp_payload(pkt: &[u8]) -> Option<(usize, usize)> {
    if pkt.len() < 12 || (pkt[0] & 0xC0) != 0x80 {
        return None;
    }
    let mut start = 12 + (((pkt[0] & 0x0F) as usize) * 4); // CSRC
    if (pkt[0] & 0x10) != 0 && start + 4 <= pkt.len() {
        let ext_len = u16::from_be_bytes([pkt[start + 2], pkt[start + 3]]) as usize;
        start += 4 + ext_len * 4;
    }
    let mut end = pkt.len();
    if (pkt[0] & 0x20) != 0 && pkt.len() > start {
        end = end.saturating_sub(pkt[pkt.len() - 1] as usize);
    }
    Some((start, end))
}

/// Public view of the RTP payload parser, so unicast relays (the Web API
/// `/rtsp/*` proxy) strip headers with exactly the multicast path's rules
/// instead of re-implementing them (v10 backlog T-06).
pub fn rtp_payload_range(packet: &[u8]) -> Option<(usize, usize)> {
    rtp_payload(packet)
}

/// Strip the RTP header from one datagram payload when it looks like RTP v2,
/// returning the MPEG-TS payload; non-RTP input is returned unchanged. This is
/// the same per-datagram decision the multicast rx thread makes.
pub fn strip_rtp_payload(payload: &[u8]) -> &[u8] {
    if payload.len() >= 12 && (payload[0] & 0xC0) == 0x80 {
        if let Some((start, end)) = rtp_payload(payload) {
            if end > start && end <= payload.len() {
                return &payload[start..end];
            }
        }
    }
    payload
}

/// TS payload of a datagram on the **FCC unicast** path, or `None` when the
/// datagram carries no usable media.
///
/// Content-first, exactly like [`classify_datagram`]: RTP whose payload is
/// 188-aligned MPEG-TS, else a datagram that is itself MPEG-TS. The multicast rx
/// thread has had this gate since T-05; the unicast path used to forward every
/// non-RTCP datagram verbatim (RTP header stripped, nothing else checked), which
/// is how control/garbage bytes end up inside the client's stream and the player
/// gives up a second later.
pub fn fcc_media_payload(data: &[u8]) -> Option<&[u8]> {
    if let Some((s, e)) = rtp_payload(data).filter(|(s, e)| e > s) {
        let payload = &data[s..e];
        if looks_like_mpegts(payload) {
            return Some(payload);
        }
    }
    if looks_like_mpegts(data) {
        return Some(data);
    }
    None
}

impl Channel {
    fn new(
        key: ChannelKey,
        cfg: ChannelCfg,
        leave_delay_ms: Arc<AtomicU64>,
        registry: Weak<ChannelRegistry>,
    ) -> Self {
        let gop_cap = cfg.snapshot.gop_cap_bytes();
        Self {
            key,
            cfg,
            leave_delay_ms,
            state: Mutex::new(ChannelState {
                lifecycle: Lifecycle::Joining,
                udp_fd: None,
                subscribers: Vec::new(),
                drain_until: None,
                mode: ChannelMode::Unknown,
                packets_total: 0,
                bytes_total: 0,
                dropped_subs_total: 0,
                last_data_at: None,
                last_reason: None,
                mode_switches_total: 0,
                probe_drops_total: 0,
                late_drops_total: 0,
                reorder_recovered_total: 0,
                reorder_lost_total: 0,
                reorder_recycled_total: 0,
                recv_buffer_effective: 0,
                fec_packets_total: 0,
                fec_recovered_total: 0,
                pending_drops_total: 0,
                pending_stalls_total: 0,
                stream_kbps: 0,
                fcc_phase: 0,
                fcc: Arc::new(FccTraffic::default()),
                gop: GopCache::new(gop_cap),
            }),
            state_cond: Condvar::new(),
            stop: AtomicBool::new(false),
            created_at: std::time::Instant::now(),
            registry,
        }
    }

    fn is_dying(&self) -> bool {
        self.state.lock().unwrap().lifecycle == Lifecycle::Dying
    }

    /// Remove one subscriber; if it was the last, start the drain window
    /// (via [`start_drain_if_last_viewer_left`], shared with the rx thread's
    /// reap path). Decrements the registry's global subscription counter.
    ///
    /// Short-lived (probe) connections release the IGMP join after 1 s so a
    /// player scanning hundreds of channels does not hold hundreds of joins
    /// against the ONT's concurrent-multicast limit; real viewers keep the
    /// full `leave_delay` so an immediate re-zap hits the cached join.
    fn remove_subscriber(&self, sub_id: u64) {
        let mut removed = false;
        {
            let mut st = self.state.lock().unwrap();
            let before = st.subscribers.len();
            let probe = st
                .subscribers
                .iter()
                .find(|s| s.id == sub_id)
                .map(|s| s.attached_at.elapsed() < PROBE_VIEW_LIFETIME)
                .unwrap_or(false);
            st.subscribers.retain(|s| s.id != sub_id);
            removed = st.subscribers.len() != before;
            if removed
                && start_drain_if_last_viewer_left(
                    &mut *st,
                    self.leave_delay_ms.load(Ordering::Relaxed),
                    probe,
                )
            {
                if probe {
                    info!(
                        "channel {}:{} probe left; short drain ({} ms)",
                        self.key.mcast_ip,
                        self.key.port,
                        PROBE_DRAIN.as_millis()
                    );
                } else {
                    info!(
                        "channel {}:{} draining (last viewer left)",
                        self.key.mcast_ip, self.key.port
                    );
                }
            }
        }
        if removed {
            if let Some(reg) = self.registry.upgrade() {
                reg.active_subs.fetch_sub(1, Ordering::Relaxed);
                crate::live_rev::bump();
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if self
            .done
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.channel.remove_subscriber(self.sub_id);
        }
    }
}

/// True when at least one subscriber is attached and waiting for data (i.e.
/// the channel is Active with a non-empty subscriber list). The stale-join
/// refresh only fires then — re-joining an empty channel nobody is waiting
/// on would only add IGMP churn to a scan storm.
fn channel_has_waiting_subscriber(channel: &Arc<Channel>) -> bool {
    let st = channel.state.lock().unwrap();
    st.lifecycle == Lifecycle::Active && !st.subscribers.is_empty()
}

/// Only refresh while few channels are joined. When hundreds of channels are
/// joined at once, a channel without data is almost certainly beyond the
/// ONT/operator's concurrent-forwarding cap, and another IGMP report is pure
/// churn (observed: 1242 refreshes recovered 3 channels; only 8 channels
/// could deliver data simultaneously while 393 were joined).
fn channel_count_within_refresh_limit(channel: &Arc<Channel>) -> bool {
    match channel.registry.upgrade() {
        Some(reg) => reg.channel_count() <= REFRESH_JOINED_LIMIT,
        None => false,
    }
}

/// Create a non-blocking pipe pair, enlarged for burst smoothing.
fn new_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32, 0i32];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (r, w) = (fds[0], fds[1]);
    unsafe {
        // 1 MiB: the default fs.pipe-max-size cap, non-fatal if denied.
        let sz: libc::c_int = 1024 * 1024;
        libc::fcntl(r, libc::F_SETPIPE_SZ, sz);
        libc::fcntl(w, libc::F_SETPIPE_SZ, sz);
        libc::fcntl(r, libc::F_SETFL, libc::O_NONBLOCK);
        libc::fcntl(w, libc::F_SETFL, libc::O_NONBLOCK);
    }
    Ok((unsafe { OwnedFd::from_raw_fd(r) }, unsafe {
        OwnedFd::from_raw_fd(w)
    }))
}

/// Join a multicast group; returns a raw **non-blocking** UDP socket fd plus the
/// receive-buffer size the kernel actually granted (for `/api/diag`).
/// Mirrors the proven v0.1.x semantics (bind multicast IP + ip_mreqn).
fn join_multicast_raw(
    multicast_ip: Ipv4Addr,
    port: u16,
    interface_name: Option<String>,
    recv_buffer_size: u32,
    multicast_ttl: u32,
) -> io::Result<(OwnedFd, u64)> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    // SO_REUSEADDR lets a second socket bind the same multicast (ip, port)
    // while the first is still open. The stale-join refresh in the rx thread
    // creates the replacement socket *before* closing the old one; without
    // this, every refresh failed with EADDRINUSE and stuck channels never
    // recovered (observed: 45/45 'Address in use' refresh failures).
    let reuse: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            &reuse as *const _ as *const libc::c_void,
            std::mem::size_of_val(&reuse) as libc::socklen_t,
        );
    }

    // Receive buffer: ask for the configured size **uncapped** and read back what
    // the kernel actually granted. `net.core.rmem_max` caps a plain `SO_RCVBUF`
    // at ~208 KB on a stock router (measured 0.31 MB effective for a 16 MB
    // request on the harness), and this buffer is the only thing absorbing the
    // time the rx thread is not reading — a 0.3 MB buffer at 9.37 Mbps is 250 ms.
    let (got, forced) =
        match crate::iface::set_socket_buffer(fd, crate::iface::BufferKind::Recv, recv_buffer_size)
        {
            Ok(v) => v,
            Err(e) => {
                warn!("SO_RCVBUF on the multicast socket failed: {}", e);
                (0, false)
            }
        };
    crate::iface::log_socket_buffer(
        &format!("multicast {}:{}", multicast_ip, port),
        crate::iface::BufferKind::Recv,
        recv_buffer_size,
        got,
        forced,
    );

    // Bind to the multicast IP (the classic IPTV idiom — rtp2httpd does it too).
    // Some kernels reject a bind to a multicast address with EADDRNOTAVAIL even
    // though the membership join itself works (WSL1's lxcore, and some
    // containers). Falling back to INADDR_ANY keeps the stream alive there: it
    // is the `IP_ADD_MEMBERSHIP` below that filters the datagrams, the group
    // bind is only an extra socket-level filter.
    let bind_to = |addr: Ipv4Addr| -> io::Result<()> {
        let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = port.to_be();
        sin.sin_addr.s_addr = u32::from(addr).to_be();
        let ret = unsafe {
            libc::bind(
                fd,
                &sin as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    if let Err(e) = bind_to(multicast_ip) {
        warn!(
            "bind to multicast address {}:{} failed ({}), falling back to INADDR_ANY \
             (the IGMP membership still filters the group)",
            multicast_ip, port, e
        );
        if let Err(e) = bind_to(Ipv4Addr::UNSPECIFIED) {
            unsafe { libc::close(fd) };
            return Err(e);
        }
    }

    // Interface index by name.
    let iface_index: libc::c_int = interface_name
        .as_deref()
        .and_then(|n| {
            let c = std::ffi::CString::new(n).ok()?;
            let idx = unsafe { libc::if_nametoindex(c.as_ptr()) };
            if idx == 0 {
                None
            } else {
                Some(idx as libc::c_int)
            }
        })
        .unwrap_or(0);

    #[repr(C)]
    struct ip_mreqn {
        imr_multiaddr: libc::in_addr,
        imr_address: libc::in_addr,
        imr_ifindex: libc::c_int,
    }
    let mreqn = ip_mreqn {
        imr_multiaddr: libc::in_addr {
            s_addr: u32::from(multicast_ip).to_be(),
        },
        imr_address: libc::in_addr {
            s_addr: libc::INADDR_ANY,
        },
        imr_ifindex: iface_index,
    };
    let ret = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_ADD_MEMBERSHIP,
            &mreqn as *const _ as *const libc::c_void,
            std::mem::size_of::<ip_mreqn>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        let first = io::Error::last_os_error();
        // `ip_mreqn` (12 bytes, interface by index) is the Linux spelling, but
        // some stacks reject it with EINVAL — WSL1's lxcore does, which made
        // multicast unreceivable there. Retry with the classic 8-byte `ip_mreq`
        // (interface by **address**): the same membership, portably spelled, and
        // the router accepts either.
        #[repr(C)]
        struct ip_mreq {
            imr_multiaddr: libc::in_addr,
            imr_interface: libc::in_addr,
        }
        let iface_addr = interface_name
            .as_deref()
            .and_then(crate::iface::ipv4_of)
            .unwrap_or(Ipv4Addr::UNSPECIFIED);
        let mreq = ip_mreq {
            imr_multiaddr: libc::in_addr {
                s_addr: u32::from(multicast_ip).to_be(),
            },
            imr_interface: libc::in_addr {
                s_addr: u32::from(iface_addr).to_be(),
            },
        };
        let ret2 = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_ADD_MEMBERSHIP,
                &mreq as *const _ as *const libc::c_void,
                std::mem::size_of::<ip_mreq>() as libc::socklen_t,
            )
        };
        if ret2 < 0 {
            let e = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(io::Error::new(
                e.kind(),
                format!(
                    "IP_ADD_MEMBERSHIP {}:{} failed: {} (ip_mreqn form: {})",
                    multicast_ip, port, e, first
                ),
            ));
        }
        warn!(
            "IP_ADD_MEMBERSHIP {}:{} via ip_mreqn failed ({}), joined with the classic \
             ip_mreq form on {}",
            multicast_ip, port, first, iface_addr
        );
    }

    let ttl: libc::c_int = multicast_ttl as libc::c_int;
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_TTL,
            &ttl as *const _ as *const libc::c_void,
            std::mem::size_of_val(&ttl) as libc::socklen_t,
        );
    }
    // IP_MULTICAST_LOOP is deliberately **not** cleared here. It governs whether
    // multicast *this socket sends* is looped back, and this socket is
    // receive-only — on Linux the call is a no-op, but WSL1's lxcore reads it as
    // "this socket does not accept looped-back multicast", which silently kills
    // every local source (the e2e harness could join the group and still receive
    // nothing). Nothing is sent from here, so the setting has no use anyway.

    // Non-blocking for poll-driven rx.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }

    Ok((unsafe { OwnedFd::from_raw_fd(fd) }, got))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtp_payload_strips_basic_header() {
        let mut pkt = [0u8; 1328];
        pkt[0] = 0x80; // RTP v2, no CSRC/ext/padding
        let (s, e) = rtp_payload(&pkt).unwrap();
        assert_eq!(s, 12);
        assert_eq!(e, 1328);
    }

    #[test]
    fn rtp_payload_handles_csrc_and_padding() {
        let mut pkt = vec![0u8; 128];
        pkt[0] = 0x80 | 0x02; // 2 CSRC words → header 12 + 8 = 20
        pkt[0] |= 0x20; // padding flag
        let pad = 4usize;
        let n = pkt.len();
        pkt[n - 1] = pad as u8;
        let (s, e) = rtp_payload(&pkt).unwrap();
        assert_eq!(s, 20);
        assert_eq!(e, n - pad);
    }

    #[test]
    fn rtp_payload_rejects_non_rtp() {
        assert!(rtp_payload(&[0x47; 188]).is_none());
    }

    /// The Active → Draining transition is the single guard that keeps the
    /// "a joined channel always has a viewer" invariant (see
    /// `start_drain_if_last_viewer_left`): it may only fire from `Active` with
    /// an empty subscriber list, and never re-arm an in-flight drain.
    fn empty_state(lifecycle: Lifecycle) -> ChannelState {
        ChannelState {
            lifecycle,
            udp_fd: None,
            subscribers: Vec::new(),
            drain_until: None,
            mode: ChannelMode::Unknown,
            packets_total: 0,
            bytes_total: 0,
            dropped_subs_total: 0,
            last_data_at: None,
            last_reason: None,
            mode_switches_total: 0,
            probe_drops_total: 0,
            late_drops_total: 0,
            reorder_recovered_total: 0,
            reorder_lost_total: 0,
            reorder_recycled_total: 0,
            recv_buffer_effective: 0,
            fec_packets_total: 0,
            fec_recovered_total: 0,
            pending_drops_total: 0,
            pending_stalls_total: 0,
            stream_kbps: 0,
            fcc_phase: 0,
            fcc: Arc::new(FccTraffic::default()),
            gop: GopCache::default(),
        }
    }

    /// The snapshot I-frame cache: opens at a random-access frame, keeps the head
    /// when the budget is spent, and hands the decoder the PSI it needs in front.
    #[test]
    fn gop_cache_keeps_the_newest_iframe_and_prepends_psi() {
        fn frame(pid: u16, ra: bool, packets: usize) -> Vec<u8> {
            let mut v = vec![0u8; TS_PACKET_SIZE * packets];
            for p in v.chunks_exact_mut(TS_PACKET_SIZE) {
                p[0] = 0x47;
                p[1] = 0x40 | ((pid >> 8) as u8 & 0x1F); // PUSI + PID high bits
                p[2] = (pid & 0xFF) as u8;
                if ra {
                    p[3] = 0x30; // adaptation field + payload
                    p[4] = 1; // adaptation_field_length
                    p[5] = 0x40; // random_access_indicator
                } else {
                    p[3] = 0x10; // payload only
                }
            }
            v
        }
        // A PAT: PID 0 + section start, i.e. exactly what a decoder needs to find
        // the program map before the IDR.
        let mut pat = vec![0u8; TS_PACKET_SIZE];
        pat[0] = 0x47;
        pat[1] = 0x40;
        pat[2] = 0x00;
        pat[3] = 0x10;
        pat[4] = 0x00; // pointer_field
        pat[5] = 0x00; // table_id = PAT

        let mut c = GopCache::new(4 * TS_PACKET_SIZE);
        // Mid-GOP frames before any IDR are not decodable: nothing is buffered.
        c.feed(&frame(0x100, false, 2));
        assert!(c.is_empty() && c.blob().is_none());
        // The IDR opens the window…
        c.feed(&frame(0x100, true, 1));
        assert_eq!(c.len(), TS_PACKET_SIZE);
        // …following frames join it…
        c.feed(&frame(0x100, false, 2));
        assert_eq!(c.len(), 3 * TS_PACKET_SIZE);
        // …until the budget is spent: the head (the IDR) is kept, the tail dropped.
        c.feed(&frame(0x100, false, 2));
        assert_eq!(c.len(), 3 * TS_PACKET_SIZE);
        // A newer IDR replaces the window.
        c.feed(&frame(0x100, true, 1));
        assert_eq!(c.len(), TS_PACKET_SIZE);
        // PSI is prepended (continuity counter advanced).
        let mut with_psi = GopCache::new(8 * TS_PACKET_SIZE);
        with_psi.feed(&pat);
        with_psi.feed(&frame(0x100, true, 1));
        let blob = with_psi.blob().expect("a decodable window");
        assert_eq!(blob.len(), 2 * TS_PACKET_SIZE);
        assert_eq!(blob[0], 0x47);
        assert_eq!(blob[5], 0x00, "the injected packet is the PAT");
        // A disabled cache stays empty and costs nothing.
        let mut off = GopCache::new(0);
        off.feed(&frame(0x100, true, 1));
        assert!(off.is_empty() && off.blob().is_none());
    }

    #[test]
    fn drain_starts_only_from_active_with_no_viewers() {
        for lifecycle in [Lifecycle::Joining, Lifecycle::Draining, Lifecycle::Dying] {
            let mut st = empty_state(lifecycle);
            assert!(
                !start_drain_if_last_viewer_left(&mut st, 10_000, false),
                "{:?} must not start a drain",
                lifecycle
            );
            assert_eq!(st.lifecycle, lifecycle);
            assert!(st.drain_until.is_none());
        }

        let mut st = empty_state(Lifecycle::Active);
        assert!(start_drain_if_last_viewer_left(&mut st, 10_000, false));
        assert_eq!(st.lifecycle, Lifecycle::Draining);
        let window = st
            .drain_until
            .unwrap()
            .saturating_duration_since(Instant::now());
        assert!(window > Duration::from_secs(9) && window <= Duration::from_secs(10));
    }

    #[test]
    fn drain_window_is_short_for_probe_connections() {
        let mut st = empty_state(Lifecycle::Active);
        assert!(start_drain_if_last_viewer_left(&mut st, 10_000, true));
        let window = st
            .drain_until
            .unwrap()
            .saturating_duration_since(Instant::now());
        assert!(
            window <= PROBE_DRAIN,
            "probe drain must stay short ({} ms), got {:?}",
            PROBE_DRAIN.as_millis(),
            window
        );
    }

    // --- T-00: unified source-plane diagnostics vocabulary ---------------

    /// The verdict vocabulary must be derivable from lifecycle + data recency
    /// alone, and must never claim `ok` for a channel that is not delivering.
    #[test]
    fn verdict_tracks_lifecycle_and_data_recency() {
        let now = Instant::now();
        // Not yet joined / no datagram forwarded yet → "starting", never "ok".
        assert_eq!(verdict_of(Lifecycle::Joining, None, now), "starting");
        assert_eq!(verdict_of(Lifecycle::Active, None, now), "starting");
        // Fresh data → ok.
        assert_eq!(verdict_of(Lifecycle::Active, Some(now), now), "ok");
        assert_eq!(
            verdict_of(
                Lifecycle::Active,
                Some(now - (VERDICT_STALLED_AFTER - Duration::from_millis(1))),
                now
            ),
            "ok"
        );
        // Silent past the threshold → stalled (not fatal, not ok).
        assert_eq!(
            verdict_of(Lifecycle::Active, Some(now - VERDICT_STALLED_AFTER), now),
            "stalled"
        );
        // Draining/dying are terminal states from the viewer's perspective.
        assert_eq!(verdict_of(Lifecycle::Draining, Some(now), now), "ended");
        assert_eq!(verdict_of(Lifecycle::Dying, None, now), "ended");
    }

    /// `last_reason` is populated by the drain entry point so a `draining` row
    /// explains itself (viewer-driven vs probe-driven window).
    #[test]
    fn drain_sets_diagnostic_reason() {
        let mut st = empty_state(Lifecycle::Active);
        assert!(start_drain_if_last_viewer_left(&mut st, 10_000, false));
        assert_eq!(st.last_reason.as_deref(), Some("last viewer left"));

        let mut st = empty_state(Lifecycle::Active);
        assert!(start_drain_if_last_viewer_left(&mut st, 10_000, true));
        assert_eq!(st.last_reason.as_deref(), Some("probe left (short drain)"));
    }

    /// `upstream_sessions` must report the held IGMP join, not the presence of
    /// the fd in the state: the rx thread takes the fd while streaming.
    #[test]
    fn upstream_sessions_follows_lifecycle_not_fd_presence() {
        // Streaming: fd lives in the rx thread, join is held.
        assert_eq!(upstream_sessions_of(Lifecycle::Active, false), 1);
        assert_eq!(upstream_sessions_of(Lifecycle::Draining, false), 1);
        // Join completed but the rx thread has not started: fd still in state.
        assert_eq!(upstream_sessions_of(Lifecycle::Joining, true), 1);
        // Join still in flight (no fd yet) and already torn down: no session.
        assert_eq!(upstream_sessions_of(Lifecycle::Joining, false), 0);
        assert_eq!(upstream_sessions_of(Lifecycle::Dying, true), 0);
    }

    // --- T-05: content-validated mode probe ------------------------------

    fn bare_ts(packets: usize) -> Vec<u8> {
        let mut v = vec![0u8; packets * TS_PACKET_SIZE];
        for p in 0..packets {
            v[p * TS_PACKET_SIZE] = TS_SYNC_BYTE;
        }
        v
    }

    fn rtp_wrapped_ts(packets: usize) -> Vec<u8> {
        let mut v = vec![0u8; 12 + packets * TS_PACKET_SIZE];
        v[0] = 0x80; // RTP v2, no CSRC/ext/padding
        for p in 0..packets {
            v[12 + p * TS_PACKET_SIZE] = TS_SYNC_BYTE;
        }
        v
    }

    #[test]
    fn looks_like_mpegts_checks_alignment_and_sync_bytes() {
        assert!(looks_like_mpegts(&bare_ts(7)));
        assert!(looks_like_mpegts(&bare_ts(1)));
        // Not 188-aligned → reject (a player's demuxer would desync).
        let mut short = bare_ts(2);
        short.truncate(200);
        assert!(!looks_like_mpegts(&short));
        // No sync byte at the start → reject.
        let mut bad = bare_ts(3);
        bad[0] = 0x00;
        assert!(!looks_like_mpegts(&bad));
        // Sync byte lost mid-datagram → reject (sampling catches it).
        let mut mid = bare_ts(3);
        mid[TS_PACKET_SIZE] = 0x12;
        assert!(!looks_like_mpegts(&mid));
        // Too small to be a packet.
        assert!(!looks_like_mpegts(&[TS_SYNC_BYTE; 16]));
        assert!(!looks_like_mpegts(&[]));
    }

    #[test]
    fn classify_prefers_content_over_first_byte() {
        // Bare TS → RawTs, no strip range.
        assert_eq!(classify_datagram(&bare_ts(7)).0, ChannelMode::RawTs);
        // RTP carrying TS → Rtp with the payload range after the 12-byte header.
        let pkt = rtp_wrapped_ts(7);
        let (mode, range) = classify_datagram(&pkt);
        assert_eq!(mode, ChannelMode::Rtp);
        assert_eq!(range, Some((12, pkt.len())));
    }

    #[test]
    fn late_or_duplicate_rtp_sequences_are_dropped() {
        // In order → forward.
        assert!(!rtp_seq_is_late(1000, 1001));
        assert!(!rtp_seq_is_late(1000, 1500));
        // Duplicate and out-of-order stragglers → drop.
        assert!(rtp_seq_is_late(1000, 1000));
        assert!(rtp_seq_is_late(1000, 999));
        assert!(rtp_seq_is_late(1000, 500));
        // Wrap-around: 65535 → 0 → 1 must keep flowing forward.
        assert!(!rtp_seq_is_late(65535, 0));
        assert!(!rtp_seq_is_late(65535, 1));
        assert!(rtp_seq_is_late(0, 65535));
        // Half the space away is "behind" by the signed-difference rule; a jump
        // that large means a stream restart, which the caller resets on.
        assert!(rtp_seq_is_late(0, 40000));
        assert!(!rtp_seq_is_late(0, 30000));
    }

    /// PSI builders for the cache tests: a PAT naming program 1 → `pmt_pid`, and
    /// a PMT on that PID. Both are structurally complete enough for the parser
    /// (sync byte, PUSI, payload, pointer field, table header).
    fn pat_packet(cc: u8, pmt_pid: u16) -> Vec<u8> {
        let mut p = vec![0xFFu8; TS_PACKET_SIZE];
        p[0] = 0x47;
        p[1] = 0x40; // PUSI, PID = 0
        p[2] = 0x00;
        p[3] = 0x10 | (cc & 0x0F);
        p[4] = 0x00; // pointer_field
        let t = 5;
        p[t] = 0x00; // table_id = PAT
        p[t + 1] = 0xB0;
        p[t + 2] = 0x0D;
        p[t + 3] = 0x00;
        p[t + 4] = 0x01;
        p[t + 5] = 0xC1;
        p[t + 8] = 0x00;
        p[t + 9] = 0x01; // program_number = 1
        p[t + 10] = 0xE0 | ((pmt_pid >> 8) as u8 & 0x1F);
        p[t + 11] = pmt_pid as u8;
        p
    }

    fn pmt_packet(cc: u8, pid: u16) -> Vec<u8> {
        let mut p = vec![0xFFu8; TS_PACKET_SIZE];
        p[0] = 0x47;
        p[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        p[2] = pid as u8;
        p[3] = 0x10 | (cc & 0x0F);
        p[4] = 0x00;
        p[5] = 0x02; // table_id = PMT
        p
    }

    #[test]
    fn psi_kind_finds_the_pat_and_the_pmt_it_names() {
        let pat = pat_packet(3, 0x0100);
        assert_eq!(psi_kind(&pat, None), Some(PsiKind::Pat));
        assert_eq!(pat_pmt_pid(&pat), Some(0x0100));
        let pmt = pmt_packet(7, 0x0100);
        assert_eq!(psi_kind(&pmt, Some(0x0100)), Some(PsiKind::Pmt));
        // A PMT-looking table on another PID is not this program's PMT.
        assert_eq!(psi_kind(&pmt_packet(0, 0x0200), Some(0x0100)), None);
        // Media packets are not PSI; neither is a section continuation.
        assert_eq!(psi_kind(&bare_ts(1), Some(0x0100)), None);
        let mut no_pusi = pmt.clone();
        no_pusi[1] &= !0x40;
        assert_eq!(psi_kind(&no_pusi, Some(0x0100)), None);
    }

    /// The cache is what lets a handover that lands mid-PSI-interval still start
    /// the client with a program map — and the injected packets must carry the
    /// **next** continuity counter, or the decoder drops them as duplicates.
    #[test]
    fn psi_cache_injects_pat_and_pmt_with_advanced_counters() {
        let mut cache = PsiCache::default();
        // A frame carrying PAT (cc=3) + PMT (cc=9), like the burst would.
        let mut frame = pat_packet(3, 0x0100);
        frame.extend_from_slice(&pmt_packet(9, 0x0100));
        cache.observe(&frame);
        let inject = cache.injection();
        assert_eq!(inject.len(), 2, "PAT then PMT");
        assert_eq!(inject[0][3] & 0x0F, 4, "PAT cc 3 → 4");
        assert_eq!(inject[1][3] & 0x0F, 10, "PMT cc 9 → 10");
        assert_eq!(psi_kind(&inject[0], Some(0x0100)), Some(PsiKind::Pat));
        assert_eq!(psi_kind(&inject[1], Some(0x0100)), Some(PsiKind::Pmt));
        // Wrap-around is a 4-bit counter.
        let mut wrap = PsiCache::default();
        wrap.observe(&pat_packet(15, 0x0100));
        assert_eq!(wrap.injection()[0][3] & 0x0F, 0);
        // Nothing seen → nothing to inject (the window's own PSI is used).
        assert!(PsiCache::default().injection().is_empty());
    }

    /// The reorder window: an out-of-order frame is buffered and handed over as
    /// soon as the gap fills — the difference between "reordered" and "lost".
    #[test]
    fn reorder_window_recovers_out_of_order_frames() {
        let mut w = ReorderWindow::new();
        let f = |seq: u16| -> Vec<u8> { vec![seq as u8; 8] };
        // Startup collects REORDER_INIT_COLLECT frames before delivering, so a
        // first packet that arrives out of order cannot cost the client PAT/PMT.
        for seq in 100..107u16 {
            assert!(matches!(
                w.feed(
                    RtpStamp {
                        seq,
                        ts: seq as u32
                    },
                    &f(seq)
                ),
                ReorderFeed::Buffered
            ));
        }
        let released = match w.feed(RtpStamp { seq: 107, ts: 107 }, &f(107)) {
            // `Started` (not `Released`): holding the startup batch is not a
            // reorder win, so it must not show up in the recovered counter.
            ReorderFeed::Started(v) => v,
            _ => panic!("the init batch must be released in order"),
        };
        assert_eq!(released.len(), REORDER_INIT_COLLECT);
        assert!(released.windows(2).all(|p| p[0].0.seq + 1 == p[1].0.seq));

        // In order → the caller's own frame goes out immediately (zero copy).
        assert!(matches!(
            w.feed(RtpStamp { seq: 108, ts: 108 }, &f(108)),
            ReorderFeed::Now(v) if v.is_empty()
        ));
        // Ahead by one → buffered, nothing delivered for it.
        assert!(matches!(
            w.feed(RtpStamp { seq: 110, ts: 110 }, &f(110)),
            ReorderFeed::Buffered
        ));
        // The missing one arrives: *it* goes out, and the buffered 110 follows in
        // the same call — no frame is lost to a reordered network.
        match w.feed(RtpStamp { seq: 109, ts: 109 }, &f(109)) {
            ReorderFeed::Now(follow) => {
                assert_eq!(follow.len(), 1);
                assert_eq!(follow[0].0.seq, 110);
            }
            _ => panic!("the gap filled: the buffered frame must follow"),
        }
        assert_eq!(w.lost, 0);
        // A duplicate/straggler is still dropped (that one really is useless).
        assert!(matches!(
            w.feed(RtpStamp { seq: 100, ts: 100 }, &f(100)),
            ReorderFeed::Late
        ));
    }

    /// A slot whose occupant belongs to an earlier lap must be **recycled**, not
    /// left in place: leaving it poisons the slot, so from then on `store` drops
    /// the new frame of every later lap — one frame silently lost every 32
    /// frames (~29 ms at the field's ~1100 frames/s), forever, with no counter.
    /// That is the "occasional frame drops that start after a while" the field
    /// reported. The reference releases the old buffer and reuses the slot.
    #[test]
    fn a_stale_slot_occupant_is_recycled_instead_of_dropping_new_frames() {
        let mut w = ReorderWindow::new();
        let f = |seq: u16| -> Vec<u8> { vec![seq as u8; 8] };
        for seq in 0..REORDER_INIT_COLLECT as u16 {
            w.feed(
                RtpStamp {
                    seq,
                    ts: seq as u32,
                },
                &f(seq),
            );
        }
        // A hole wider than the window: the base walks forward while the frames
        // buffered for the old lap stay behind in their slots.
        for seq in 100..(100 + REORDER_WINDOW as u16 + 4) {
            w.feed(
                RtpStamp {
                    seq,
                    ts: seq as u32,
                },
                &f(seq),
            );
        }

        // Run two more full laps and collect everything that comes out.
        let mut delivered: Vec<u16> = Vec::new();
        let start = 200u16;
        for seq in start..(start + 2 * REORDER_WINDOW as u16) {
            let frames = match w.feed(
                RtpStamp {
                    seq,
                    ts: seq as u32,
                },
                &f(seq),
            ) {
                ReorderFeed::Now(follow) => {
                    delivered.push(seq);
                    follow
                }
                ReorderFeed::Released(frames) | ReorderFeed::Started(frames) => frames,
                ReorderFeed::Buffered | ReorderFeed::Late => Vec::new(),
            };
            delivered.extend(frames.into_iter().map(|(s, _)| s.seq));
        }
        for seq in start..(start + 2 * REORDER_WINDOW as u16) {
            assert!(
                delivered.contains(&seq),
                "frame {seq} was silently dropped (poisoned slot); got {delivered:?}"
            );
        }
    }

    /// The recycle branch itself: a slot holding a frame from an earlier lap must
    /// be reused for the new frame (the reference releases the old buffer and
    /// reuses the slot). Leaving the stale occupant in place made `store` drop one
    /// frame per later lap — silently, ~29 ms apart, forever.
    #[test]
    fn store_recycles_a_slot_that_holds_an_earlier_lap() {
        let mut w = ReorderWindow::new();
        let f = |seq: u16| -> Vec<u8> { vec![seq as u8; 8] };
        let slot_of = |seq: u16| (seq & REORDER_MASK) as usize;

        w.store(RtpStamp { seq: 5, ts: 5 }, &f(5));
        assert_eq!(w.recycled, 0);
        // Same slot, one lap later: the old occupant can never become `base`
        // again, so it is recycled and the new frame is kept.
        let next_lap = 5 + REORDER_WINDOW as u16;
        w.store(
            RtpStamp {
                seq: next_lap,
                ts: next_lap as u32,
            },
            &f(next_lap),
        );
        assert_eq!(w.recycled, 1, "the stale occupant must be recycled");
        assert_eq!(
            w.slots[slot_of(next_lap)].as_ref().map(|(s, _)| s.seq),
            Some(next_lap),
            "the newer frame must win the slot"
        );
        // A duplicate of the same sequence is *not* a recycle: the first wins.
        w.store(
            RtpStamp {
                seq: next_lap,
                ts: next_lap as u32,
            },
            &f(next_lap),
        );
        assert_eq!(w.recycled, 1);
    }

    /// A hole wider than the window cannot be reordered away: the window walks
    /// its base forward, declares the missing packets lost, and resumes — the
    /// delay stays bounded (the reference's `force_flush_until`).
    #[test]
    fn reorder_window_declares_a_gap_wider_than_the_window_lost() {
        let mut w = ReorderWindow::new();
        let f = |seq: u16| -> Vec<u8> { vec![seq as u8; 8] };
        for seq in 0..8u16 {
            w.feed(
                RtpStamp {
                    seq,
                    ts: seq as u32,
                },
                &f(seq),
            );
        }
        assert_eq!(w.lost, 0);
        assert_eq!(w.reordered, 0, "the startup collect is not a reorder win");
        // base is now 8; a frame REORDER_WINDOW ahead is *not* delivered on the
        // spot (that would be an out-of-order delivery): the window steps over
        // the gap first, counting it lost.
        let far = 8u16 + REORDER_WINDOW as u16;
        assert!(matches!(
            w.feed(
                RtpStamp {
                    seq: far,
                    ts: far as u32
                },
                &f(far)
            ),
            ReorderFeed::Buffered
        ));
        assert_eq!(w.lost, 1, "the gap starts being declared lost");
        // Feeding the following packets walks the base up; the buffered frame
        // comes out in order once the base reaches it, and every slot the walk
        // steps over is counted lost instead of silently reordered.
        let mut delivered = Vec::new();
        for seq in far.wrapping_add(1)..far.wrapping_add(REORDER_WINDOW as u16) {
            let seq = seq;
            if let ReorderFeed::Released(v) = w.feed(
                RtpStamp {
                    seq,
                    ts: seq as u32,
                },
                &f(seq),
            ) {
                delivered.extend(v.into_iter().map(|(s, _)| s.seq));
            }
        }
        assert!(
            delivered.contains(&far),
            "the buffered frame is delivered in order"
        );
        assert!(w.lost >= 1);
        assert!(
            delivered.windows(2).all(|p| p[0] < p[1]),
            "releases are always in increasing order"
        );
    }

    /// The handover catch-up watchdog: a player that cannot drain ~1 MB of
    /// backlog must be given a small, decodable window near live instead of a
    /// backlog it will never finish (field: `client is 4095 frames behind and
    /// not draining … 3585 dropped so far`, picture stalled until the player
    /// gave up).
    #[test]
    fn handover_catchup_keeps_a_small_window_starting_on_a_frame_boundary() {
        fn frame(seq: u16, random_access: bool) -> (RtpStamp, Vec<u8>) {
            // The rx loop hands [`has_random_access`] the **TS payload** of the
            // datagram (RTP header already stripped), so the test frames are
            // 188-aligned TS packets.
            let mut pkt = vec![0x47u8; TS_PACKET_SIZE];
            if random_access {
                // adaptation field: afc=3, length=1, flags with bit 6 set
                pkt[3] = (pkt[3] & 0xCF) | 0x30;
                pkt[4] = 1;
                pkt[5] = 0x40;
            }
            (
                RtpStamp {
                    seq,
                    ts: seq as u32,
                },
                pkt,
            )
        }
        // Within the window: keep everything (the seamless path is untouched).
        let small: Vec<_> = (0..HANDOVER_CATCHUP_KEEP as u16)
            .map(|i| frame(i, false))
            .collect();
        assert_eq!(catchup_cut(&small, HANDOVER_CATCHUP_KEEP), 0);

        // Larger backlog without a restart point: keep exactly the window.
        let big: Vec<_> = (0..1000u16).map(|i| frame(i, false)).collect();
        assert_eq!(
            catchup_cut(&big, HANDOVER_CATCHUP_KEEP),
            1000 - HANDOVER_CATCHUP_KEEP
        );

        // A restart point inside the search window moves the cut onto it, so the
        // resumed stream starts decodable rather than mid-GOP.
        let mut with_idr = big.clone();
        let idr_at = 1000 - HANDOVER_CATCHUP_KEEP + 10;
        with_idr[idr_at] = frame(idr_at as u16, true);
        assert_eq!(catchup_cut(&with_idr, HANDOVER_CATCHUP_KEEP), idr_at);
    }

    /// The alignment must also work on a stream that carries **no** TS
    /// random-access flag — the field's operator (2026-10-04 log: `first
    /// random-access (I-frame) at NONE observed in 9014 frames`, on both hand-overs
    /// of that day), otherwise every skip lands mid-GOP and 花屏 is the result.
    #[test]
    fn idr_is_recognized_without_the_ts_random_access_flag() {
        let idr = ts_pes_frame(5, true);
        assert!(
            !has_random_access(&idr),
            "the operator's stream sets no RA flag"
        );
        assert!(
            is_idr_access_unit(&idr),
            "the payload IDR must still be found"
        );
        assert!(is_restart_frame(&idr));

        // A P-slice is not a restart point.
        let p_slice = ts_pes_frame(1, true);
        assert!(!is_idr_access_unit(&p_slice));
        assert!(!is_restart_frame(&p_slice));

        // HEVC IDR_W_RADL (type 19 → 0x26) is recognized through its own header.
        assert!(is_idr_access_unit(&ts_pes_frame(19, false)));

        // Audio PES (`stream_id` 0xC0) is never scanned for NAL start codes.
        let mut audio = ts_pes_frame(5, true);
        audio[7] = 0xC0;
        assert!(!is_idr_access_unit(&audio));

        // A packet that does not start a PES carries no NAL header to find.
        let mut mid_au = ts_pes_frame(5, true);
        mid_au[1] = 0x00;
        assert!(!is_idr_access_unit(&mid_au));
    }

    /// Field shape of the operator's 50 fps HEVC 4K bouquet: the PES opens
    /// with AUD/VPS/SPS/PPS/prefix-SEI in the first RTP datagram and the IDR
    /// NAL header only appears in a later datagram. The old per-datagram test
    /// sees neither half as a restart point.
    #[test]
    fn idr_split_across_the_pes_payload_is_reported_at_its_first_datagram() {
        let prefix = ts_pes_frame(39, false); // prefix SEI, no IDR yet
        let mut continuation = vec![0u8; TS_PACKET_SIZE];
        continuation[0] = TS_SYNC_BYTE;
        continuation[1] = 0x00; // same PID 0x21, payload only, no PUSI
        continuation[2] = 0x21;
        continuation[3] = 0x10;
        continuation[4..8].copy_from_slice(&[0, 0, 1, 0x26]); // HEVC IDR_W_RADL
        assert!(!is_restart_frame(&prefix), "IDR is beyond this datagram");
        assert!(
            !is_restart_frame(&continuation),
            "continuation is not a PES start"
        );

        let p = ts_pes_frame(1, true);
        // A real transport stream interleaves audio PES starts with the video
        // continuation packets. The audio start must not reset the video scan.
        let mut audio = ts_pes_frame(39, false);
        audio[7] = 0xC0; // audio stream id; the payload is irrelevant to the scanner
        let mut mixed = Vec::with_capacity(TS_PACKET_SIZE * 2);
        mixed.extend_from_slice(&audio);
        mixed.extend_from_slice(&continuation);
        let mut frames: Vec<(RtpStamp, Vec<u8>)> = (0..22u16)
            .map(|i| {
                (
                    RtpStamp {
                        seq: i,
                        ts: i as u32 * 1800,
                    },
                    p.clone(),
                )
            })
            .collect();
        frames[10].1 = prefix.clone();
        frames[11].1 = mixed;
        frames[20].1 = prefix;
        frames[21].1 = continuation;
        assert_eq!(restart_frame_indices(&frames), vec![10, 20]);
        assert_eq!(latest_decodable_cut(&frames), Some(20));
        assert_eq!(
            live_skip_len(&frames, 12, frames.len()),
            Some(10),
            "the cut must keep the AUD/VPS/SPS/PPS prefix, not start at the slice"
        );
    }

    /// …and every deliberate jump must then land on that payload IDR instead of
    /// cutting mid-GOP.
    #[test]
    fn skips_align_on_a_payload_idr_stream() {
        let p_slice = ts_pes_frame(1, true);
        let idr = ts_pes_frame(5, true);
        let mut frames: Vec<(RtpStamp, Vec<u8>)> = (0..1000u16)
            .map(|i| {
                (
                    RtpStamp {
                        seq: i,
                        ts: i as u32 * 3600,
                    },
                    p_slice.clone(),
                )
            })
            .collect();
        // One IDR sits inside both search windows (live skip: 700..1000; handover
        // cut: 600..800).
        frames[720].1 = idr;
        assert!(
            !has_random_access(&frames[720].1),
            "only the payload says so"
        );
        assert_eq!(
            live_skip_len(&frames, LIVE_TARGET_FRAMES, LIVE_SKIP_RA_SEARCH),
            Some(720)
        );
        assert_eq!(catchup_cut(&frames, HANDOVER_CATCHUP_KEEP), 720);
    }

    /// 2026-12-12: a held window with **any** hole is re-anchored instead of handed
    /// over — 1–47 missing TS packets were enough to corrupt a 4K frame at the
    /// seam and keep the picture broken until the next IDR.
    #[test]
    fn any_hole_makes_a_handover_window_unreachable_to_the_decoder() {
        assert!(
            !handover_window_is_holey(0, 0),
            "an unmeasured window is not a hole"
        );
        assert!(!handover_window_is_holey(1000, 1000));
        assert!(handover_window_is_holey(1000, 999));
        assert!(handover_window_is_holey(1000, 0));
    }

    #[test]
    fn salvage_keeps_only_a_complete_prefix_and_the_cached_idr_suffix() {
        let p_slice = ts_pes_frame(1, true);
        let idr = ts_pes_frame(5, true);
        let mut frames: Vec<_> = (0..40u16)
            .filter(|seq| *seq != 4 && *seq != 17)
            .map(|seq| {
                (
                    RtpStamp {
                        seq,
                        ts: seq as u32 * 3600,
                    },
                    p_slice.clone(),
                )
            })
            .collect();
        for (stamp, bytes) in &mut frames {
            if stamp.seq == 25 {
                *bytes = idr.clone();
            }
        }
        let plan = salvage_handover_window(&frames, 0, true).expect("holes are salvageable");
        // Original seq 0..3 precede the first hole. Seq 3 opens an AU whose
        // missing continuation may have been seq 4, so only seq 0..2 are
        // provably complete and safe to release before jumping to the IDR.
        assert_eq!(plan.prefix_end, 3);
        assert_eq!(
            frames[plan.tail_start.expect("IDR after last hole")].0.seq,
            25
        );
        let tail = &frames[plan.tail_start.unwrap()..];
        assert!(tail
            .windows(2)
            .all(|w| w[1].0.seq == w[0].0.seq.wrapping_add(1)));
        assert!(is_idr_access_unit(&tail[0].1));

        // A discontinuous seam invalidates the prefix but not the clean suffix.
        let seam = salvage_handover_window(&frames, 0, false).unwrap();
        assert_eq!(seam.prefix_end, 0);
        assert_eq!(seam.tail_start, plan.tail_start);

        // With no IDR after the last hole, no tail may be handed to the decoder.
        let mut no_idr = frames.clone();
        for (_, bytes) in &mut no_idr {
            *bytes = p_slice.clone();
        }
        let plan = salvage_handover_window(&no_idr, 0, true).unwrap();
        assert_eq!(plan.prefix_end, 3);
        assert_eq!(plan.tail_start, None);

        // A completely contiguous window needs no rescue.
        let contiguous: Vec<_> = (0..20u16)
            .map(|seq| {
                (
                    RtpStamp {
                        seq,
                        ts: seq as u32 * 3600,
                    },
                    p_slice.clone(),
                )
            })
            .collect();
        assert_eq!(salvage_handover_window(&contiguous, 0, true), None);
    }

    #[test]
    fn salvage_never_ends_the_prefix_mid_access_unit() {
        let start = ts_pes_frame(1, true);
        let mut continuation = start.clone();
        continuation[1] &= !0x40; // same PID, no PES start
        let frames: Vec<_> = (0..40u16)
            .filter(|seq| *seq != 8)
            .map(|seq| {
                let bytes = if seq % 3 == 0 {
                    if seq == 12 {
                        ts_pes_frame(5, true)
                    } else {
                        start.clone()
                    }
                } else {
                    continuation.clone()
                };
                (
                    RtpStamp {
                        seq,
                        ts: seq as u32 * 3600,
                    },
                    bytes,
                )
            })
            .collect();
        let plan = salvage_handover_window(&frames, 0, true).unwrap();
        // The missing seq 8 may be the tail of the AU opened by seq 6.
        // Sending that AU's first two datagrams would present a truncated
        // frame to FFmpeg, so the safe prefix ends after the seq 3..5 AU.
        assert_eq!(frames[plan.prefix_end - 1].0.seq, 5);
        assert_eq!(frames[plan.tail_start.unwrap()].0.seq, 12);
        assert!(is_idr_access_unit(&frames[plan.tail_start.unwrap()].1));
    }

    /// The transport random-access flag is advisory. A mid-stream operator can
    /// set it on a non-IDR frame, and trusting it as the salvage tail hands the
    /// decoder a mid-GOP suffix. Only a payload-verified restart may be chosen.
    #[test]
    fn salvage_tail_ignores_an_advisory_flag_on_a_non_idr_frame() {
        let p_slice = ts_pes_frame(1, true);
        let idr = ts_pes_frame(5, true);
        let mut advisory = p_slice.clone();
        advisory[3] = (advisory[3] & 0xcf) | 0x30;
        advisory[4] = 1;
        advisory[5] = 0x40;
        assert!(has_random_access(&advisory));
        assert!(!is_idr_access_unit(&advisory));

        let mut frames: Vec<_> = (0..30u16)
            .filter(|seq| *seq != 10)
            .map(|seq| {
                (
                    RtpStamp {
                        seq,
                        ts: seq as u32 * 3600,
                    },
                    p_slice.clone(),
                )
            })
            .collect();
        for (stamp, bytes) in &mut frames {
            match stamp.seq {
                11 => *bytes = advisory.clone(),
                15 => *bytes = idr.clone(),
                _ => {}
            }
        }
        assert_eq!(
            restart_frame_indices(&frames[10..]).into_iter().next(),
            Some(0),
            "the loose advisory index is what the old selection used"
        );
        let plan = salvage_handover_window(&frames, 0, true).expect("hole and real IDR");
        assert_eq!(frames[plan.tail_start.expect("payload IDR")].0.seq, 15);
    }

    /// A single transport datagram that opens a video (0xE0) or audio (0xC0)
    /// PES with real PTS/DTS fields; `nal` is placed after the optional header.
    fn ts_clock_pes_frame(stream_id: u8, nal: Option<u8>, pts: u64, dts: Option<u64>) -> Vec<u8> {
        let mut pkt = vec![0u8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40;
        pkt[2] = 0x21;
        pkt[3] = 0x10;
        pkt[4..10].copy_from_slice(&[0x00, 0x00, 0x01, stream_id, 0x00, 0x00]);
        pkt[10] = 0x80;
        pkt[11] = if dts.is_some() { 0xc0 } else { 0x80 };
        let header_len = if dts.is_some() { 10 } else { 5 };
        pkt[12] = header_len;
        write_ts_timestamp(&mut pkt[13..18], pts);
        if let Some(dts) = dts {
            write_ts_timestamp(&mut pkt[18..23], dts);
        }
        let es = 13 + header_len as usize;
        if let Some(nal) = nal {
            pkt[es..es + 4].copy_from_slice(&[0x00, 0x00, 0x01, nal]);
        }
        pkt
    }

    /// Adaptation-only packet carrying a 42-bit PCR (33-bit base + 9-bit ext).
    fn ts_pcr_packet(base: u64, ext: u16) -> Vec<u8> {
        let mut pkt = vec![0xffu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x01;
        pkt[2] = 0x23;
        pkt[3] = 0x20;
        pkt[4] = 183;
        pkt[5] = 0x10;
        pkt[6] = ((base >> 26) as u8) << 1;
        pkt[7] = (base >> 18) as u8;
        pkt[8] = (base >> 10) as u8;
        pkt[9] = (base >> 2) as u8;
        pkt[10] = (((base as u8) & 0x03) << 6) | 0x7e | ((ext >> 8) as u8 & 1);
        pkt[11] = ext as u8;
        pkt
    }

    fn read_pcr_base(pkt: &[u8]) -> u64 {
        let pcr = &pkt[6..12];
        (((pcr[0] >> 1) as u64) << 26)
            | ((pcr[1] as u64) << 18)
            | ((pcr[2] as u64) << 10)
            | ((pcr[3] as u64) << 2)
            | ((pcr[4] as u64) >> 7)
    }

    fn read_pcr_ext(pkt: &[u8]) -> u16 {
        (((pkt[10] & 1) as u16) << 8) | pkt[11] as u16
    }

    /// 2026-12-19: a salvaged suffix is decodable byte-wise, but its original
    /// PTS sits behind the last prefix picture by the whole lost interval. The
    /// player waits for that clock and freezes. Compress video PTS/DTS, audio
    /// PTS and PCR by the same offset; keep NAL bytes and marker prefixes intact.
    #[test]
    fn salvage_retimes_the_suffix_and_all_following_clocks() {
        let shift = 75_600i64;
        let pts = 7_784_540_498u64;
        let dts = pts - 3_600;
        let mut video = ts_clock_pes_frame(0xe0, Some(5), pts, Some(dts));
        let old_prefix = video[13] & 0xf0;
        let shifted_video = shift_ts_timestamps(&video, shift);
        assert_eq!(shifted_video.len(), video.len());
        assert_eq!(
            parse_ts_timestamp(&shifted_video[13..18]),
            Some(pts - 75_600)
        );
        assert_eq!(
            parse_ts_timestamp(&shifted_video[18..23]),
            Some(dts - 75_600)
        );
        assert_eq!(shifted_video[13] & 0xf0, old_prefix);
        assert_eq!(&shifted_video[23..27], &[0, 0, 1, 5]);

        let audio_pts = 7_784_541_505u64;
        let audio = ts_clock_pes_frame(0xc0, None, audio_pts, None);
        let shifted_audio = shift_ts_timestamps(&audio, shift);
        assert_eq!(
            parse_ts_timestamp(&shifted_audio[13..18]),
            Some(audio_pts - 75_600)
        );
        assert_eq!(&shifted_audio[18..], &audio[18..]);

        let pcr_base = 7_000_000_000u64;
        let pcr_ext = 123u16;
        let pcr = ts_pcr_packet(pcr_base, pcr_ext);
        let shifted_pcr = shift_ts_timestamps(&pcr, shift);
        assert_eq!(read_pcr_base(&shifted_pcr), pcr_base - 75_600);
        assert_eq!(read_pcr_ext(&shifted_pcr), pcr_ext);
        assert_eq!(read_pcr_base(&ts_pcr_packet(pcr_base, pcr_ext)), pcr_base);

        // A zero shift is a byte-for-byte pass-through, and clock subtraction
        // wraps in the 33-bit domain rather than underflowing.
        assert_eq!(shift_ts_timestamps(&video, 0), video);
        assert_eq!(subtract_ts_clock(50, 100), (1u64 << 33) - 50);
        video.truncate(video.len() - 1);
        assert_eq!(shift_ts_timestamps(&video, shift).len(), video.len());
    }

    fn ts_cc_packet(pid: u16, cc: u8, payload: bool) -> Vec<u8> {
        let mut pkt = vec![0xffu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = (((pid >> 8) & 0x1f) as u8) | if payload { 0x40 } else { 0 };
        pkt[2] = pid as u8;
        pkt[3] = if payload { 0x10 } else { 0x20 } | (cc & 0x0f);
        pkt
    }

    /// RTP loss leaves a hole in the source counters. After a salvage the
    /// suffix must continue the prefix's counters, while an untouched source
    /// stream keeps its original counters byte for byte.
    #[test]
    fn salvage_repairs_continuity_at_the_splice_and_keeps_tracking_live() {
        let video = 0x0100u16;
        let audio = 0x1100u16;
        let mut cc = TsContinuity::default();

        let mut first = ts_cc_packet(video, 0, true);
        cc.repair(&mut first);
        assert_eq!(first[3] & 0x0f, 0, "ordinary startup is not shifted");
        let mut second = ts_cc_packet(video, 1, true);
        cc.repair(&mut second);
        assert_eq!(second[3] & 0x0f, 1);
        let mut audio_first = ts_cc_packet(audio, 15, true);
        cc.repair(&mut audio_first);
        assert_eq!(audio_first[3] & 0x0f, 15);

        cc.begin_splice();
        // The source skipped packets 3..=8 during the hold hole.
        let source_after_hole = ts_cc_packet(video, 9, true);
        let mut tail = source_after_hole.clone();
        cc.repair(&mut tail);
        assert_eq!(
            tail[3] & 0x0f,
            2,
            "the new IDR continues at the old next CC"
        );
        assert_eq!(
            &tail[4..],
            &source_after_hole[4..],
            "only the CC nibble changes"
        );
        assert_eq!(source_after_hole[3] & 0x0f, 9, "input frame is not mutated");
        let mut live = ts_cc_packet(video, 10, true);
        cc.repair(&mut live);
        assert_eq!(live[3] & 0x0f, 3);
        let mut audio_tail = ts_cc_packet(audio, 6, true);
        cc.repair(&mut audio_tail);
        assert_eq!(
            audio_tail[3] & 0x0f,
            0,
            "each PID is re-anchored independently"
        );
        let mut adaptation_only = ts_cc_packet(video, 14, false);
        cc.repair(&mut adaptation_only);
        assert_eq!(
            adaptation_only[3] & 0x0f,
            3,
            "no payload means no CC advance"
        );
        assert_eq!(adaptation_only[3] & 0x10, 0, "AF-only marker is preserved");

        cc.begin_splice();
        let mut second_tail = ts_cc_packet(video, 0, true);
        cc.repair(&mut second_tail);
        assert_eq!(second_tail[3] & 0x0f, 4, "a later salvage re-anchors again");
        let mut second_live = ts_cc_packet(video, 1, true);
        cc.repair(&mut second_live);
        assert_eq!(second_live[3] & 0x0f, 5);
    }

    /// Real loss keeps both clocks advancing across the hole. With a complete
    /// video prefix, its newest presentation time is the anchor; without one,
    /// the newest video PES clock delivered by the unicast burst is.
    #[test]
    fn salvage_clock_shift_lands_the_idr_one_frame_after_the_last_picture() {
        let seqs = [10u16, 11, 12, 15, 16, 17];
        // PTS arrive out of presentation order (B-frame reordering): the last
        // transport header in the prefix is not its newest picture time.
        let pts = [107_200u64, 100_000, 103_600, 200_000, 203_600, 207_200];
        let frames: Vec<_> = seqs
            .into_iter()
            .zip(pts)
            .map(|(seq, pts)| {
                let nal = if seq == 15 { 5 } else { 1 };
                (
                    RtpStamp {
                        seq,
                        ts: seq as u32 * 3_600,
                    },
                    ts_clock_pes_frame(0xe0, Some(nal), pts, None),
                )
            })
            .collect();
        let plan = salvage_handover_window(&frames, 0, true).expect("two holes");
        let tail_start = plan.tail_start.expect("an IDR suffix");
        assert_eq!(frames[tail_start].0.seq, 15);
        assert_eq!(nominal_frame_ticks(&frames), Some(3_600));
        let shift = salvage_clock_shift(&frames, 0, plan.prefix_end, tail_start, None)
            .expect("forward clock gap");
        let prefix_last = *video_presentation_clocks(&frames, 0..plan.prefix_end)
            .iter()
            .max()
            .unwrap();
        assert_eq!(prefix_last, 107_200);
        assert_eq!(
            parse_ts_timestamp(&frames[plan.prefix_end - 1].1[13..18]),
            Some(100_000),
            "the last transport entry carries the earlier B-frame PTS"
        );
        let tail_first = parse_ts_timestamp(&frames[tail_start].1[13..18]).unwrap();
        assert_eq!(tail_first as i64 - shift, prefix_last as i64 + 3_600);
        assert_eq!(shift, 89_200);

        // Empty prefix: the burst delivered a picture at PTS 120_800. Rebase
        // the IDR to one frame after that last picture, not on the RTP packet
        // sampling clock.
        let suffix: Vec<_> = frames[3..].to_vec();
        let shift = salvage_clock_shift(&suffix, 0, 0, 0, Some(124_400)).expect("burst anchor");
        assert_eq!(shift, 72_000);
        assert_eq!(tail_first as i64 - shift, 124_400 + 3_600);
        assert_eq!(salvage_clock_shift(&suffix, 0, 0, 0, None), None);
    }

    /// `?fcc_handover=live` must not cut mid-GOP: with no random-access frame in
    /// the window the backlog is handed over whole. The old `catchup_cut` fallback
    /// is exactly what produced the TRAIL_N start in the 2026-12-12 capture.
    #[test]
    fn live_mode_refuses_a_mid_gop_cut() {
        let p_slice = ts_pes_frame(1, true);
        let frames: Vec<(RtpStamp, Vec<u8>)> = (0..2000u16)
            .map(|i| {
                (
                    RtpStamp {
                        seq: i,
                        ts: i as u32 * 3600,
                    },
                    p_slice.clone(),
                )
            })
            .collect();
        assert_eq!(
            live_skip_len(&frames, HANDOVER_CATCHUP_KEEP, frames.len()),
            None,
            "no restart point ⇒ keep the whole backlog instead of a mid-GOP cut"
        );
        let mut with_idr = frames.clone();
        with_idr[1800].1 = ts_pes_frame(5, true);
        assert_eq!(
            live_skip_len(&with_idr, HANDOVER_CATCHUP_KEEP, with_idr.len()),
            Some(1800)
        );
    }

    /// The regression this fix exists for: the field's hand-over windows were 5550
    /// and 5389 frames, and the live cap (4096) made the flush drop its own **head**
    /// — exactly the frames that continue the client's stream at the switch
    /// (2026-10-04: 1454 and 1293 frames dropped, "转组播时还是有一点点花屏").
    #[test]
    fn a_handover_backlog_survives_the_flush() {
        let frame = ts_frame(false, 0x77);
        let mut sub = test_subscriber(None);
        sub.handover_backlog = true;
        for i in 0..5550u16 {
            sub.queue_pending(
                Some(RtpStamp {
                    seq: i,
                    ts: i as u32,
                }),
                &frame,
            );
        }
        assert_eq!(sub.pending.len(), 5550);
        assert_eq!(
            sub.pending_dropped, 0,
            "the whole window must be handed over"
        );
        assert_eq!(
            sub.pending.front().map(|(s, _)| s.seq),
            Some(0),
            "the frames right after the switch are the ones that must not be dropped"
        );

        // The live ceiling still bounds a **live** backlog: a fresh subscriber has
        // no hand-over backlog, so the 4096-frame cap applies unchanged.
        let mut live = test_subscriber(None);
        for _ in 0..(PENDING_FRAMES_MAX + 10) {
            live.queue_pending(Some(RtpStamp { seq: 0, ts: 0 }), &frame);
        }
        assert!(live.pending.len() <= PENDING_FRAMES_MAX);
        assert!(live.pending_dropped > 0);
    }

    /// The hand-over ceiling is only worth having if it covers the whole window the
    /// hold queue can collect.
    #[test]
    fn the_handover_ceiling_covers_the_hold_window() {
        assert!(HANDOVER_BACKLOG_MAX >= HOLD_QUEUE_FRAMES);
        assert!(HANDOVER_BACKLOG_MAX > PENDING_FRAMES_MAX);
    }

    /// Draining a hand-over backlog back under the live cap must end the hand-over
    /// regime, or a stuck client could grow to the big ceiling forever.
    #[test]
    fn draining_a_handover_backlog_ends_the_handover_regime() {
        let frame = ts_frame(false, 0x88);
        let mut sub = test_subscriber(None);
        sub.handover_backlog = true;
        sub.pending
            .push_back((RtpStamp { seq: 0, ts: 0 }, frame.clone()));
        sub.maybe_end_handover_backlog();
        assert!(
            !sub.handover_backlog,
            "an empty backlog is not a hand-over backlog"
        );

        sub.handover_backlog = true;
        for i in 0..(PENDING_FRAMES_MAX + 1) as u16 {
            sub.pending
                .push_back((RtpStamp { seq: i, ts: 0 }, frame.clone()));
        }
        sub.maybe_end_handover_backlog();
        assert!(
            sub.handover_backlog,
            "a backlog over the live cap is still a hand-over backlog"
        );
    }

    /// RTP header parsing for the handover rendezvous.
    #[test]
    fn rtp_stamp_reads_sequence_and_timestamp() {
        fn rtp_with(seq: u16, ts: u32) -> Vec<u8> {
            let mut v = rtp_wrapped_ts(1);
            v[2..4].copy_from_slice(&seq.to_be_bytes());
            v[4..8].copy_from_slice(&ts.to_be_bytes());
            v
        }
        let stamp = RtpStamp::parse(&rtp_with(4, 90_000)).expect("v2 RTP header");
        assert_eq!(stamp.seq, 4);
        assert_eq!(stamp.ts, 90_000);
        // Bare TS / RTCP / short datagrams are not RTP: no stamp, no rendezvous.
        assert!(RtpStamp::parse(&bare_ts(4)).is_none());
        assert!(RtpStamp::parse(&[0x84, 205, 0, 2, 0, 0, 0, 0]).is_none());
        assert!(RtpStamp::parse(&[]).is_none());
    }

    /// The handover only switches on the frame that is the **arithmetic
    /// continuation** of the burst: anything the burst is about to deliver
    /// itself must be held back, or the client sees the hole as 花屏.
    #[test]
    fn handover_arms_only_on_the_continuation_frame() {
        let h = Handover::new();
        // Nothing delivered yet: no rendezvous is possible.
        assert_eq!(h.observe(RtpStamp { seq: 10, ts: 0 }), Observe::Hold);
        assert!(!h.armed() && !h.released());

        h.set_delivered(RtpStamp {
            seq: 100,
            ts: 90_000,
        });
        // The multicast is still ahead (the burst has not caught up): held.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 180,
                ts: 162_000
            }),
            Observe::Hold
        );
        assert_eq!(
            h.observe(RtpStamp {
                seq: 102,
                ts: 91_800
            }),
            Observe::Hold
        );
        assert!(!h.armed() && !h.released());
        // …and the exact continuation is taken.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 101,
                ts: 90_900
            }),
            Observe::Take
        );
        assert!(h.armed() && h.met());
        // `released` is the rx thread's verdict *after* it flushed the buffer.
        assert!(!h.released());
        h.mark_released();
        assert!(h.released());
    }

    #[test]
    fn healthy_unicast_soak_holds_the_rendezvous_until_released() {
        let h = Handover::with_policy(false, true);
        h.set_delivered(RtpStamp {
            seq: 100,
            ts: 90_000,
        });
        assert!(!h.soak_ready());
        // Even the perfect continuation (or a duplicate already behind the
        // burst) is not allowed to arm the hand-over during the dwell.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 101,
                ts: 90_900
            }),
            Observe::Caught
        );
        assert_eq!(
            h.observe(RtpStamp {
                seq: 100,
                ts: 90_000
            }),
            Observe::Caught
        );
        // A genuinely future multicast frame is held for a later fallback.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 180,
                ts: 162_000
            }),
            Observe::Hold
        );
        assert!(!h.armed() && !h.soak_ready());

        h.set_delivered(RtpStamp {
            seq: 131,
            ts: 117_900,
        });
        h.open_handover_gate();
        assert!(h.soak_ready() && !h.armed());
        // The normal rendezvous still chooses the exact frame after the gate.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 132,
                ts: 118_800
            }),
            Observe::Take
        );
        assert!(h.armed() && h.met());
    }

    #[test]
    fn buffered_reference_rendezvous_also_waits_for_the_dwell_gate() {
        let h = Handover::with_policy(false, true);
        h.set_delivered(RtpStamp {
            seq: 100,
            ts: 90_000,
        });
        h.arm_from_queue();
        assert!(
            !h.armed(),
            "the held queue must not cut the unicast dwell short"
        );
        h.open_handover_gate();
        h.arm_from_queue();
        assert!(
            h.armed(),
            "a ready held continuation may finish the hand-over"
        );
    }

    /// Field/e2e case: the burst runs ~2× real time, so the difference shrinks
    /// by two per multicast frame and steps **over** 1, landing on 0 where it
    /// stays. "Caught up" must therefore be `d <= 1`, but the frame at 0 is a
    /// duplicate and must be dropped while the next one is taken — otherwise the
    /// client receives a repeated RTP packet (a continuity-counter break).
    #[test]
    fn handover_steps_over_the_exact_frame_without_duplicating_it() {
        let h = Handover::new();
        h.set_delivered(RtpStamp {
            seq: 100,
            ts: 90_000,
        });
        assert_eq!(
            h.observe(RtpStamp {
                seq: 104,
                ts: 93_600
            }),
            Observe::Hold
        );
        assert_eq!(
            h.observe(RtpStamp {
                seq: 102,
                ts: 91_800
            }),
            Observe::Hold
        );
        // Landed on what the client already has: stop the burst, drop this one.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 100,
                ts: 90_000
            }),
            Observe::Caught
        );
        assert!(h.armed(), "the session must stop the unicast here");
        assert!(
            !h.released(),
            "…but this frame is a duplicate, not the switch"
        );
        assert!(!h.met(), "a duplicate is not a seamless rendezvous");
        // The very next frame continues the stream.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 101,
                ts: 90_900
            }),
            Observe::Take
        );
        assert!(h.met());
        h.mark_released();
        assert!(h.released());
    }

    /// Sequence numbers wrap at 16 bits; the rendezvous must survive the wrap.
    #[test]
    fn handover_survives_sequence_wraparound() {
        let h = Handover::new();
        h.set_delivered(RtpStamp {
            seq: 65_535,
            ts: 1_000,
        });
        assert_eq!(h.observe(RtpStamp { seq: 5, ts: 2_000 }), Observe::Hold);
        assert_eq!(h.observe(RtpStamp { seq: 0, ts: 2_100 }), Observe::Take);
        assert!(h.armed() && h.met());
        h.mark_released();
        assert!(h.released());
    }

    /// The flush publishes the frame the client's stream really continues at: the
    /// FMT5 stop sequence is built from it, and deriving that from `first() + 2`
    /// only works while the flush happens to skip exactly two frames.
    #[test]
    fn handover_publishes_the_frame_the_flush_hands_over() {
        let h = Handover::new();
        assert_eq!(h.flush_first_seq(), None, "nothing flushed yet");
        h.set_flush_first(RtpStamp {
            seq: 52_884,
            ts: 1_000,
        });
        assert_eq!(h.flush_first_seq(), Some(52_884));
        // Sequence 0 is a legal RTP sequence number and must not read as "unset"
        // (the stored value is biased by +1 for exactly this reason).
        h.set_flush_first(RtpStamp { seq: 0, ts: 2_000 });
        assert_eq!(h.flush_first_seq(), Some(0));
    }

    /// The media-clock cross-check: a sequence rendezvous that lands on a
    /// different content position (an operator re-stamping the unicast sequence
    /// numbers) must be visible, because the byte stream still looks continuous.
    #[test]
    fn handover_reports_the_media_clock_alignment() {
        let h = Handover::new();
        assert_eq!(h.ts_gap_ms(), None, "no flush yet");
        // One frame apart (aligned) …
        h.set_alignment_ms(40);
        assert_eq!(h.ts_gap_ms(), Some(40));
        // … versus a re-stamped sequence space that lands 1.3 s off.
        h.set_alignment_ms(-1_300);
        assert_eq!(h.ts_gap_ms(), Some(-1_300));
        // The published clock is what the measurement reads.
        h.set_delivered(RtpStamp {
            seq: 100,
            ts: 900_000,
        });
        assert_eq!(h.delivered_ts(), Some(900_000));
        // Presentation time is recorded from delivered media, keeps the newest
        // PTS despite transport reordering, and stays unset until a video PES
        // actually reaches the client.
        assert_eq!(h.delivered_video_pts(), None);
        assert_eq!(h.delivered_video_pts(), None);
        h.note_delivered_video_clock(&ts_clock_pes_frame(0xe0, Some(5), 100_000, None));
        h.note_delivered_video_clock(&ts_clock_pes_frame(0xc0, None, 900_000, None));
        h.note_delivered_video_clock(&ts_clock_pes_frame(0xe0, Some(1), 107_200, None));
        h.note_delivered_video_clock(&ts_clock_pes_frame(0xe0, Some(1), 103_600, None));
        assert_eq!(h.delivered_video_pts(), Some(107_200));
    }

    /// A missed rendezvous (the operator stopped before catching up) must be
    /// reported with the size of the hole the player is about to see.
    #[test]
    fn handover_reports_the_residual_gap_when_forced() {
        let h = Handover::new();
        h.set_delivered(RtpStamp {
            seq: 1_000,
            ts: 900_000,
        });
        // The multicast is 300 packets (~3.3 s) ahead and stays there.
        assert_eq!(
            h.observe(RtpStamp {
                seq: 1_300,
                ts: 900_000 + 270_000
            }),
            Observe::Hold
        );
        assert_eq!(h.switch_gap(), Some((300, 3_000)));
        h.force_arm();
        assert!(h.armed());
        assert!(
            !h.released(),
            "the rx thread still has to flush what it buffered"
        );
        assert!(!h.met(), "a deadline release is not a rendezvous");
    }

    #[test]
    fn fcc_media_payload_only_passes_ts() {
        // RTP wrapping TS → the TS payload after the 12-byte header.
        let pkt = rtp_wrapped_ts(4);
        let payload = fcc_media_payload(&pkt).expect("RTP+TS is media");
        assert_eq!(payload.len(), pkt.len() - 12);
        assert_eq!(payload[0], TS_SYNC_BYTE);
        // Bare TS is accepted as-is (some operators send it without RTP).
        let bare = bare_ts(4);
        assert_eq!(fcc_media_payload(&bare).map(|p| p.len()), Some(bare.len()));
        // RTP whose payload is not 188-aligned TS (e.g. a truncated/foreign
        // payload) must be dropped rather than spliced into the client stream.
        let mut junk = vec![0x80u8, 96, 0, 7, 0, 0, 0, 0, 0, 0, 0, 9];
        junk.extend(std::iter::repeat(0xAB).take(100));
        assert!(fcc_media_payload(&junk).is_none());
        // RTCP / too short.
        assert!(fcc_media_payload(&[0x84, 205, 0, 2, 0, 0, 0, 0]).is_none());
        assert!(fcc_media_payload(&[]).is_none());
    }

    /// The regression the probe exists for: a first datagram that is *not*
    /// representative must not lock the session into the wrong mode forever.
    #[test]
    fn classify_detects_mismatched_leading_datagram() {
        // A stray non-TS datagram (e.g. an RTCP-looking packet: v2 bit set but
        // the payload is not MPEG-TS) still falls back to the historical
        // heuristic — RTP v2 bit → strip — so behaviour for exotic streams is
        // unchanged…
        let mut stray = vec![0x80u8; 64];
        stray[1] = 200; // RTCP SR payload type
        assert_eq!(classify_datagram(&stray).0, ChannelMode::Rtp);
        // …while the following real TS datagrams vote RawTs, which is what lets
        // the warmup window re-decide the mode.
        assert_eq!(classify_datagram(&bare_ts(7)).0, ChannelMode::RawTs);
        assert_eq!(classify_datagram(&rtp_wrapped_ts(7)).0, ChannelMode::Rtp);
        // Threshold sanity: a couple of contradicting datagrams are not enough.
        assert!(MODE_PROBE_SWITCH_VOTES >= 2 && MODE_PROBE_SWITCH_VOTES <= MODE_PROBE_DATAGRAMS);
    }

    /// A subscriber wired to `direct_fd` (a socketpair end), ready to write.
    fn test_subscriber(direct_fd: Option<OwnedFd>) -> Subscriber {
        let (r, w) = new_pipe().expect("pipe");
        drop(r);
        Subscriber {
            id: 1,
            pipe_w: w,
            dead: false,
            direct: direct_fd.is_some(),
            direct_fd,
            direct_progress: None,
            direct_ready: true,
            hold: None,
            peer: "127.0.0.1:1".parse().unwrap(),
            last_success: Instant::now(),
            attached_at: Instant::now(),
            hold_queue: VecDeque::new(),
            pending: VecDeque::new(),
            pending_sent: 0,
            ts_shift: 0,
            continuity: None,
            handover_backlog: false,
            pending_dropped: 0,
            pending_stalls: 0,
            pending_since: None,
            pending_peak: 0,
            frames_sent: 0,
            bytes_sent: 0,
            frames_deferred: 0,
            frames_dropped: 0,
            live_track: false,
            await_restart: None,
            reanchor_probe: VecDeque::new(),
            last_skip_at: None,
            live_skips: 0,
            win_prev_frames_sent: 0,
            client_fps: 0,
            client_kbps: 0,
            deficit_windows: 0,
            grace_prev_frames_sent: 0,
            slow_windows: 0,
        }
    }

    /// A frame that does (or does not) start a decodable unit, as far as
    /// [`has_random_access`] is concerned: one 188-byte TS packet with the
    /// adaptation-field `random_access_indicator` set when `key` is true.
    fn ts_frame(key: bool, fill: u8) -> Vec<u8> {
        let mut pkt = vec![fill; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        // adaptation field only (afc = 2) with a 1-byte adaptation field whose
        // flags byte carries random_access_indicator (0x40).
        pkt[3] = 0x20;
        pkt[4] = 1;
        pkt[5] = if key { 0x40 } else { 0x00 };
        pkt
    }

    /// The **field's** shape: a frame that starts a video PES carrying one NAL of
    /// `nal_type`, with **no** adaptation-field `random_access_indicator` (the
    /// operator of 2026-10-04 never sets it — see [`is_idr_access_unit`]).
    ///
    /// `h264` picks the one-byte H.264 NAL header; `false` emits the two-byte HEVC
    /// header for the same type instead.
    fn ts_pes_frame(nal_type: u8, h264: bool) -> Vec<u8> {
        let mut pkt = vec![0u8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = 0x40; // payload_unit_start_indicator: the NAL header starts here
        pkt[2] = 0x21; // PID — irrelevant: the PES stream_id is what identifies video
        pkt[3] = 0x10; // afc = 1 (payload only, no adaptation field)
                       // PES header at offset 4: start code + video stream_id + length + flags +
                       // `PES_header_data_length = 0`, so the elementary stream starts at 13.
        pkt[4] = 0x00;
        pkt[5] = 0x00;
        pkt[6] = 0x01;
        pkt[7] = 0xE0;
        pkt[8] = 0x00;
        pkt[9] = 0x00;
        pkt[10] = 0x80;
        pkt[11] = 0x00;
        pkt[12] = 0x00;
        // The elementary stream's first start code, then the NAL header.
        pkt[13] = 0x00;
        pkt[14] = 0x00;
        pkt[15] = 0x01;
        pkt[16] = if h264 { nal_type & 0x1F } else { nal_type << 1 };
        pkt
    }

    fn backlog(pattern: &[bool]) -> Vec<(RtpStamp, Vec<u8>)> {
        pattern
            .iter()
            .enumerate()
            .map(|(i, &key)| {
                (
                    RtpStamp {
                        seq: i as u16,
                        ts: i as u32 * 3600,
                    },
                    ts_frame(key, (i % 251) as u8),
                )
            })
            .collect()
    }

    /// The live-edge policy must never hand the decoder a mid-GOP start: the cut
    /// point is the first **decodable** frame at or after the point that keeps
    /// `target` frames.
    #[test]
    fn live_skip_lands_on_a_decodable_frame() {
        // 1000 frames, key-frames every 250 (a 1 s GOP at ~250 fps here).
        let pattern: Vec<bool> = (0..1000).map(|i| i % 250 == 0).collect();
        let frames = backlog(&pattern);
        let cut = live_skip_len(&frames, LIVE_TARGET_FRAMES, LIVE_SKIP_RA_SEARCH)
            .expect("a key-frame exists inside the search window");
        assert!(
            pattern[cut],
            "the restart frame must be decodable (got {cut})"
        );
        assert!(
            cut >= frames.len() - LIVE_TARGET_FRAMES,
            "never keep more than the target"
        );
        let kept = frames.len() - cut;
        assert!(
            kept <= LIVE_TARGET_FRAMES + 250,
            "kept {kept} should stay near the target"
        );
    }

    /// No decodable frame in range → **postpone** the skip instead of cutting
    /// mid-GOP (a mid-GOP cut costs the decoder up to a full GOP of corruption).
    #[test]
    fn live_skip_waits_when_no_decodable_frame_is_in_range() {
        let all_p = backlog(&vec![false; 1000]);
        assert_eq!(
            live_skip_len(&all_p, LIVE_TARGET_FRAMES, LIVE_SKIP_RA_SEARCH),
            None
        );
        // …and the search window is what bounds it: with one key-frame far beyond
        // the budget the skip is still postponed…
        let mut far = vec![false; 1000];
        far[999] = true;
        assert_eq!(live_skip_len(&backlog(&far), LIVE_TARGET_FRAMES, 100), None);
        // …but it is found once the budget covers the distance.
        assert_eq!(
            live_skip_len(&backlog(&far), LIVE_TARGET_FRAMES, LIVE_SKIP_RA_SEARCH),
            Some(999)
        );
    }

    /// A backlog at or below the target needs no skip at all.
    #[test]
    fn live_skip_does_nothing_without_a_backlog() {
        let frames = backlog(&vec![true; 10]);
        assert_eq!(
            live_skip_len(&frames, LIVE_TARGET_FRAMES, LIVE_SKIP_RA_SEARCH),
            None
        );
    }

    /// The policy is "bounded backlog, small hops": the high-water mark must be a
    /// real backlog (well above the target) so that an occasional jitter burst is
    /// absorbed without skipping anything.
    #[test]
    fn live_edge_policy_constants_are_ordered() {
        assert!(
            LIVE_TARGET_FRAMES < LIVE_HIGH_WATER_FRAMES,
            "the target must sit below the high-water mark"
        );
        assert!(
            LIVE_SKIP_RA_SEARCH >= LIVE_HIGH_WATER_FRAMES,
            "the key-frame search must at least cover the backlog it is called with"
        );
        assert!(
            LIVE_SKIP_MIN_INTERVAL.as_millis() >= 100,
            "thrash guard must be meaningful"
        );
    }

    /// A TCP-like socketpair with a deliberately tiny pair of buffers.
    ///
    /// Both ends must be shrunk: an `AF_UNIX` stream write is limited by the
    /// peer's receive queue as much as by the sender's own send buffer, so
    /// sizing only the writer leaves the kernel's ~208 KB default in place and
    /// the test would never see backpressure.
    ///
    /// The writer is also put in non-blocking mode explicitly. Production's
    /// client fd is non-blocking (the front server's connection), and on WSL1
    /// `lxcore` does **not** honour `MSG_DONTWAIT` on an `AF_UNIX` socketpair —
    /// with a blocking writer the test would hang instead of reporting `EAGAIN`.
    fn small_socketpair(buf: libc::c_int) -> (OwnedFd, OwnedFd) {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "socketpair");
        for (fd, opt) in [(fds[0], libc::SO_SNDBUF), (fds[1], libc::SO_RCVBUF)] {
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    opt,
                    &buf as *const _ as *const libc::c_void,
                    std::mem::size_of_val(&buf) as libc::socklen_t,
                );
            }
        }
        unsafe {
            let flags = libc::fcntl(fds[0], libc::F_GETFL);
            assert!(flags >= 0, "F_GETFL");
            assert!(
                libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK) == 0,
                "F_SETFL O_NONBLOCK"
            );
        }
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    fn read_available(fd: libc::c_int, out: &mut Vec<u8>) {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::recv(
                    fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n <= 0 {
                return;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }

    /// **The field's "frames drop every so often" regression.** A client socket
    /// that is momentarily full must not cost a frame: the frame is deferred and
    /// a write that only got part of the frame on the wire must be **resumed
    /// from exactly that byte**, because truncating it shifts every following
    /// 188-byte TS packet off the boundary.
    ///
    /// Before the fix the fan-out dropped the frame (or worse, its tail) on
    /// `EAGAIN`, so every client hiccup punched a hole in the picture.
    #[test]
    fn a_full_client_socket_defers_frames_instead_of_losing_them() {
        let (writer, reader) = small_socketpair(4096);
        let reader_fd = reader.as_raw_fd();
        let mut sub = test_subscriber(Some(writer));
        let now = Instant::now();
        let zombie = Duration::from_secs(30);

        // 400 distinct frames (526 KB) against 4 KB buffers on both ends: the
        // socket **must** push back, otherwise this test proves nothing.
        let frames: Vec<Vec<u8>> = (0..400u16)
            .map(|i| vec![(i % 251) as u8 + 1; 1316])
            .collect();
        let expected: Vec<u8> = frames.iter().flatten().copied().collect();

        // Hand every frame over without reading anything: exactly what the rx
        // fan-out does when the client stops draining for a moment. The control
        // flow mirrors the fan-out itself — while anything is owed, new frames
        // join the tail of the backlog instead of overtaking it.
        for (i, frame) in frames.iter().enumerate() {
            let stamp = RtpStamp {
                seq: i as u16,
                ts: i as u32 * 3600,
            };
            if !sub.pending.is_empty() {
                sub.queue_pending(Some(stamp), frame);
                sub.drain_pending(now, zombie);
                continue;
            }
            let outcome = sub.write_frame(frame, now, zombie);
            match outcome {
                WriteOutcome::Written => {}
                WriteOutcome::Dropped | WriteOutcome::Short(_) => {
                    let already = match outcome {
                        WriteOutcome::Short(n) => n,
                        _ => 0,
                    };
                    sub.defer_frame(Some(stamp), frame, already, now, zombie);
                }
                WriteOutcome::Dead => panic!("socket must stay alive"),
            }
        }
        assert!(
            sub.frames_deferred > 0,
            "the tiny socket buffer must have produced backpressure"
        );
        assert_eq!(
            sub.frames_dropped, 0,
            "backpressure must never discard a frame"
        );

        // Let the client drain: everything queued must come out, in order.
        let mut got: Vec<u8> = Vec::new();
        for _ in 0..10_000 {
            if sub.pending.is_empty() {
                break;
            }
            sub.drain_pending(now, zombie);
            read_available(reader_fd, &mut got);
        }
        read_available(reader_fd, &mut got);
        assert!(
            sub.pending.is_empty(),
            "backlog must drain once the client reads"
        );
        assert_eq!(
            got.len(),
            expected.len(),
            "no byte may be lost or truncated (got {} of {})",
            got.len(),
            expected.len()
        );
        assert_eq!(
            got, expected,
            "the byte stream must arrive verbatim and in order"
        );
    }

    #[test]
    fn direct_write_reports_progress_for_the_stream_guard() {
        use std::sync::atomic::Ordering;

        let (writer, reader) = small_socketpair(65536);
        let reader_fd = reader.as_raw_fd();
        let progress = Arc::new(AtomicU64::new(0));
        let mut sub = test_subscriber(Some(writer));
        sub.direct_progress = Some(progress.clone());
        let frame = vec![0x47u8; 1316];
        let outcome = sub.write_frame(&frame, Instant::now(), Duration::from_secs(30));
        assert!(matches!(outcome, WriteOutcome::Written));
        assert_eq!(progress.load(Ordering::Relaxed), frame.len() as u64);
        // The bytes really reached the client socket.
        let mut got = Vec::new();
        read_available(reader_fd, &mut got);
        assert_eq!(got.len(), frame.len());
    }

    #[test]
    fn fcc_claim_allows_one_burst_per_channel() {
        let reg = ChannelRegistry::new(ChannelCfg::new(None, 0, 0, 1000));
        let key = ChannelKey::new(None, Ipv4Addr::new(239, 76, 253, 100), 9000);
        let ttl = Duration::from_secs(30);
        assert!(reg.try_claim_fcc(&key, ttl));
        // A second connection for the same group must not fire a second FMT 2.
        assert!(!reg.try_claim_fcc(&key, ttl));
        // Another group has its own slot.
        let other = ChannelKey::new(None, Ipv4Addr::new(239, 76, 253, 101), 9000);
        assert!(reg.try_claim_fcc(&other, ttl));
        reg.release_fcc_claim(&key);
        assert!(reg.try_claim_fcc(&key, ttl));
        // A claim older than the TTL is reclaimed (owner never released it).
        let mut claims = reg.fcc_claims.lock().unwrap();
        claims.insert(key.clone(), Instant::now() - Duration::from_secs(31));
        drop(claims);
        assert!(reg.try_claim_fcc(&key, ttl));
    }
    /// Aggregate FCC diagnostics must classify each started burst exactly once
    /// (seamless / degraded / refused / aborted) and only average durations of
    /// bursts that reached a final hand-over state.
    #[test]
    fn fcc_stats_classify_outcomes_and_average_handover_ms() {
        let reg = ChannelRegistry::new(ChannelCfg::new(None, 0, 0, 1000));
        reg.note_fcc_start();
        reg.note_fcc_result(true, false, false, 120);
        reg.note_fcc_start();
        reg.note_fcc_result(false, false, false, 260);
        reg.note_fcc_start();
        reg.note_fcc_result(false, true, false, 40);
        reg.note_fcc_start();
        reg.note_fcc_result(false, false, true, 5);
        let snap = reg.snapshot();
        assert_eq!(snap.fcc_requests_total, 4);
        assert_eq!(snap.fcc_seamless_total, 1);
        assert_eq!(snap.fcc_degraded_total, 1);
        assert_eq!(snap.fcc_refused_total, 1);
        assert_eq!(snap.fcc_aborted_total, 1);
        assert_eq!(snap.fcc_handover_ms_total, 420);
        assert_eq!(snap.fcc_handover_ms_max, 260);
    }

}

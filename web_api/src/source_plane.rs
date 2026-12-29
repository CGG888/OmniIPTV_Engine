//! Unified source plane: one shared health model and one channel-level
//! upstream-sharing layer for every source kind (multicast, RTSP, HTTP-TS, HLS).
//!
//! Why this exists
//! ---------------
//! * The multicast registry (`core_network::ChannelRegistry`) already shares one
//!   upstream join per channel and reports a `verdict` (`starting|ok|stalled|
//!   ended`). Unicast sources (HTTP-TS / HLS / RTSP, live and catch-up) did
//!   not: every viewer opened its own upstream connection, the only health
//!   record was a `channel_source_status` row written after a handshake, and
//!   the no-data watchdog only watched multicast groups.
//! * This module closes that gap:
//!   - [`SourcePlane`] keeps one in-memory record per `(channel, source index)`
//!     with the same verdict vocabulary and the same 6 s stall threshold the
//!     multicast snapshot uses, fed by every live/catch-up proxy request.
//!   - [`HttpTsHub`] / [`RtspHub`] share one upstream connection per channel
//!     source (and per replay position) across all viewers; a lone upstream is
//!     kept for a short linger window after the last viewer leaves.
//!   - Buffered responses (redirects, playlists, small bodies) are kept for a
//!     short TTL in the same slot, so concurrent/near-simultaneous viewers of
//!     one HLS channel reuse one manifest fetch.
//! * The no-data watchdog (`auto_failover`) samples this plane for unicast
//!   sources too, so live / catch-up / auto-failover all use the same source
//!   identity, the same data-recency rule and the same verdict.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, Notify};

use crate::qos::{QosCounters, QosRuntime, RtpJitter, TsContinuity};

/// Same threshold the multicast snapshot uses (`channel::VERDICT_STALLED_AFTER`):
/// a source with an active upstream but no payload for this long is `stalled`.
pub const VERDICT_STALLED_AFTER: Duration = Duration::from_secs(6);
/// How long a shared upstream is kept alive after its last viewer leaves.
pub const SHARED_LINGER: Duration = Duration::from_secs(2);
/// A unicast source is considered "being watched" for this long after its last
/// request, so the no-data watchdog can act on connect failures (which close
/// the upstream immediately and would otherwise leave no active session).
const ACTIVE_WINDOW: Duration = Duration::from_secs(30);
/// Per-subscriber broadcast backlog (chunks). At 16 KiB per chunk this holds
/// ~8 MiB before a slow viewer starts skipping to the live edge.
const BROADCAST_CAPACITY: usize = 512;
/// Short TTL for the HLS manifest cache.
pub const MANIFEST_TTL: Duration = Duration::from_secs(1);

/// Identity of one library source: logical channel + 0-based source ordinal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct SourceKey {
    pub channel_id: u32,
    pub source_index: u32,
}

impl SourceKey {
    pub fn new(channel_id: u32, source_index: u32) -> Self {
        Self {
            channel_id,
            source_index,
        }
    }
}

/// Transport family reported as `source_kind` (same vocabulary as the
/// multicast snapshot: `multicast | rtsp | http_ts | hls`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Multicast,
    Rtsp,
    HttpTs,
    Hls,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Multicast => "multicast",
            SourceKind::Rtsp => "rtsp",
            SourceKind::HttpTs => "http_ts",
            SourceKind::Hls => "hls",
        }
    }
}

/// Shared-upstream key: the library source when resolved, otherwise the raw
/// upstream identity (hand-written URLs outside the library). `position`
/// separates live from a catch-up window (two different windows must never
/// share an upstream).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SharedTarget {
    Channel { channel_id: u32, source_index: u32 },
    Raw { authority: String, path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SharedKey {
    pub target: SharedTarget,
    /// Upstream path without query. An HLS channel has a manifest path and
    /// per-segment paths, which must never share one upstream slot.
    pub path: String,
    pub position: String,
}

impl SharedKey {
    pub fn channel(key: SourceKey, path: &str, position: &str) -> Self {
        Self {
            target: SharedTarget::Channel {
                channel_id: key.channel_id,
                source_index: key.source_index,
            },
            path: path.to_string(),
            position: position.to_string(),
        }
    }

    pub fn raw(authority: &str, path: &str, position: &str) -> Self {
        Self {
            target: SharedTarget::Raw {
                authority: authority.to_ascii_lowercase(),
                path: path.to_string(),
            },
            path: path.to_string(),
            position: position.to_string(),
        }
    }

    pub fn channel_key(&self) -> Option<SourceKey> {
        match &self.target {
            SharedTarget::Channel {
                channel_id,
                source_index,
            } => Some(SourceKey::new(*channel_id, *source_index)),
            SharedTarget::Raw { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    channel_id: u32,
    channel_name: String,
    source_index: u32,
    kind: SourceKind,
    authority: String,
    path: String,
    position: String,
    upstream_sessions: u32,
    connect_attempts: u64,
    connect_failures: u64,
    bytes_total: u64,
    shared_reuse: u64,
    last_connect_ms: u64,
    last_ttfb_ms: u64,
    last_data_at: Option<Instant>,
    last_ok_at: Option<Instant>,
    last_seen_at: Option<Instant>,
    last_failure_at: Option<Instant>,
    last_error: Option<String>,
    last_reason: Option<String>,
}

impl Entry {
    fn verdict(&self, now: Instant) -> &'static str {
        let failed_recently = self
            .last_failure_at
            .map(|f| {
                self.last_data_at.map(|d| f > d).unwrap_or(true)
                    && self.last_ok_at.map(|o| f > o).unwrap_or(true)
            })
            .unwrap_or(false);
        if failed_recently {
            return "failed";
        }
        let fresh_data = self
            .last_data_at
            .map(|t| now.duration_since(t) < VERDICT_STALLED_AFTER)
            .unwrap_or(false);
        if fresh_data {
            return "ok";
        }
        let fresh_ok = self
            .last_ok_at
            .map(|t| now.duration_since(t) < VERDICT_STALLED_AFTER)
            .unwrap_or(false);
        if fresh_ok {
            return "ok";
        }
        if self.upstream_sessions > 0 {
            if self.last_data_at.is_some() {
                "stalled"
            } else {
                "starting"
            }
        } else if self.last_data_at.is_some() || self.last_ok_at.is_some() {
            "ended"
        } else {
            "starting"
        }
    }
}

/// One row of the unified source-plane snapshot (`/api/diag`
/// `streaming.sources[]`).
#[derive(Debug, Clone, Serialize)]
pub struct SourceSnapshot {
    pub channel_id: u32,
    pub channel_name: String,
    pub source_index: u32,
    pub source_kind: &'static str,
    pub position: String,
    pub verdict: &'static str,
    pub upstream_sessions: u32,
    pub subscribers: usize,
    pub last_data_secs_ago: Option<u64>,
    pub last_reason: Option<String>,
    pub last_error: Option<String>,
    pub connect_attempts: u64,
    pub connect_failures: u64,
    pub bytes_total: u64,
    pub shared_reuse: u64,
    pub last_connect_ms: u64,
    pub last_ttfb_ms: u64,
    pub authority: String,
    pub path: String,
}

/// RAII lease for one upstream connection registered with [`SourcePlane::begin_upstream`].
///
/// Dropping the lease without [`UpstreamLease::disarm`] records the upstream
/// close, so every early-return / error path (parse failure, redirect failure,
/// aborted handshake) releases the source's `upstream_sessions` counter. A
/// successful shared stream hands ownership to its reader task and disarms.
pub struct UpstreamLease {
    plane: Arc<SourcePlane>,
    key: SourceKey,
    armed: bool,
}

impl UpstreamLease {
    /// The stream reader now owns the upstream close; do not decrement on drop.
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for UpstreamLease {
    fn drop(&mut self) {
        if self.armed {
            self.plane.end_upstream(self.key, "upstream aborted");
        }
    }
}

#[derive(Default)]
struct Inner {
    sources: HashMap<SourceKey, Entry>,
}

/// The unified source plane (health + shared upstreams + QoS counters).
pub struct SourcePlane {
    inner: Mutex<Inner>,
    pub qos: Arc<QosCounters>,
    pub qos_cfg: QosRuntime,
    http_ts: Arc<HttpTsHub>,
    rtsp: Arc<RtspHub>,
}

impl SourcePlane {
    pub fn new(qos_cfg: QosRuntime) -> Arc<Self> {
        let qos = QosCounters::new();
        Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            qos,
            qos_cfg,
            http_ts: Arc::new(HttpTsHub::default()),
            rtsp: Arc::new(RtspHub::default()),
        })
    }

    // ---- health recording -------------------------------------------------

    /// Register one upstream connection attempt for a source (called before
    /// connecting). Also seeds the entry metadata on first sight.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_upstream(
        self: &Arc<Self>,
        key: SourceKey,
        channel_name: &str,
        kind: SourceKind,
        position: &str,
        authority: &str,
        path: &str,
    ) -> UpstreamLease {
        let mut inner = self.inner.lock().unwrap();
        let e = inner.sources.entry(key).or_insert_with(|| Entry {
            channel_id: key.channel_id,
            channel_name: channel_name.to_string(),
            source_index: key.source_index,
            kind,
            authority: authority.to_string(),
            path: path.to_string(),
            position: position.to_string(),
            upstream_sessions: 0,
            connect_attempts: 0,
            connect_failures: 0,
            bytes_total: 0,
            shared_reuse: 0,
            last_connect_ms: 0,
            last_ttfb_ms: 0,
            last_data_at: None,
            last_ok_at: None,
            last_seen_at: None,
            last_failure_at: None,
            last_error: None,
            last_reason: None,
        });
        if !channel_name.is_empty() {
            e.channel_name = channel_name.to_string();
        }
        e.kind = kind;
        e.position = position.to_string();
        e.authority = authority.to_string();
        e.path = path.to_string();
        e.upstream_sessions = e.upstream_sessions.saturating_add(1);
        e.connect_attempts = e.connect_attempts.saturating_add(1);
        e.last_seen_at = Some(Instant::now());
        e.last_reason = None;
        self.qos
            .shared_upstreams_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        UpstreamLease {
            plane: Arc::clone(self),
            key,
            armed: true,
        }
    }

    /// Record a successful upstream handshake (HTTP response head / RTSP PLAY).
    pub fn note_ready(&self, key: SourceKey, connect_ms: u64, ttfb_ms: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.sources.get_mut(&key) {
            let now = Instant::now();
            e.last_ok_at = Some(now);
            e.last_seen_at = Some(now);
            e.last_connect_ms = connect_ms;
            e.last_ttfb_ms = ttfb_ms;
            e.last_error = None;
            e.last_reason = None;
        }
    }

    /// Record payload bytes arriving from this source's upstream.
    pub fn note_data(&self, key: SourceKey, bytes: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.sources.get_mut(&key) {
            let now = Instant::now();
            e.last_data_at = Some(now);
            e.last_seen_at = Some(now);
            e.bytes_total = e.bytes_total.saturating_add(bytes);
            e.last_error = None;
            e.last_reason = None;
        }
        self.qos.note_upstream_bytes(bytes);
    }

    /// Record a failure. `stage` is `connect` / `request` / `status` / `stream`.
    pub fn note_failure(&self, key: SourceKey, stage: &str, reason: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.sources.get_mut(&key) {
            let now = Instant::now();
            e.last_failure_at = Some(now);
            e.last_seen_at = Some(now);
            e.last_error = Some(reason.to_string());
            e.last_reason = Some(format!("{stage}: {reason}"));
            if stage == "connect" {
                e.connect_failures = e.connect_failures.saturating_add(1);
            }
        }
    }

    /// A shared upstream was reused by another viewer (dedup hit).
    pub fn note_reuse(&self, key: SourceKey) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.sources.get_mut(&key) {
            e.shared_reuse = e.shared_reuse.saturating_add(1);
            e.last_seen_at = Some(Instant::now());
        }
        self.qos
            .shared_dedup_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The upstream connection for a source closed.
    pub fn end_upstream(&self, key: SourceKey, reason: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.sources.get_mut(&key) {
            e.upstream_sessions = e.upstream_sessions.saturating_sub(1);
            if e.last_reason.is_none() {
                e.last_reason = Some(reason.to_string());
            }
        }
    }

    /// Current verdict of one source (used by the watchdog).
    pub fn verdict(&self, key: SourceKey) -> Option<&'static str> {
        let inner = self.inner.lock().unwrap();
        inner
            .sources
            .get(&key)
            .map(|e| e.verdict(Instant::now()))
    }

    /// Keys that currently hold an upstream or delivered data recently — the
    /// watchdog's input list for unicast sources.
    pub fn active_keys(&self) -> Vec<(SourceKey, &'static str)> {
        let inner = self.inner.lock().unwrap();
        let now = Instant::now();
        inner
            .sources
            .iter()
            .filter(|(_, e)| {
                // A recently requested source is "being watched": an active
                // upstream, fresh data, or a recent failure (a connect failure
                // closes the upstream immediately, so `upstream_sessions` is 0
                // and the failure must still reach the watchdog).
                let watched = e
                    .last_seen_at
                    .map(|t| now.duration_since(t) < ACTIVE_WINDOW)
                    .unwrap_or(false);
                watched
                    && (e.upstream_sessions > 0
                        || e.last_data_at
                            .map(|t| now.duration_since(t) < VERDICT_STALLED_AFTER)
                            .unwrap_or(false)
                        || e.verdict(now) == "failed")
            })
            .map(|(k, e)| (*k, e.verdict(now)))
            .collect()
    }

    /// Tear down every shared upstream of one source (called after an automatic
    /// source switch so viewers reconnect through the channel's new active
    /// source instead of lingering on the dead one).
    pub fn drop_upstreams(&self, key: SourceKey) {
        self.http_ts.close_channel(key);
        self.rtsp.close_channel(key);
    }

    #[cfg(test)]
    fn age_for_test(&self, key: SourceKey, secs: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(e) = inner.sources.get_mut(&key) {
            let back = Duration::from_secs(secs);
            e.last_data_at = e.last_data_at.map(|t| t - back);
            e.last_ok_at = e.last_ok_at.map(|t| t - back);
            e.last_failure_at = e.last_failure_at.map(|t| t - back);
        }
    }

    /// Point-in-time snapshot for `/api/diag` (`streaming.sources[]`).
    pub fn snapshot(&self) -> Vec<SourceSnapshot> {
        let inner = self.inner.lock().unwrap();
        let now = Instant::now();
        let subs = self.subscriber_counts();
        let mut rows: Vec<SourceSnapshot> = inner
            .sources
            .iter()
            .map(|(k, e)| SourceSnapshot {
                channel_id: e.channel_id,
                channel_name: e.channel_name.clone(),
                source_index: e.source_index,
                source_kind: e.kind.as_str(),
                position: e.position.clone(),
                verdict: e.verdict(now),
                upstream_sessions: e.upstream_sessions,
                subscribers: subs.get(k).copied().unwrap_or(0),
                last_data_secs_ago: e.last_data_at.map(|t| now.duration_since(t).as_secs()),
                last_reason: e.last_reason.clone(),
                last_error: e.last_error.clone(),
                connect_attempts: e.connect_attempts,
                connect_failures: e.connect_failures,
                bytes_total: e.bytes_total,
                shared_reuse: e.shared_reuse,
                last_connect_ms: e.last_connect_ms,
                last_ttfb_ms: e.last_ttfb_ms,
                authority: e.authority.clone(),
                path: e.path.clone(),
            })
            .collect();
        rows.sort_by_key(|r| (r.channel_id, r.source_index));
        rows
    }

    fn subscriber_counts(&self) -> HashMap<SourceKey, usize> {
        let mut out: HashMap<SourceKey, usize> = HashMap::new();
        for (key, n) in self.http_ts.subscribers() {
            if let Some(k) = key.channel_key() {
                *out.entry(k).or_default() += n;
            }
        }
        for (key, n) in self.rtsp.subscribers() {
            if let Some(k) = key.channel_key() {
                *out.entry(k).or_default() += n;
            }
        }
        out
    }

    /// Global QoS counters snapshot (`/api/diag` `streaming.qos`).
    pub fn qos_snapshot(&self) -> serde_json::Value {
        self.qos.snapshot()
    }

    // ---- shared upstream entry points ------------------------------------

    /// Join (or lead) the shared HTTP-TS upstream for a live/catch-up source.
    pub fn join_http_ts(&self, key: SharedKey) -> HttpTsJoin {
        self.http_ts.join(key)
    }

    /// Join (or lead) the shared RTSP upstream for a source.
    pub fn join_rtsp(&self, key: SharedKey) -> RtspJoin {
        self.rtsp.join(key)
    }

}

// ---------------------------------------------------------------------------
// Shared HTTP-TS upstream
// ---------------------------------------------------------------------------

/// Response head of a shared HTTP upstream, already filtered for relaying.
#[derive(Debug, Clone)]
pub struct SharedHttpHead {
    pub status: u16,
    /// Headers to emit to every viewer (hop-by-hop already removed, Content-Type
    /// fallback applied).
    pub headers: Vec<(String, String)>,
    pub chunked: bool,
    pub content_length: Option<usize>,
}

#[derive(Debug)]
pub struct SharedHttpBody {
    pub head: SharedHttpHead,
    pub rx: broadcast::Receiver<Bytes>,
}

#[derive(Debug, Clone)]
pub struct SharedComplete {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

#[derive(Debug, Clone)]
pub struct SharedError {
    pub status: u16,
    pub message: String,
}

enum HttpTsState {
    Starting,
    Stream {
        head: SharedHttpHead,
        tx: broadcast::Sender<Bytes>,
    },
    /// Buffered answer kept for [`MANIFEST_TTL`] so near-simultaneous viewers
    /// (and a manifest refreshed within the same second) reuse one upstream
    /// fetch instead of connecting again.
    Complete { resp: SharedComplete, at: Instant },
    Failed(SharedError),
}

struct HttpTsSlot {
    state: Mutex<HttpTsState>,
    notify: Notify,
}

pub enum HttpTsJoin {
    Leader(HttpTsLeader),
    Follower(HttpTsFollower),
}

pub struct HttpTsFollower {
    slot: Arc<HttpTsSlot>,
}

pub enum HttpTsResult {
    Body(SharedHttpBody),
    Complete(SharedComplete),
    Failed(SharedError),
}

impl HttpTsFollower {
    /// Wait until the leader either publishes a stream/complete response or
    /// fails. `Notified` is registered before checking the state, so no wakeup
    /// can be lost between the check and the await.
    pub async fn wait(self) -> HttpTsResult {
        loop {
            let notified = self.slot.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Scope the lock guard: no `MutexGuard` may live across the await
            // below, otherwise the handler future stops being `Send`.
            let ready = {
                let state = self.slot.state.lock().unwrap();
                match &*state {
                    HttpTsState::Starting => None,
                    HttpTsState::Stream { head, tx } => Some(HttpTsResult::Body(SharedHttpBody {
                        head: head.clone(),
                        rx: tx.subscribe(),
                    })),
                    HttpTsState::Complete { resp, .. } => {
                        Some(HttpTsResult::Complete(resp.clone()))
                    }
                    HttpTsState::Failed(e) => Some(HttpTsResult::Failed(e.clone())),
                }
            };
            if let Some(result) = ready {
                return result;
            }
            notified.await;
        }
    }
}

pub struct HttpTsLeader {
    hub: Arc<HttpTsHub>,
    key: SharedKey,
    slot: Arc<HttpTsSlot>,
    finished: bool,
}

impl HttpTsLeader {
    /// Publish the connected stream; spawns the reader that fans bytes out to
    /// every viewer and records source health / QoS counters.
    pub fn publish_stream(
        mut self,
        head: SharedHttpHead,
        tcp: TcpStream,
        leftover: Vec<u8>,
        content_length: Option<usize>,
        plane: Arc<SourcePlane>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> SharedHttpBody {
        let (tx, rx) = broadcast::channel::<Bytes>(BROADCAST_CAPACITY);
        {
            let mut state = self.slot.state.lock().unwrap();
            *state = HttpTsState::Stream {
                head: head.clone(),
                tx: tx.clone(),
            };
        }
        self.slot.notify.notify_waiters();
        self.finished = true;

        let hub = Arc::clone(&self.hub);
        let key = self.key.clone();
        let counters = Arc::clone(&plane.qos);
        let source_key = key.channel_key();
        tokio::spawn(async move {
            let _permit = permit;
            let mut tcp = tcp;
            let mut pending = leftover;
            let mut ts = source_key.map(|_| TsContinuity::new(Arc::clone(&counters)));
            // Only tracks how long the stream has had zero subscribers; it must
            // NOT be reset by incoming data, otherwise a stream whose last
            // viewer left keeps reading the upstream forever.
            let mut empty_since: Option<Instant> = None;
            let mut total: u64 = 0;
            loop {
                if !pending.is_empty() {
                    let chunk = std::mem::take(&mut pending);
                    total += chunk.len() as u64;
                    if let Some(k) = source_key {
                        plane.note_data(k, chunk.len() as u64);
                    }
                    if let Some(insp) = ts.as_mut() {
                        insp.feed(&chunk);
                    }
                    let _ = tx.send(Bytes::from(chunk));
                }
                if content_length.map(|l| total >= l as u64).unwrap_or(false) {
                    break;
                }
                if tx.receiver_count() == 0 {
                    let since = *empty_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= SHARED_LINGER {
                        break;
                    }
                } else {
                    empty_since = None;
                }
                let mut buf = vec![0u8; 64 * 1024];
                match tokio::time::timeout(Duration::from_millis(250), tcp.read(&mut buf)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        buf.truncate(n);
                        pending = buf;
                    }
                    Ok(Err(_)) => break,
                    Err(_) => continue,
                }
            }
            if let Some(k) = source_key {
                plane.end_upstream(k, "shared upstream closed");
            }
            hub.forget(&key);
        });

        SharedHttpBody { head, rx }
    }

    /// Publish a fully buffered answer (redirect / manifest / small body) so
    /// every waiting viewer gets the same response without re-connecting.
    pub fn complete(mut self, resp: SharedComplete) {
        {
            let mut state = self.slot.state.lock().unwrap();
            *state = HttpTsState::Complete {
                resp,
                at: Instant::now(),
            };
        }
        self.slot.notify.notify_waiters();
        self.finished = true;
        // Keep the slot briefly: `join` treats a fresh `Complete` as a cached
        // answer and reuses it for `MANIFEST_TTL`.
    }

    /// Publish a failure so every waiting viewer fails fast with the same reason.
    pub fn fail(mut self, err: SharedError) {
        {
            let mut state = self.slot.state.lock().unwrap();
            *state = HttpTsState::Failed(err);
        }
        self.slot.notify.notify_waiters();
        self.finished = true;
        self.hub.forget(&self.key);
    }
}

impl Drop for HttpTsLeader {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = self.slot.state.lock().unwrap();
            *state = HttpTsState::Failed(SharedError {
                status: 502,
                message: "shared upstream handshake aborted".to_string(),
            });
        }
        self.slot.notify.notify_waiters();
        self.hub.forget(&self.key);
    }
}

#[derive(Default)]
struct HttpTsHub {
    slots: Mutex<HashMap<SharedKey, Arc<HttpTsSlot>>>,
}

impl HttpTsHub {
    fn join(self: &Arc<Self>, key: SharedKey) -> HttpTsJoin {
        let mut map = self.slots.lock().unwrap();
        // Drop slots that can no longer be reused: a failed attempt (the next
        // request should retry) or a cached `Complete` past its TTL.
        let mut stale: Vec<SharedKey> = Vec::new();
        for (k, slot) in map.iter() {
            let st = slot.state.lock().unwrap();
            match &*st {
                HttpTsState::Failed(_) => stale.push(k.clone()),
                HttpTsState::Complete { at, .. } if at.elapsed() >= MANIFEST_TTL => {
                    stale.push(k.clone())
                }
                _ => {}
            }
        }
        for k in stale {
            map.remove(&k);
        }
        if let Some(slot) = map.get(&key) {
            // Starting / Stream / fresh Complete: share it.
            return HttpTsJoin::Follower(HttpTsFollower {
                slot: Arc::clone(slot),
            });
        }
        let slot = Arc::new(HttpTsSlot {
            state: Mutex::new(HttpTsState::Starting),
            notify: Notify::new(),
        });
        map.insert(key.clone(), Arc::clone(&slot));
        HttpTsJoin::Leader(HttpTsLeader {
            hub: Arc::clone(self),
            key,
            slot,
            finished: false,
        })
    }

    fn forget(&self, key: &SharedKey) {
        self.slots.lock().unwrap().remove(key);
    }

    fn close_channel(&self, key: SourceKey) {
        let mut map = self.slots.lock().unwrap();
        let keys: Vec<SharedKey> = map
            .keys()
            .filter(|k| k.channel_key() == Some(key))
            .cloned()
            .collect();
        for k in keys {
            if let Some(slot) = map.remove(&k) {
                let mut st = slot.state.lock().unwrap();
                *st = HttpTsState::Failed(SharedError {
                    status: 502,
                    message: "source switched; reconnect".to_string(),
                });
                slot.notify.notify_waiters();
            }
        }
    }

    fn subscribers(&self) -> Vec<(SharedKey, usize)> {
        let map = self.slots.lock().unwrap();
        let mut out = Vec::new();
        for (k, slot) in map.iter() {
            let st = slot.state.lock().unwrap();
            if let HttpTsState::Stream { tx, .. } = &*st {
                let n = tx.receiver_count();
                if n > 0 {
                    out.push((k.clone(), n));
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Shared RTSP upstream
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct SharedRtspBody {
    pub rx: broadcast::Receiver<Bytes>,
}

enum RtspState {
    Starting,
    Ready { tx: broadcast::Sender<Bytes> },
    Failed(SharedError),
}

struct RtspSlot {
    state: Mutex<RtspState>,
    notify: Notify,
}

pub enum RtspJoin {
    Leader(RtspLeader),
    Follower(RtspFollower),
}

pub struct RtspFollower {
    slot: Arc<RtspSlot>,
}

pub enum RtspResult {
    Body(SharedRtspBody),
    Failed(SharedError),
}

impl RtspFollower {
    pub async fn wait(self) -> RtspResult {
        loop {
            let notified = self.slot.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let ready = {
                let state = self.slot.state.lock().unwrap();
                match &*state {
                    RtspState::Starting => None,
                    RtspState::Ready { tx } => Some(RtspResult::Body(SharedRtspBody {
                        rx: tx.subscribe(),
                    })),
                    RtspState::Failed(e) => Some(RtspResult::Failed(e.clone())),
                }
            };
            if let Some(result) = ready {
                return result;
            }
            notified.await;
        }
    }
}

pub struct RtspLeader {
    hub: Arc<RtspHub>,
    key: SharedKey,
    slot: Arc<RtspSlot>,
    finished: bool,
}

impl RtspLeader {
    /// Publish a connected RTSP interleaved stream. The reader task parses
    /// `$`-framed packets, strips the RTP header through the configured jitter
    /// buffer (QoS) and broadcasts ordered TS payloads.
    pub fn publish_stream(
        mut self,
        tcp: TcpStream,
        leftover: Vec<u8>,
        rtp_channel: u8,
        plane: Arc<SourcePlane>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> SharedRtspBody {
        let (tx, rx) = broadcast::channel::<Bytes>(BROADCAST_CAPACITY);
        {
            let mut state = self.slot.state.lock().unwrap();
            *state = RtspState::Ready { tx: tx.clone() };
        }
        self.slot.notify.notify_waiters();
        self.finished = true;

        let hub = Arc::clone(&self.hub);
        let key = self.key.clone();
        let source_key = key.channel_key();
        let qos_cfg = plane.qos_cfg.clone();
        let counters = Arc::clone(&plane.qos);
        tokio::spawn(async move {
            let _permit = permit;
            let mut tcp = tcp;
            let mut buf = leftover;
            let mut jitter = RtpJitter::new(&qos_cfg, Arc::clone(&counters));
            // Zero-subscriber timer: never reset by incoming frames (see HTTP reader).
            let mut empty_since: Option<Instant> = None;
            let watchdog = Duration::from_millis(qos_cfg.jitter_watchdog_ms);
            loop {
                // Drain every complete interleaved frame currently buffered.
                loop {
                    let Some((ch, _len, total)) = crate::upstream::parse_interleaved(&buf) else {
                        break;
                    };
                    let frame = buf[..total].to_vec();
                    buf.drain(..total);
                    if ch == rtp_channel {
                        let payload = &frame[4..];
                        let out = jitter.feed(payload);
                        if !out.is_empty() {
                            if let Some(k) = source_key {
                                plane.note_data(k, out.iter().map(|b| b.len() as u64).sum());
                            }
                            for chunk in out {
                                let _ = tx.send(chunk);
                            }
                        }
                    }
                }
                if tx.receiver_count() == 0 {
                    let since = *empty_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= SHARED_LINGER {
                        break;
                    }
                } else {
                    empty_since = None;
                }
                let mut tmp = vec![0u8; 16 * 1024];
                match tokio::time::timeout(watchdog, tcp.read(&mut tmp)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.len() > 2 * 1024 * 1024 {
                            buf.clear();
                        }
                    }
                    Ok(Err(_)) => break,
                    Err(_) => {
                        // No bytes for one watchdog window: release buffered
                        // packets in order instead of stalling on a gap.
                        let out = jitter.poll_timeout();
                        for chunk in out {
                            let _ = tx.send(chunk);
                        }
                        continue;
                    }
                }
            }
            if let Some(k) = source_key {
                plane.end_upstream(k, "shared RTSP upstream closed");
            }
            hub.forget(&key);
        });

        SharedRtspBody { rx }
    }

    pub fn fail(mut self, err: SharedError) {
        {
            let mut state = self.slot.state.lock().unwrap();
            *state = RtspState::Failed(err);
        }
        self.slot.notify.notify_waiters();
        self.finished = true;
        self.hub.forget(&self.key);
    }
}

impl Drop for RtspLeader {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        {
            let mut state = self.slot.state.lock().unwrap();
            *state = RtspState::Failed(SharedError {
                status: 502,
                message: "shared RTSP handshake aborted".to_string(),
            });
        }
        self.slot.notify.notify_waiters();
        self.hub.forget(&self.key);
    }
}

#[derive(Default)]
struct RtspHub {
    slots: Mutex<HashMap<SharedKey, Arc<RtspSlot>>>,
}

impl RtspHub {
    fn join(self: &Arc<Self>, key: SharedKey) -> RtspJoin {
        let mut map = self.slots.lock().unwrap();
        // A failed attempt is dropped so the next request retries; Starting and
        // Ready both share the slot (Starting waits, Ready subscribes).
        let stale: Vec<SharedKey> = map
            .iter()
            .filter(|(_, slot)| matches!(*slot.state.lock().unwrap(), RtspState::Failed(_)))
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            map.remove(&k);
        }
        if let Some(slot) = map.get(&key) {
            return RtspJoin::Follower(RtspFollower {
                slot: Arc::clone(slot),
            });
        }
        let slot = Arc::new(RtspSlot {
            state: Mutex::new(RtspState::Starting),
            notify: Notify::new(),
        });
        map.insert(key.clone(), Arc::clone(&slot));
        RtspJoin::Leader(RtspLeader {
            hub: Arc::clone(self),
            key,
            slot,
            finished: false,
        })
    }

    fn forget(&self, key: &SharedKey) {
        self.slots.lock().unwrap().remove(key);
    }

    fn close_channel(&self, key: SourceKey) {
        let mut map = self.slots.lock().unwrap();
        let keys: Vec<SharedKey> = map
            .keys()
            .filter(|k| k.channel_key() == Some(key))
            .cloned()
            .collect();
        for k in keys {
            if let Some(slot) = map.remove(&k) {
                let mut st = slot.state.lock().unwrap();
                *st = RtspState::Failed(SharedError {
                    status: 502,
                    message: "source switched; reconnect".to_string(),
                });
                slot.notify.notify_waiters();
            }
        }
    }

    fn subscribers(&self) -> Vec<(SharedKey, usize)> {
        let map = self.slots.lock().unwrap();
        let mut out = Vec::new();
        for (k, slot) in map.iter() {
            let st = slot.state.lock().unwrap();
            if let RtspState::Ready { tx } = &*st {
                let n = tx.receiver_count();
                if n > 0 {
                    out.push((k.clone(), n));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_key_separates_channel_sources_and_replay_positions() {
        let a = SharedKey::channel(SourceKey::new(7, 0), "/index.m3u8", "live");
        let b = SharedKey::channel(SourceKey::new(7, 0), "/index.m3u8", "catchup:123");
        let c = SharedKey::channel(SourceKey::new(7, 1), "/index.m3u8", "live");
        let d = SharedKey::channel(SourceKey::new(7, 0), "/seg1.ts", "live");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_eq!(a.channel_key(), Some(SourceKey::new(7, 0)));
        assert_eq!(SharedKey::raw("Host:80", "/a", "live").channel_key(), None);
    }

    #[test]
    fn source_verdict_tracks_starting_ok_stalled_failed() {
        let plane = SourcePlane::new(QosRuntime::default());
        let key = SourceKey::new(1, 0);
        plane.begin_upstream(key, "CCTV-1", SourceKind::HttpTs, "live", "h:80", "/a");
        assert_eq!(plane.verdict(key), Some("starting"));
        plane.note_ready(key, 12, 30);
        assert_eq!(plane.verdict(key), Some("ok"));
        plane.note_failure(key, "connect", "connection refused");
        assert_eq!(plane.verdict(key), Some("failed"));
        // A later data packet clears the failure.
        plane.note_data(key, 1024);
        assert_eq!(plane.verdict(key), Some("ok"));
        plane.end_upstream(key, "closed");
        // Recently proven alive: still `ok` right after the upstream closes.
        assert_eq!(plane.verdict(key), Some("ok"));
        plane.age_for_test(key, 10);
        assert_eq!(plane.verdict(key), Some("ended"));
    }

    #[tokio::test]
    async fn http_ts_hub_shares_one_upstream_and_caches_buffered_answers() {
        let plane = SourcePlane::new(QosRuntime::default());
        let key = SharedKey::channel(SourceKey::new(3, 0), "/live.ts", "live");
        let leader = match plane.join_http_ts(key.clone()) {
            HttpTsJoin::Leader(l) => l,
            _ => panic!("first join must lead"),
        };
        let follower = match plane.join_http_ts(key.clone()) {
            HttpTsJoin::Follower(f) => f,
            _ => panic!("second join must follow the leader"),
        };
        let resp = SharedComplete {
            status: 200,
            headers: vec![("Content-Type".to_string(), "video/mp2t".to_string())],
            body: Bytes::from_static(b"payload"),
        };
        leader.complete(resp.clone());
        match follower.wait().await {
            HttpTsResult::Complete(c) => assert_eq!(c.body, resp.body),
            _ => panic!("follower must receive the leader's answer"),
        }
        // Within the TTL a new request reuses the cached answer (no new upstream).
        match plane.join_http_ts(key) {
            HttpTsJoin::Follower(f) => match f.wait().await {
                HttpTsResult::Complete(c) => assert_eq!(c.body, resp.body),
                _ => panic!("cached answer expected"),
            },
            _ => panic!("cached slot must be reused"),
        }
    }

    #[test]
    fn active_keys_lists_watched_sources_including_connect_failures() {
        let plane = SourcePlane::new(QosRuntime::default());
        let key = SourceKey::new(2, 1);
        plane.begin_upstream(key, "CCTV-2", SourceKind::Rtsp, "live", "h:554", "/x");
        let active = plane.active_keys();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0, key);
        // A failed connect closes the upstream (sessions back to 0) but the
        // source stays watched briefly so the watchdog can still switch it.
        plane.note_failure(key, "connect", "connection refused");
        plane.end_upstream(key, "connect failed");
        let active = plane.active_keys();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].1, "failed");
    }
}

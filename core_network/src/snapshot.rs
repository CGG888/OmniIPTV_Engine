//! Channel snapshot (still image) — rtp2httpd-compatible player protocol.
//!
//! A player asks for a preview image on the **same URL it plays** and decides
//! what it got from the response `Content-Type`:
//!
//! * `X-Request-Snapshot: 1` (request header), or
//! * `Accept: image/jpeg` (request header), or
//! * `?snapshot=1` (query parameter)
//!
//! Answer with `Content-Type: image/jpeg` + the JPEG body to serve a snapshot;
//! **any failure must fall through to the normal media stream** on the same
//! connection — players send the header unconditionally and rely on the content
//! type to tell "this server does not do snapshots" from "here is an image".
//! That fallback rule is why nothing is written to the client until a JPEG is in
//! hand.
//!
//! ## How a frame is obtained (fastest first, `prefer = auto`)
//!
//! 1. **Reuse the channel that is already playing** (`prefer = channel`): the
//!    per-channel [`crate::channel::GopCache`] holds the newest
//!    `random_access_indicator` frame plus the frames after it, so decoding can
//!    start immediately with **zero extra uplink** — no new join, no new unicast
//!    burst.
//! 2. **Operator FCC unicast burst** (`prefer = fcc`): the burst starts at an
//!    I-frame, so the picture is decodable after a few hundred KB instead of
//!    waiting for the multicast's next IDR. Costs a second unicast pull while
//!    the multicast is also running, so it is only used when nobody is watching
//!    that group (or when the request itself carries `?fcc=`).
//! 3. **Join the multicast group** and wait for the next IDR (≤1 GOP).
//!
//! Decoding is delegated to an **external `ffmpeg`** — rtp2httpd does the same,
//! and linking a decoder is not an option here (binary size + a codec matrix that
//! would have to cover H.264 and HEVC). No new Rust dependency is introduced.
//!
//! Everything is bounded: total timeout (kills ffmpeg), bytes fed per source,
//! one ffmpeg per channel at a time (single-flight), a global concurrency cap, and
//! a short result TTL so a channel list asking for 50 previews does not spawn 50
//! decoders.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use omni_compat::AtomicU64;
use tracing::{debug, info};

use crate::channel::{ChannelKey, ChannelRegistry};

/// Which source to prefer when several could serve a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefer {
    /// Reuse an active channel; fall back to FCC, then to a multicast join.
    Auto,
    /// Only reuse an active channel (never opens a second pull).
    Channel,
    /// Only the operator's FCC burst (falls back to a join when absent).
    Fcc,
}

impl Prefer {
    /// Parse the `[snapshot] prefer` key; unknown values keep `Auto`.
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "channel" | "active" => Prefer::Channel,
            "fcc" | "unicast" => Prefer::Fcc,
            _ => Prefer::Auto,
        }
    }

    /// The `[snapshot] prefer` spelling (round-trips with [`Prefer::parse`]).
    pub fn as_str(self) -> &'static str {
        match self {
            Prefer::Auto => "auto",
            Prefer::Channel => "channel",
            Prefer::Fcc => "fcc",
        }
    }
}

/// `[snapshot]` tunables. **Disabled by default** — matching rtp2httpd's
/// `video-snapshot = no`, because decoding needs a capable CPU (or hardware
/// acceleration) and this engine also runs on small MIPS routers.
#[derive(Debug, Clone)]
pub struct SnapshotCfg {
    /// Master switch. Read live (atomic) so the settings page can toggle it
    /// without a restart.
    pub enabled: bool,
    /// Decoder executable (`ffmpeg` from `PATH` by default). Point it at a
    /// static build or one with the codecs you need: OpenWrt's official
    /// `ffmpeg` package has h264/hevc stripped.
    pub ffmpeg_path: String,
    /// Extra decoder arguments, inserted **before** `-i` (that is where global
    /// flags such as `-hwaccel none|auto|vaapi|qsv|v4l2m2m` belong).
    pub ffmpeg_args: String,
    /// Total budget for one snapshot (source + decode). On expiry the decoder
    /// is killed and the request falls through to the media stream.
    pub timeout_ms: u64,
    /// How long a produced JPEG may be reused (`0` disables the cache).
    pub cache_ttl_ms: u64,
    /// Maximum decoders running at the same time (hardware decoders are usually
    /// the binding limit, not the CPU).
    pub max_concurrent: usize,
    /// Downscale the image to this width (`0` = source resolution). A channel
    /// wall only needs a thumbnail, and a smaller JPEG encodes faster.
    pub max_width: u32,
    /// Source preference (see [`Prefer`]).
    pub prefer: Prefer,
    /// Per-channel I-frame cache: how many KB of "newest IDR + following frames"
    /// to keep for **active** channels (`0` disables the cache, which turns the
    /// reuse path back into "wait for the next IDR").
    pub gop_cache_kb: usize,
}

impl Default for SnapshotCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            ffmpeg_path: "ffmpeg".to_string(),
            ffmpeg_args: "-hwaccel none".to_string(),
            // Tuned for how players actually use this: a channel list asks for a
            // whole wall of previews at once, so a single request may wait behind
            // others — 2 s answered "busy"/"timeout" far too often in the field.
            timeout_ms: 3500,
            cache_ttl_ms: 30_000,
            max_concurrent: 6,
            max_width: 0,
            prefer: Prefer::Auto,
            gop_cache_kb: 2048,
        }
    }
}

impl SnapshotCfg {
    /// Per-channel cache budget in bytes (`0` = disabled).
    pub fn gop_cap_bytes(&self) -> usize {
        self.gop_cache_kb.saturating_mul(1024)
    }
}

/// Bytes fed to the decoder before a source gives up (per snapshot). Enough for
/// a 1080p IDR plus the frames around it; ffmpeg stops reading once it has a
/// picture, and the snapshot path kills it then.
const SOURCE_BUDGET_BYTES: usize = 4 << 20;

/// How long a duplicate request waits for the in-flight snapshot of the same
/// channel before it gives up and falls through to the media stream.
const COALESCE_WAIT: Duration = Duration::from_millis(1500);

/// How long a **failed** snapshot is remembered per channel. A channel list asks
/// for the same broken channel repeatedly (scroll, refresh, retry); without this
/// every one of those starts another failing pipeline and adds latency to the
/// whole wall.
const FAIL_TTL: Duration = Duration::from_secs(5);

/// How long a request waits for a free decoder slot before answering "busy".
///
/// Deliberately short: the slot is the resource a preview wall competes for, and
/// a preview that cannot be produced promptly is better answered promptly (the
/// player falls back to its own decode) than after a long queue that ends the
/// same way. Waiting here also delays every other channel's preview.
const SLOT_WAIT: Duration = Duration::from_millis(500);

/// Hard cap on the **unicast** share of a request's budget.
///
/// The operator either answers the FCC signaling within tens of milliseconds or
/// not at all, so a long unicast attempt only steals time from the multicast
/// join — which is the path that always works, but needs a join plus up to one
/// GOP before a decodable IDR arrives. Field evidence: a dead FCC server ate a
/// whole 2 s budget and left the multicast attempt 200 ms, so no snapshot could
/// ever be produced on those channels.
const FCC_SHARE_MAX_MS: u64 = 800;

/// How long a group whose FCC attempt delivered **no media at all** is skipped.
///
/// A channel wall asks for many previews; without this, every one of them pays
/// the unicast share against a server that is not answering (and hammers the
/// operator's signaling server that playback also depends on).
const FCC_COOLDOWN: Duration = Duration::from_secs(60);

/// Cap on cached channel entries: a JPEG is tens of KB, so this bounds the hub's
/// memory on a router while still covering a whole channel list.
const MAX_CACHE_ENTRIES: usize = 256;

/// How long a produced image stays available as a **stale** fallback.
///
/// Returning to a channel the viewer left must not cost another decode: the last
/// good picture keeps being served past its fresh window (`cache_ttl_ms`), and a
/// background refresh replaces it. Without this, a channel list that is opened
/// again after the TTL looks exactly like a wall that has never been rendered.
fn stale_keep(cfg: &SnapshotCfg) -> Duration {
    Duration::from_millis(cfg.cache_ttl_ms.saturating_mul(4)).max(Duration::from_secs(600))
}

/// Drop entries that are past `keep` and then the oldest ones beyond the cap.
fn prune_cache(cache: &mut HashMap<ChannelKey, CacheEntry>, keep: Duration) {
    let now = Instant::now();
    cache.retain(|_, e| now.duration_since(e.at) < keep);
    while cache.len() > MAX_CACHE_ENTRIES {
        let oldest = cache
            .iter()
            .min_by_key(|(_, e)| e.at)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                cache.remove(&k);
            }
            None => break,
        }
    }
}

/// How long a snapshot waits for an **active** channel's I-frame cache to open,
/// when the channel is already being watched but no IDR has been cached yet. The
/// IDR is at most one GOP away, and waiting costs no extra uplink — unlike
/// pulling a second copy of the same group.
const GOP_CACHE_WAIT_MS: u64 = 1200;

/// Cap on captured decoder stderr (kept for the log/error string).
const STDERR_CAP: usize = 2048;

/// One immutable snapshot of the counters (safe to serialize into `/api/diag`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SnapshotStats {
    pub requests: u64,
    /// Served straight from the TTL cache.
    pub cache_hits: u64,
    /// Joined an in-flight snapshot of the same channel instead of decoding.
    pub coalesced: u64,
    /// JPEGs produced (cache hits included).
    pub ok: u64,
    /// Refused because the concurrency cap / another snapshot held the slot.
    pub busy: u64,
    /// Failed (decoder missing, no source, timeout, decode error).
    pub failed: u64,
    /// Bytes of the most recent image.
    pub last_bytes: u64,
    /// Duration of the most recent successful snapshot (ms).
    pub last_ms: u64,
    /// Cache hits + produced images, for quick hit-rate math.
    pub gop_cache_hits: u64,
    pub gop_cache_misses: u64,
}

#[derive(Default)]
struct Counters {
    requests: AtomicU64,
    cache_hits: AtomicU64,
    coalesced: AtomicU64,
    ok: AtomicU64,
    busy: AtomicU64,
    failed: AtomicU64,
    last_bytes: AtomicU64,
    last_ms: AtomicU64,
    gop_cache_hits: AtomicU64,
    gop_cache_misses: AtomicU64,
}

struct CacheEntry {
    at: Instant,
    /// `Ok` = a produced image; `Err` = why it failed (negative cache).
    result: Result<Arc<Vec<u8>>, String>,
}

/// In-flight snapshot of one channel: duplicates wait on `cv` for its result.
struct Flight {
    result: Mutex<Option<Result<Arc<Vec<u8>>, String>>>,
    cv: Condvar,
}

/// Shared snapshot engine (one per front server, reachable through the
/// channel registry so the web API can report its counters).
pub struct SnapshotHub {
    cfg: RwLock<SnapshotCfg>,
    enabled: AtomicBool,
    /// `key -> (produced_at, jpeg)`.
    cache: Mutex<HashMap<ChannelKey, CacheEntry>>,
    /// `key -> in-flight decode`.
    flights: Mutex<HashMap<ChannelKey, Arc<Flight>>>,
    /// `key -> when its FCC attempt last came back with no media at all`.
    fcc_cold: Mutex<HashMap<ChannelKey, Instant>>,
    /// Channels with a background stale-image refresh in flight.
    refreshing: Mutex<HashSet<ChannelKey>>,
    /// Occupied decoder slots + condition variable for the cap.
    slots: Mutex<usize>,
    slots_cv: Condvar,
    counters: Counters,
}

impl SnapshotHub {
    pub fn new(cfg: SnapshotCfg) -> Arc<Self> {
        let enabled = cfg.enabled;
        Arc::new(Self {
            cfg: RwLock::new(cfg),
            enabled: AtomicBool::new(enabled),
            cache: Mutex::new(HashMap::new()),
            flights: Mutex::new(HashMap::new()),
            fcc_cold: Mutex::new(HashMap::new()),
            refreshing: Mutex::new(HashSet::new()),
            slots: Mutex::new(0),
            slots_cv: Condvar::new(),
            counters: Counters::default(),
        })
    }

    /// Current configuration (clone; the lock is never held across I/O).
    pub fn cfg(&self) -> SnapshotCfg {
        self.cfg.read().unwrap().clone()
    }

    /// Replace the configuration (settings page save). The master switch is
    /// applied live; other values take effect for the next snapshot.
    pub fn set_cfg(&self, cfg: SnapshotCfg) {
        self.enabled.store(cfg.enabled, Ordering::Release);
        *self.cfg.write().unwrap() = cfg;
    }

    /// Is the feature switched on right now?
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Live toggle (settings page), leaving the other keys untouched.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
        if let Ok(mut cfg) = self.cfg.write() {
            cfg.enabled = on;
        }
    }

    pub fn stats(&self) -> SnapshotStats {
        let c = &self.counters;
        SnapshotStats {
            requests: c.requests.load(Ordering::Relaxed),
            cache_hits: c.cache_hits.load(Ordering::Relaxed),
            coalesced: c.coalesced.load(Ordering::Relaxed),
            ok: c.ok.load(Ordering::Relaxed),
            busy: c.busy.load(Ordering::Relaxed),
            failed: c.failed.load(Ordering::Relaxed),
            last_bytes: c.last_bytes.load(Ordering::Relaxed),
            last_ms: c.last_ms.load(Ordering::Relaxed),
            gop_cache_hits: c.gop_cache_hits.load(Ordering::Relaxed),
            gop_cache_misses: c.gop_cache_misses.load(Ordering::Relaxed),
        }
    }

    /// Produce (or reuse) one JPEG for `key`.
    ///
    /// `fcc` is the operator's FCC server from the request's `?fcc=` (only the
    /// player knows it), `fcc_iface` the configured FCC egress interface.
    pub fn snapshot(
        self: &Arc<Self>,
        registry: &Arc<ChannelRegistry>,
        key: &ChannelKey,
        peer: SocketAddr,
        fcc: Option<SocketAddr>,
        fcc_iface: Option<&str>,
    ) -> Result<Arc<Vec<u8>>, String> {
        let cfg = self.cfg();
        if !cfg.enabled {
            return Err("snapshot disabled".to_string());
        }
        self.counters.requests.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();

        // 1. Cache. Three outcomes:
        //    * a **fresh** image: answer with it, no work at all;
        //    * a **stale** image: answer with it *and* refresh in the background,
        //      so a channel the viewer left and came back to never waits for a
        //      decode again (the picture is at most one refresh old);
        //    * a recent failure: answer that failure without another pipeline.
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(e) = cache.get(key) {
                let age = started.duration_since(e.at);
                match &e.result {
                    Ok(bytes) if age < Duration::from_millis(cfg.cache_ttl_ms) => {
                        let bytes = Arc::clone(bytes);
                        drop(cache);
                        self.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
                        self.counters.ok.fetch_add(1, Ordering::Relaxed);
                        self.counters
                            .last_bytes
                            .store(bytes.len() as u64, Ordering::Relaxed);
                        debug!(
                            "snapshot {}:{}: {} B from cache (fresh, age {} ms)",
                            key.mcast_ip,
                            key.port,
                            bytes.len(),
                            age.as_millis()
                        );
                        return Ok(bytes);
                    }
                    Ok(bytes) => {
                        let bytes = Arc::clone(bytes);
                        drop(cache);
                        self.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
                        self.counters.ok.fetch_add(1, Ordering::Relaxed);
                        self.counters
                            .last_bytes
                            .store(bytes.len() as u64, Ordering::Relaxed);
                        info!(
                            "snapshot {}:{}: {} B from cache (stale, age {} ms) — refreshing in \
                             the background",
                            key.mcast_ip,
                            key.port,
                            bytes.len(),
                            age.as_millis()
                        );
                        self.spawn_refresh(registry, key, peer, fcc, fcc_iface);
                        return Ok(bytes);
                    }
                    Err(reason) if age < FAIL_TTL => {
                        let reason = reason.clone();
                        drop(cache);
                        self.counters.cache_hits.fetch_add(1, Ordering::Relaxed);
                        return Err(format!("{} (cached for {} s)", reason, FAIL_TTL.as_secs()));
                    }
                    Err(_) => {}
                }
                cache.remove(key);
            }
        }

        // 2. Single-flight: identical concurrent requests share one decode.
        let (flight, mine) = {
            let mut flights = self.flights.lock().unwrap();
            match flights.get(key) {
                Some(f) => (Arc::clone(f), false),
                None => {
                    let f = Arc::new(Flight {
                        result: Mutex::new(None),
                        cv: Condvar::new(),
                    });
                    flights.insert(key.clone(), Arc::clone(&f));
                    (f, true)
                }
            }
        };
        if !mine {
            let mut guard = flight.result.lock().unwrap();
            let deadline = Instant::now() + COALESCE_WAIT;
            while guard.is_none() {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err("snapshot already in flight (wait timed out)".to_string());
                }
                let (g, _) = flight.cv.wait_timeout(guard, left).unwrap();
                guard = g;
            }
            let res = guard.clone().unwrap();
            drop(guard);
            self.counters.coalesced.fetch_add(1, Ordering::Relaxed);
            return res.map(|b| {
                self.counters.ok.fetch_add(1, Ordering::Relaxed);
                b
            });
        }

        // 3. We own this channel's decode: take a decoder slot (bounded wait).
        let produced = match self.acquire_slot(&cfg) {
            Some(()) => {
                let r = self.produce(registry, key, peer, fcc, fcc_iface, &cfg, cfg.timeout_ms);
                self.release_slot();
                r
            }
            None => {
                self.counters.busy.fetch_add(1, Ordering::Relaxed);
                Err(format!(
                    "snapshot concurrency cap reached ({} decoders busy)",
                    cfg.max_concurrent
                ))
            }
        };

        // 4. Publish to waiters, update the cache, clear the flight.
        let mapped = produced.map(Arc::new);
        {
            let mut guard = flight.result.lock().unwrap();
            *guard = Some(mapped.clone());
            flight.cv.notify_all();
        }
        self.flights.lock().unwrap().remove(key);
        match &mapped {
            Ok(bytes) => {
                self.store(key.clone(), Ok(Arc::clone(bytes)), &cfg);
                self.counters.ok.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .last_bytes
                    .store(bytes.len() as u64, Ordering::Relaxed);
                self.counters
                    .last_ms
                    .store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            Err(reason) => {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                // Negative cache: a channel list keeps asking for the same broken
                // channel, and a repeat must not cost another full pipeline.
                self.store(key.clone(), Err(reason.clone()), &cfg);
            }
        }
        mapped
    }

    fn acquire_slot(&self, cfg: &SnapshotCfg) -> Option<()> {
        let cap = cfg.max_concurrent.max(1);
        let deadline = Instant::now() + SLOT_WAIT;
        let mut busy = self.slots.lock().unwrap();
        while *busy >= cap {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let (g, _) = self.slots_cv.wait_timeout(busy, left).unwrap();
            busy = g;
        }
        *busy += 1;
        Some(())
    }

    fn release_slot(&self) {
        let mut busy = self.slots.lock().unwrap();
        *busy = busy.saturating_sub(1);
        self.slots_cv.notify_one();
    }

    /// Remember that this group's FCC server delivered nothing at all.
    fn mark_fcc_cold(&self, key: &ChannelKey) {
        self.fcc_cold
            .lock()
            .unwrap()
            .insert(key.clone(), Instant::now());
    }

    /// Insert a result into the cache (bounded by [`stale_keep`] and
    /// [`MAX_CACHE_ENTRIES`]). `cache_ttl_ms == 0` disables caching entirely.
    fn store(&self, key: ChannelKey, result: Result<Arc<Vec<u8>>, String>, cfg: &SnapshotCfg) {
        if cfg.cache_ttl_ms == 0 {
            return;
        }
        let mut cache = self.cache.lock().unwrap();
        prune_cache(&mut cache, stale_keep(cfg));
        cache.insert(
            key,
            CacheEntry {
                at: Instant::now(),
                result,
            },
        );
    }

    /// Refresh a **stale** image in the background. The caller has already been
    /// answered from the cache, so this only makes the next visit cheap; at most
    /// one refresh per channel, and it never blocks a client.
    fn spawn_refresh(
        self: &Arc<Self>,
        registry: &Arc<ChannelRegistry>,
        key: &ChannelKey,
        peer: SocketAddr,
        fcc: Option<SocketAddr>,
        fcc_iface: Option<&str>,
    ) {
        {
            let mut set = self.refreshing.lock().unwrap();
            if !set.insert(key.clone()) {
                return; // a refresh for this channel is already running
            }
        }
        let hub = Arc::clone(self);
        let registry = Arc::clone(registry);
        let key = key.clone();
        let iface = fcc_iface.map(|s| s.to_string());
        let cfg = self.cfg();
        thread::spawn(move || {
            let started = Instant::now();
            let result = hub.produce(
                &registry,
                &key,
                peer,
                fcc,
                iface.as_deref(),
                &cfg,
                cfg.timeout_ms,
            );
            match result {
                Ok(bytes) => {
                    let bytes = Arc::new(bytes);
                    hub.store(key.clone(), Ok(Arc::clone(&bytes)), &cfg);
                    hub.counters.ok.fetch_add(1, Ordering::Relaxed);
                    hub.counters
                        .last_bytes
                        .store(bytes.len() as u64, Ordering::Relaxed);
                    info!(
                        "snapshot {}:{}: background refresh done in {} ms ({} B)",
                        key.mcast_ip,
                        key.port,
                        started.elapsed().as_millis(),
                        bytes.len()
                    );
                }
                Err(e) => debug!(
                    "snapshot {}:{}: background refresh failed ({}), keeping the stale image",
                    key.mcast_ip, key.port, e
                ),
            }
            hub.refreshing.lock().unwrap().remove(&key);
        });
    }

    /// Whether this group's FCC server is still in the "delivered nothing"
    /// cooling-down state.
    fn fcc_is_cold(&self, key: &ChannelKey) -> bool {
        let mut cold = self.fcc_cold.lock().unwrap();
        match cold.get(key) {
            Some(at) if Instant::now().duration_since(*at) < FCC_COOLDOWN => true,
            Some(_) => {
                cold.remove(key);
                false
            }
            None => false,
        }
    }

    /// Run the source chain of `prefer` and decode the first source that
    /// produces bytes.
    fn produce(
        &self,
        registry: &Arc<ChannelRegistry>,
        key: &ChannelKey,
        peer: SocketAddr,
        fcc: Option<SocketAddr>,
        fcc_iface: Option<&str>,
        cfg: &SnapshotCfg,
        budget_ms: u64,
    ) -> Result<Vec<u8>, String> {
        let started = Instant::now();
        // Split the budget by **phase** instead of letting the first source eat it
        // all: the cache probe and the unicast attempt get a bounded share each,
        // and the multicast join — the path that always works — keeps the rest.
        // (A dead FCC server previously consumed the whole budget and left the
        // multicast attempt 200 ms, so no snapshot could ever be produced.)
        let budget = budget_ms.max(600);
        let deadline = started + Duration::from_millis(budget);
        let cache_deadline =
            started + Duration::from_millis((budget / 4).min(GOP_CACHE_WAIT_MS).max(200));
        let fcc_deadline =
            started + Duration::from_millis((budget / 4).min(FCC_SHARE_MAX_MS).max(300));
        let remaining_until = |d: Instant| {
            d.saturating_duration_since(Instant::now())
                .as_millis()
                .max(200) as u64
        };
        let mut errors: Vec<String> = Vec::new();

        // (1) Reuse the channel that is already playing: the cached I-frame plus
        // the frames after it — no new join, no new unicast pull.
        if matches!(cfg.prefer, Prefer::Auto | Prefer::Channel) {
            match registry.snapshot_blob(key) {
                Some(blob) if !blob.is_empty() => {
                    self.counters.gop_cache_hits.fetch_add(1, Ordering::Relaxed);
                    info!(
                        "snapshot {}:{}: {} B from the channel's I-frame cache after {} ms",
                        key.mcast_ip,
                        key.port,
                        blob.len(),
                        started.elapsed().as_millis()
                    );
                    return decode_with_ffmpeg(
                        cfg,
                        remaining_until(deadline),
                        move |stdin, _done| stdin.write_all(&blob),
                    );
                }
                _ => {
                    self.counters
                        .gop_cache_misses
                        .fetch_add(1, Ordering::Relaxed);
                    // The group is being watched but its cache has not seen an IDR
                    // yet (at most one GOP away): wait for it rather than pulling a
                    // second copy of the stream — this is the "zero extra uplink"
                    // promise of `prefer = auto`, and it also avoids demoting the
                    // sole viewer's direct path to the shared pipe fan-out.
                    if matches!(cfg.prefer, Prefer::Auto) && registry.is_active(key) {
                        while Instant::now() < cache_deadline {
                            thread::sleep(Duration::from_millis(50));
                            if let Some(blob) = registry.snapshot_blob(key) {
                                if !blob.is_empty() {
                                    self.counters.gop_cache_hits.fetch_add(1, Ordering::Relaxed);
                                    info!(
                                        "snapshot {}:{}: I-frame cache opened after {} ms ({} B)",
                                        key.mcast_ip,
                                        key.port,
                                        started.elapsed().as_millis(),
                                        blob.len()
                                    );
                                    return decode_with_ffmpeg(
                                        cfg,
                                        remaining_until(deadline),
                                        move |stdin, _done| stdin.write_all(&blob),
                                    );
                                }
                            }
                        }
                    }
                    if cfg.prefer == Prefer::Channel {
                        return Err(
                            "channel I-frame cache is empty (nobody is watching)".to_string()
                        );
                    }
                }
            }
        }

        // (2) The operator's FCC burst, which starts at an I-frame. Bounded: the
        // multicast join below is the path that always works and must keep the
        // larger share of the budget.
        if matches!(cfg.prefer, Prefer::Auto | Prefer::Fcc) {
            if let Some(server) = fcc {
                if self.fcc_is_cold(key) {
                    errors.push(format!(
                        "fcc: skipped — the last attempt received no media (cooling down {} s)",
                        FCC_COOLDOWN.as_secs()
                    ));
                } else {
                    let iface = fcc_iface.map(|s| s.to_string());
                    let attempt = feed_from_fcc(
                        cfg,
                        key.mcast_ip,
                        key.port,
                        server,
                        iface.as_deref(),
                        remaining_until(fcc_deadline),
                    );
                    if attempt.fed == 0 {
                        self.mark_fcc_cold(key);
                    }
                    match attempt.result {
                        Ok(jpeg) => return Ok(jpeg),
                        Err(e) => errors.push(format!("fcc: {}", e)),
                    }
                }
            } else if cfg.prefer == Prefer::Fcc {
                errors.push("fcc: no ?fcc=<ip:port> on the request".to_string());
            }
        }

        // (3) Join the group and wait for its next IDR.
        match feed_from_multicast(registry, key, peer, cfg, remaining_until(deadline)) {
            Ok(jpeg) => Ok(jpeg),
            Err(e) => {
                errors.push(format!("multicast: {}", e));
                Err(errors.join("; "))
            }
        }
    }
}

/// Does this request ask for a snapshot? (`X-Request-Snapshot` / `Accept` /
/// `?snapshot=1` — the three rtp2httpd spellings.)
pub fn wants_snapshot(head: &[u8], query: Option<&str>) -> bool {
    if query_wants_snapshot(query) {
        return true;
    }
    let text = String::from_utf8_lossy(head);
    for (i, line) in text.split("\r\n").enumerate() {
        if i == 0 {
            continue; // request line
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("x-request-snapshot") {
            // Header present = snapshot requested; `0`/`false` explicitly opts
            // out (a player probing with a variable value).
            let v = value.to_ascii_lowercase();
            if v != "0" && v != "false" {
                return true;
            }
        }
        if name.eq_ignore_ascii_case("accept") && value.to_ascii_lowercase().contains("image/jpeg")
        {
            return true;
        }
    }
    false
}

/// `?snapshot=1` (also accepts `true`/`yes`), the query spelling.
pub fn query_wants_snapshot(query: Option<&str>) -> bool {
    let Some(q) = query else {
        return false;
    };
    q.split('&').any(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        k.eq_ignore_ascii_case("snapshot")
            && matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "" | "1" | "true" | "yes" | "on"
            )
    })
}

/// The JPEG response for a successful snapshot.
pub fn jpeg_response(jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(jpeg.len() + 192);
    out.extend_from_slice(
        format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: image/jpeg\r\n\
             Content-Length: {}\r\n\
             Cache-Control: no-store\r\n\
             Connection: close\r\n\
             X-Snapshot: supported\r\n\
             X-Forwarded-By: OmniIPTV-Engine/1.0\r\n\r\n",
            jpeg.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(jpeg);
    out
}

/// Extra argument pair advertised on ordinary media responses (and HEAD probes)
/// while the feature is on, so a player can discover support without a request.
pub const SUPPORTED_HEADER: &str = "X-Snapshot: supported\r\n";

// ---------------------------------------------------------------------------
// Decoder plumbing
// ---------------------------------------------------------------------------

/// Build the decoder argv: user arguments first (global flags such as
/// `-hwaccel` belong before `-i`), then the one-image-to-JPEG pipeline.
fn ffmpeg_argv(cfg: &SnapshotCfg) -> Vec<String> {
    let mut argv: Vec<String> = vec![cfg.ffmpeg_path.clone()];
    argv.extend(
        cfg.ffmpeg_args
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
    );
    argv.extend(
        [
            "-hide_banner",
            "-loglevel",
            "error",
            // The pipe carries MPEG-TS and nothing else: say so instead of making
            // ffmpeg probe for a format. A probe can eat the whole deadline on a
            // trickling live stream (field: "Invalid data found" on a pipe that
            // had not produced enough bytes to identify itself yet).
            "-f",
            "mpegts",
            // Live input: start on the first frame instead of buffering for
            // analysis.
            "-fflags",
            "+nobuffer",
            "-flags",
            "low_delay",
            // Generous enough to see a PAT/PMT even when the feed starts in the
            // middle of the PSI interval (32 KB was too small: the tables repeat
            // every ~100 ms, and ffmpeg gives up when it cannot identify the
            // program). 256 KB ≈ 0.2 s of a 9 Mbps stream.
            "-probesize",
            "262144",
            "-analyzeduration",
            "1000000",
            // NOTE: no `-skip_frame nokey`. It looks attractive ("decode only the
            // keyframe") but before `-i` ffmpeg resolves it to the *encoder's*
            // rate-control option and refuses to open the input at all
            // ("Codec AVOption skip_frame … is not a decoding option"), and after
            // `-i` it is only an output option. It is also unnecessary: with
            // `-frames:v 1` the decoder already skips to the first decodable
            // frame, verified against a real H.264 stream cut mid-GOP.
            "-i",
            "pipe:0",
            // One video stream only: audio/subtitles have no meaning in a JPEG
            // and would otherwise be mapped into image2pipe.
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    // Normalize the colour description before swscale touches the frame.
    // Some 10-bit HDR 4K feeds are p010le / bt2020nc / bt2020 with a reserved
    // transfer characteristic in their VUI. Newer FFmpeg (7.x/8.x) refuses the
    // p010le -> yuv420p conversion for that combination, so the JPEG pipeline
    // fails and the player only sees the TS fallback. Relabelling to BT.709
    // here makes the conversion legal; doing it before scale is essential
    // (see stackia/rtp2httpd#814). This is a fixed, always-present filter, so
    // ffmpeg_args must stay before -i and cannot override it via -vf.
    let mut video_filter =
        String::from("setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709");
    if cfg.max_width > 0 {
        video_filter.push_str(&format!(",scale={}:-2", cfg.max_width));
    }
    argv.push("-vf".to_string());
    argv.push(video_filter);
    argv.extend(
        ["-f", "image2pipe", "-c:v", "mjpeg", "pipe:1"]
            .iter()
            .map(|s| s.to_string()),
    );
    argv
}

/// Feed one TS source into the decoder and return the JPEG as soon as the
/// decoder emits it (or the source runs dry). `timeout_ms` is the budget shared
/// with the other sources of the same request.
fn decode_with_ffmpeg<F>(cfg: &SnapshotCfg, timeout_ms: u64, feed: F) -> Result<Vec<u8>, String>
where
    F: FnOnce(&mut std::process::ChildStdin, &Arc<AtomicBool>) -> std::io::Result<()>
        + Send
        + 'static,
{
    run_decoder(ffmpeg_argv(cfg), timeout_ms, feed)
}

/// Spawn `argv`, stream the source into its stdin, and return the first complete
/// JPEG on stdout. The child is killed on timeout **and** as soon as a JPEG is
/// complete, so a slow source never outlives the picture.
fn run_decoder<F>(argv: Vec<String>, timeout_ms: u64, feed: F) -> Result<Vec<u8>, String>
where
    F: FnOnce(&mut std::process::ChildStdin, &Arc<AtomicBool>) -> std::io::Result<()>
        + Send
        + 'static,
{
    let Some((program, args)) = argv.split_first() else {
        return Err("empty decoder command".to_string());
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {}", program, e))?;

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let done = Arc::new(AtomicBool::new(false));

    // Writer: streams the TS source until the source ends, the budget is spent,
    // or the reader signals that the JPEG is complete (stdin then breaks).
    let done_w = Arc::clone(&done);
    let writer = stdin.map(|mut stdin| {
        thread::spawn(move || {
            let _ = feed(&mut stdin, &done_w);
            let _ = stdin.flush();
        })
    });

    // stderr is drained on its own thread (bounded) so a chatty decoder can
    // never fill the pipe and deadlock the pipeline.
    let reader_err = stderr.map(|mut err| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 512];
            loop {
                match err.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf.len() < STDERR_CAP {
                            let take = n.min(STDERR_CAP - buf.len());
                            buf.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });

    let Some(mut out) = stdout else {
        let _ = child.kill();
        return Err("decoder stdout unavailable".to_string());
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut jpeg: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = [0u8; 16 * 1024];
    let mut timed_out = false;
    loop {
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        // Blocking read on a pipe cannot be timed out portably; bound the read
        // with poll() so a silent decoder still hits the deadline.
        let mut pfd = libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(&out),
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(200) as libc::c_int;
        let pr = unsafe { libc::poll(&mut pfd, 1, wait.max(1)) };
        if pr == 0 {
            continue; // nothing yet: re-check the deadline
        }
        if pr < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        match out.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                jpeg.extend_from_slice(&chunk[..n]);
                if jpeg.len() >= 2 && jpeg[jpeg.len() - 2..] == [0xFF, 0xD9] {
                    break; // JPEG end-of-image: the picture is complete
                }
                if jpeg.len() > 8 << 20 {
                    break; // runaway decoder output
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    done.store(true, Ordering::Release);
    let _ = child.kill();
    if let Some(h) = writer {
        let _ = h.join();
    }
    let err_text = reader_err.and_then(|h| h.join().ok()).unwrap_or_default();
    let _ = child.wait();

    if jpeg.len() >= 2 && jpeg[..2] == [0xFF, 0xD8] && jpeg[jpeg.len() - 2..] == [0xFF, 0xD9] {
        return Ok(jpeg);
    }
    if timed_out {
        // Carry the decoder's own words into the log: "timeout" alone cannot be
        // told apart from "the codec is missing" or "the data never arrived".
        return Err(format!(
            "decoder timeout after {} ms{}",
            timeout_ms,
            if err_text.is_empty() {
                String::new()
            } else {
                format!(" ({})", err_text)
            }
        ));
    }
    if err_text.is_empty() {
        Err("decoder produced no JPEG".to_string())
    } else {
        Err(format!("decoder: {}", err_text))
    }
}

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

/// Outcome of one unicast attempt: the result plus how many bytes actually
/// reached the decoder (`fed == 0` = the operator never sent media at all, which
/// puts the group's FCC server into the cooling-down state).
struct FccAttempt {
    result: Result<Vec<u8>, String>,
    fed: usize,
}

/// Feed the operator's FCC unicast burst: it starts at an I-frame, so the
/// decoder has a decodable picture after the first few hundred KB. The burst is
/// stopped (FMT 5) as soon as the JPEG is ready.
fn feed_from_fcc(
    cfg: &SnapshotCfg,
    mcast_ip: std::net::Ipv4Addr,
    port: u16,
    server: SocketAddr,
    iface: Option<&str>,
    timeout_ms: u64,
) -> FccAttempt {
    let started = Instant::now();
    // The decoder closure must be 'static: own the interface name instead of
    // borrowing it from the caller's config.
    let iface_owned: Option<String> = iface.map(|s| s.to_string());
    // Bytes that actually reached the decoder: without this a failure reads as
    // "Invalid data" whether the burst never started or the data was wrong.
    let fed = Arc::new(AtomicUsize::new(0));
    let fed_w = Arc::clone(&fed);
    // Spend whatever the request has left, not `fcc::MEDIA_TIMEOUT`: the
    // operator's flow is (re)request → redirect → probe → burst, and giving up
    // after one second of silence loses a burst that was about to start.
    let window = Duration::from_millis(timeout_ms.clamp(300, 30_000));
    let res = decode_with_ffmpeg(cfg, timeout_ms, move |stdin, done| {
        let mut sess =
            crate::fcc::Session::start(mcast_ip, port, server, iface_owned.as_deref())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        let mut buf = vec![0u8; 2048];
        let mut written = 0usize;
        let deadline = Instant::now() + window;
        // The burst needs the same poking as the playback path: the server
        // accepts and then stays silent until it is probed again (see
        // `fcc_prelude`), and a redirect has to be re-asked.
        let mut last_probe = Instant::now();
        loop {
            if done.load(Ordering::Acquire)
                || written >= SOURCE_BUDGET_BYTES
                || Instant::now() >= deadline
            {
                break;
            }
            if last_probe.elapsed() >= crate::fcc::REPROBE_INTERVAL {
                sess.reprobe();
                last_probe = Instant::now();
            }
            let mut pfd = libc::pollfd {
                fd: sess.fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let pr = unsafe { libc::poll(&mut pfd, 1, 50) };
            if pr <= 0 {
                continue;
            }
            let (n, _src) = match sess.recv_from(&mut buf) {
                Ok(v) => v,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(_) => break,
            };
            match sess.on_datagram(&buf[..n]) {
                crate::fcc::Action::ForwardMedia => {
                    let src_ip = match _src.ip() {
                        std::net::IpAddr::V4(v4) => v4,
                        _ => continue,
                    };
                    if !sess.accept_media(src_ip, n) {
                        continue;
                    }
                    if let Some(payload) = crate::channel::fcc_media_payload(&buf[..n]) {
                        if stdin.write_all(payload).is_err() {
                            break;
                        }
                        written += payload.len();
                        fed_w.fetch_add(payload.len(), Ordering::Relaxed);
                    }
                }
                crate::fcc::Action::SwitchToMulticast => break,
                crate::fcc::Action::ResendRequest => {
                    let _ = sess.resend_request();
                    last_probe = Instant::now();
                }
                _ => {}
            }
        }
        let _ = sess.send_term(0); // force stop: do not leave the relay running
        Ok(())
    });
    let bytes = fed.load(Ordering::Relaxed);
    match &res {
        Ok(img) => info!(
            "snapshot {}:{}: FCC burst gave a {} B image in {} ms (fed {} B)",
            mcast_ip,
            port,
            img.len(),
            started.elapsed().as_millis(),
            bytes
        ),
        Err(e) => info!(
            "snapshot {}:{}: FCC burst failed after {} ms (fed {} B): {}",
            mcast_ip,
            port,
            started.elapsed().as_millis(),
            bytes,
            e
        ),
    }
    FccAttempt {
        result: res.map_err(|e| format!("{} [fed {} B]", e, bytes)),
        fed: bytes,
    }
}

/// Feed the multicast group: reuse the shared receiver when the channel is
/// already joined, otherwise this becomes the (short-lived) first viewer.
fn feed_from_multicast(
    registry: &Arc<ChannelRegistry>,
    key: &ChannelKey,
    peer: SocketAddr,
    cfg: &SnapshotCfg,
    timeout_ms: u64,
) -> Result<Vec<u8>, String> {
    let sub = registry
        .subscribe(key, peer)
        .map_err(|e| format!("subscribe failed: {}", e))?;
    let fd = std::os::fd::AsRawFd::as_raw_fd(&sub.rx_pipe_r);
    let started = Instant::now();
    let fed = Arc::new(AtomicUsize::new(0));
    let fed_w = Arc::clone(&fed);
    // A cold join has no PSI context yet, and the first frames may arrive in the
    // middle of the PSI interval: hand ffmpeg whatever PAT/PMT the channel has
    // already seen (if any) so it can identify the program immediately.
    let psi: Vec<u8> = registry.snapshot_psi(key).into_iter().flatten().collect();
    // Feed for whatever the request has left: after the join the rx thread needs
    // its reorder warm-up plus up to one GOP before the first IDR reaches this
    // pipe, and the decoder's own timeout is the real bound.
    let window = Duration::from_millis(timeout_ms.clamp(300, 30_000));
    let res = decode_with_ffmpeg(cfg, timeout_ms, move |stdin, done| {
        let mut buf = vec![0u8; 64 * 1024];
        let mut written = 0usize;
        if !psi.is_empty() {
            if stdin.write_all(&psi).is_ok() {
                written += psi.len();
                fed_w.fetch_add(psi.len(), Ordering::Relaxed);
            }
        }
        let deadline = Instant::now() + window;
        while !done.load(Ordering::Acquire)
            && written < SOURCE_BUDGET_BYTES
            && Instant::now() < deadline
        {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let pr = unsafe { libc::poll(&mut pfd, 1, 50) };
            if pr <= 0 {
                continue;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let chunk = &buf[..n as usize];
            if stdin.write_all(chunk).is_err() {
                break;
            }
            written += chunk.len();
            fed_w.fetch_add(chunk.len(), Ordering::Relaxed);
        }
        drop(sub);
        Ok(())
    });
    let bytes = fed.load(Ordering::Relaxed);
    match &res {
        Ok(img) => info!(
            "snapshot {}:{}: multicast gave a {} B image in {} ms (fed {} B)",
            key.mcast_ip,
            key.port,
            img.len(),
            started.elapsed().as_millis(),
            bytes
        ),
        Err(e) => info!(
            "snapshot {}:{}: multicast failed after {} ms (fed {} B): {}",
            key.mcast_ip,
            key.port,
            started.elapsed().as_millis(),
            bytes,
            e
        ),
    }
    res.map_err(|e| format!("{} [fed {} B]", e, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head_with(extra: &str) -> Vec<u8> {
        format!(
            "GET /rtp/239.77.0.169:5146 HTTP/1.1\r\nHost: engine\r\n{}\r\n",
            extra
        )
        .into_bytes()
    }

    #[test]
    fn the_snapshot_request_is_recognised_in_all_three_spellings() {
        // 1. the explicit header
        assert!(wants_snapshot(
            &head_with("X-Request-Snapshot: 1\r\n"),
            None
        ));
        // …case-insensitive name, and `0`/`false` opt out
        assert!(wants_snapshot(
            &head_with("x-request-snapshot: 1\r\n"),
            None
        ));
        assert!(!wants_snapshot(
            &head_with("X-Request-Snapshot: 0\r\n"),
            None
        ));
        // 2. content negotiation
        assert!(wants_snapshot(
            &head_with("Accept: image/jpeg, */*\r\n"),
            None
        ));
        assert!(!wants_snapshot(
            &head_with("Accept: video/mp2t, */*\r\n"),
            None
        ));
        // 3. the query parameter (with other parameters around it)
        assert!(wants_snapshot(
            &head_with("Accept: */*\r\n"),
            Some("fcc=1.2.3.4:8027&snapshot=1")
        ));
        assert!(query_wants_snapshot(Some("snapshot")));
        // A normal playback request is untouched.
        assert!(!wants_snapshot(
            &head_with("Accept: */*\r\n"),
            Some("fcc=1.2.3.4:8027")
        ));
    }

    #[test]
    fn prefer_parses_its_spellings_and_defaults_to_auto() {
        assert_eq!(Prefer::parse("auto"), Prefer::Auto);
        assert_eq!(Prefer::parse(" CHANNEL "), Prefer::Channel);
        assert_eq!(Prefer::parse("fcc"), Prefer::Fcc);
        assert_eq!(Prefer::parse("nonsense"), Prefer::Auto);
        assert_eq!(Prefer::Auto.as_str(), "auto");
        assert_eq!(Prefer::Channel.as_str(), "channel");
    }

    #[test]
    fn the_feature_is_off_by_default_and_bounded() {
        let cfg = SnapshotCfg::default();
        assert!(!cfg.enabled, "snapshot must be opt-in");
        assert_eq!(cfg.prefer, Prefer::Auto);
        assert!(cfg.timeout_ms > 0 && cfg.max_concurrent >= 1);
        assert_eq!(cfg.gop_cap_bytes(), 2048 * 1024);
        // Defaults tuned for a channel list asking for a wall of previews at
        // once: too few decoder slots or too short a cache made SrcBox's previews
        // queue up and fall back to the media stream.
        assert!(
            cfg.max_concurrent >= 4,
            "a preview wall needs more than a couple of decoder slots"
        );
        assert!(
            cfg.cache_ttl_ms >= 30_000,
            "a second visit to the channel list must be served from cache"
        );
        assert!(
            cfg.timeout_ms >= 3_000,
            "a cold channel needs room for a join plus one GOP"
        );
    }

    #[test]
    fn the_decoder_argv_puts_user_flags_before_the_input() {
        let cfg = SnapshotCfg {
            ffmpeg_path: "/usr/local/bin/ffmpeg".to_string(),
            ffmpeg_args: "-hwaccel none".to_string(),
            max_width: 480,
            ..SnapshotCfg::default()
        };
        let argv = ffmpeg_argv(&cfg);
        assert_eq!(argv[0], "/usr/local/bin/ffmpeg");
        assert_eq!(argv[1], "-hwaccel");
        assert_eq!(argv[2], "none");
        let i = argv.iter().position(|a| a == "-i").expect("-i present");
        assert_eq!(argv[i + 1], "pipe:0");
        let vf = argv.iter().position(|a| a == "-vf").expect("-vf present");
        assert_eq!(
            argv[vf + 1],
            "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709,scale=480:-2"
        );
        assert_eq!(argv.last().unwrap(), "pipe:1");
    }

    #[test]
    fn the_decoder_argv_normalizes_hdr_colour_even_without_scaling() {
        let cfg = SnapshotCfg {
            max_width: 0,
            ..SnapshotCfg::default()
        };
        let argv = ffmpeg_argv(&cfg);
        let vf = argv.iter().position(|a| a == "-vf").expect("-vf present");
        assert_eq!(
            argv[vf + 1],
            "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709"
        );
        assert_eq!(argv.last().unwrap(), "pipe:1");
    }

    /// Regression, found by validating the argv against a real ffmpeg: an option
    /// before `-i` that ffmpeg resolves to an *encoder* codec option makes it
    /// refuse to open the input at all ("Codec AVOption skip_frame … is not a
    /// decoding option"), so the snapshot could never produce a picture. Only
    /// options proven to work in that position may sit before `-i`.
    #[test]
    fn the_decoder_argv_keeps_codec_options_out_of_the_input_position() {
        let argv = ffmpeg_argv(&SnapshotCfg::default());
        let i = argv.iter().position(|a| a == "-i").expect("-i present");
        assert!(
            !argv[..i].iter().any(|a| a == "-skip_frame"),
            "a codec option before -i makes ffmpeg refuse to open the input"
        );
        assert!(
            argv[..i]
                .windows(2)
                .any(|w| w[0] == "-f" && w[1] == "mpegts"),
            "-f mpegts must be declared before -i"
        );
        assert!(
            argv[i..]
                .windows(2)
                .any(|w| w[0] == "-map" && w[1] == "0:v:0"),
            "only the video stream may be mapped"
        );
        assert_eq!(argv.last().unwrap(), "pipe:1");
    }

    /// The pipeline is exercised end to end with a stand-in decoder: the reader
    /// must stop at the JPEG end-of-image and hand back exactly those bytes.
    #[test]
    fn a_complete_jpeg_on_stdout_ends_the_pipeline() {
        let script = "cat >/dev/null; printf '\\377\\330\\377\\331'";
        let argv: Vec<String> = vec!["/bin/sh".into(), "-c".into(), script.into()];
        let out = run_decoder(argv, 3000, |stdin, _done| stdin.write_all(b"ts-bytes"))
            .expect("stand-in decoder returns a JPEG");
        assert_eq!(out, vec![0xFF, 0xD8, 0xFF, 0xD9]);
    }

    /// A missing decoder is a *soft* failure: the caller falls back to the media
    /// stream, so it must be an `Err`, and it must not hang.
    #[test]
    fn a_missing_decoder_fails_fast_without_hanging() {
        let started = Instant::now();
        let err = decode_with_ffmpeg(
            &SnapshotCfg {
                ffmpeg_path: "/nonexistent/ffmpeg-snapshot-test".to_string(),
                ..SnapshotCfg::default()
            },
            2000,
            |_, _| Ok(()),
        )
        .expect_err("missing binary");
        assert!(err.contains("cannot run"), "unexpected error: {}", err);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn the_jpeg_response_is_a_complete_image_response() {
        let resp = jpeg_response(&[0xFF, 0xD8, 0xFF, 0xD9]);
        let text = String::from_utf8_lossy(&resp[..resp.len() - 4]).to_string();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Type: image/jpeg"));
        assert!(text.contains("Content-Length: 4"));
        assert!(text.contains("X-Snapshot: supported"));
        assert!(resp.ends_with(&[0xFF, 0xD8, 0xFF, 0xD9]));
    }

    #[test]
    fn the_cache_keeps_images_long_enough_and_stays_bounded() {
        let cfg = SnapshotCfg::default();
        // A stale image stays servable for at least ten minutes, so returning to
        // a channel never costs another decode…
        assert!(stale_keep(&cfg) >= Duration::from_secs(600));
        // …and follows a longer TTL.
        assert!(
            stale_keep(&SnapshotCfg {
                cache_ttl_ms: 600_000,
                ..SnapshotCfg::default()
            }) >= Duration::from_secs(2400)
        );

        let key = |n: u16| ChannelKey::new(None, std::net::Ipv4Addr::new(239, 77, 0, 1), n);
        let mut cache: HashMap<ChannelKey, CacheEntry> = HashMap::new();
        for n in 1..=(MAX_CACHE_ENTRIES as u16 + 10) {
            cache.insert(
                key(n),
                CacheEntry {
                    at: Instant::now(),
                    result: Ok(Arc::new(vec![0u8; 16])),
                },
            );
        }
        prune_cache(&mut cache, Duration::from_secs(600));
        assert!(
            cache.len() <= MAX_CACHE_ENTRIES,
            "the cache must stay bounded on a router"
        );

        // Anything older than the retention window is dropped.
        let mut expired: HashMap<ChannelKey, CacheEntry> = HashMap::new();
        expired.insert(
            key(1),
            CacheEntry {
                at: Instant::now(),
                result: Err("boom".to_string()),
            },
        );
        prune_cache(&mut expired, Duration::ZERO);
        assert!(expired.is_empty());
    }

    #[test]
    fn the_hub_is_disabled_until_switched_on() {
        let hub = SnapshotHub::new(SnapshotCfg::default());
        assert!(!hub.enabled());
        hub.set_enabled(true);
        assert!(hub.enabled());
        assert!(hub.cfg().enabled);
        let s = hub.stats();
        assert_eq!(s.requests, 0);
        hub.set_enabled(false);
        assert!(!hub.enabled());
    }
}

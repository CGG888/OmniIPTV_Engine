//! Weak-network playback QoS: wires the `qos_engine` primitives (RTP jitter
//! buffer, SMPTE 2022-1 FEC decoder) into the live playback paths and owns the
//! diagnostics counters exposed on `/api/diag`.
//!
//! Wiring today:
//! * **Jitter buffer** — RTSP interleaved RTP (`/rtsp/*` and the shared RTSP
//!   reader) passes every media packet through [`RtpJitter`] before it reaches
//!   the viewer: out-of-order packets are reordered by RTP sequence number and
//!   a missing packet is released by the watchdog instead of stalling the stream.
//! * **TS continuity** — HTTP-TS / shared HTTP streams are inspected at the
//!   MPEG-TS packet level ([`TsContinuity`]) so packet loss and duplicate
//!   packets are visible per source without touching the payload.
//! * **FEC** — [`FecPipeline`] wraps [`omni_qos_engine::fec::FecMatrixDecoder`]
//!   and is attached to the multicast receive path as an optional side channel
//!   (SMPTE 2022-1 column/row ports, see `[qos] fec_*`).
//!
//! The counters are deliberately plain process-lifetime atomics: they answer
//! "is the weak-network path helping?" on `/api/diag` without per-packet locks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use omni_compat::AtomicU64;
use omni_core_logic::settings::QosSettings;
use omni_qos_engine::fec::FecMatrixDecoder;
use omni_qos_engine::jitter_buffer::{JitterBuffer, JitterBufferConfig, RtpPacket};

/// Runtime QoS configuration derived from `[qos]`.
///
/// Every field is read once when the state is built; the `[qos]` section needs
/// a restart to change (like the other data-plane sections).
#[derive(Debug, Clone)]
pub struct QosRuntime {
    /// Jitter buffer capacity in packets (16–64).
    pub jitter_max: usize,
    /// Watchdog deadline in milliseconds: after this long without progress the
    /// buffered packets are released in order (the missing one is skipped).
    pub jitter_watchdog_ms: u64,
    /// SMPTE 2022-1 FEC master switch.
    pub fec_enabled: bool,
    /// FEC matrix rows (L).
    pub fec_rows: usize,
    /// FEC matrix columns (D).
    pub fec_cols: usize,
    /// FEC matrix window timeout (ms).
    pub fec_window_ms: u64,
    /// Column FEC port (L).
    pub fec_primary_port: u16,
    /// Row FEC port (D).
    pub fec_secondary_port: u16,
}

impl Default for QosRuntime {
    fn default() -> Self {
        Self::from_settings(&QosSettings::default())
    }
}

impl QosRuntime {
    /// Clamp the configured values to the ranges the primitives accept, so a
    /// hand-edited config can never panic the data path.
    pub fn from_settings(s: &QosSettings) -> Self {
        Self {
            jitter_max: (s.jitter_buffer_max as usize).clamp(16, 64),
            jitter_watchdog_ms: s.jitter_buffer_watchdog_ms.clamp(5, 500),
            fec_enabled: s.fec_enabled,
            fec_rows: (s.fec_matrix_rows as usize).clamp(1, 32),
            fec_cols: (s.fec_matrix_cols as usize).clamp(1, 64),
            fec_window_ms: (s.fec_window_ms as u64).clamp(5, 500),
            fec_primary_port: s.fec_primary_port,
            fec_secondary_port: s.fec_secondary_port,
        }
    }

    /// Jitter buffer config for one stream.
    pub fn jitter_config(&self) -> JitterBufferConfig {
        JitterBufferConfig {
            max_size: self.jitter_max,
            watchdog_timeout_ms: self.jitter_watchdog_ms,
            ..JitterBufferConfig::default()
        }
    }
}

/// Process-lifetime QoS counters (see the module docs for the meaning of each
/// field; the same table is documented in `tasks/docs/开发参考.md`).
#[derive(Debug, Default)]
pub struct QosCounters {
    // --- RTP jitter buffer (RTSP interleaved RTP path) ---
    pub jb_packets_in: AtomicU64,
    pub jb_packets_out: AtomicU64,
    pub jb_packets_dropped: AtomicU64,
    pub jb_packets_reordered: AtomicU64,
    pub jb_watchdog_triggers: AtomicU64,
    pub jb_buffer_max_used: AtomicU64,

    // --- MPEG-TS continuity (HTTP-TS / shared HTTP streams) ---
    pub ts_packets_inspected: AtomicU64,
    pub ts_discontinuities: AtomicU64,
    pub ts_duplicates: AtomicU64,

    // --- Upstream handshake / weak-network symptoms ---
    pub connect_attempts: AtomicU64,
    pub connect_failures: AtomicU64,
    pub connect_ms_total: AtomicU64,
    pub connect_ms_max: AtomicU64,
    pub ttfb_ms_total: AtomicU64,
    pub ttfb_ms_max: AtomicU64,
    pub upstream_bytes_rx: AtomicU64,

    // --- Source-plane sharing ---
    pub shared_upstreams_total: AtomicU64,
    pub shared_dedup_total: AtomicU64,

    // --- SMPTE 2022-1 FEC ---
    pub fec_media_packets: AtomicU64,
    pub fec_column_packets: AtomicU64,
    pub fec_row_packets: AtomicU64,
    pub fec_packets_recovered: AtomicU64,
    pub fec_decode_failures: AtomicU64,
    pub fec_window_timeouts: AtomicU64,
}

impl QosCounters {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn bump_max(counter: &AtomicU64, value: u64) {
        let mut cur = counter.load(std::sync::atomic::Ordering::Relaxed);
        while value > cur {
            match counter.compare_exchange_weak(
                cur,
                value,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Record one upstream connect attempt and its duration.
    pub fn note_connect(&self, ok: bool, elapsed_ms: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.connect_attempts.fetch_add(1, Relaxed);
        if !ok {
            self.connect_failures.fetch_add(1, Relaxed);
        }
        self.connect_ms_total.fetch_add(elapsed_ms, Relaxed);
        Self::bump_max(&self.connect_ms_max, elapsed_ms);
    }

    /// Record time-to-first-byte of an upstream response.
    pub fn note_ttfb(&self, elapsed_ms: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.ttfb_ms_total.fetch_add(elapsed_ms, Relaxed);
        Self::bump_max(&self.ttfb_ms_max, elapsed_ms);
    }

    pub fn note_upstream_bytes(&self, bytes: u64) {
        self.upstream_bytes_rx
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Flat JSON object for `/api/diag` (`streaming.qos`).
    pub fn snapshot(&self) -> serde_json::Value {
        use std::sync::atomic::Ordering::Relaxed;
        let attempts = self.connect_attempts.load(Relaxed);
        serde_json::json!({
            "jitter_buffer": {
                "packets_in": self.jb_packets_in.load(Relaxed),
                "packets_out": self.jb_packets_out.load(Relaxed),
                "packets_dropped": self.jb_packets_dropped.load(Relaxed),
                "packets_reordered": self.jb_packets_reordered.load(Relaxed),
                "watchdog_triggers": self.jb_watchdog_triggers.load(Relaxed),
                "buffer_max_used": self.jb_buffer_max_used.load(Relaxed),
            },
            "ts": {
                "packets_inspected": self.ts_packets_inspected.load(Relaxed),
                "discontinuities": self.ts_discontinuities.load(Relaxed),
                "duplicates": self.ts_duplicates.load(Relaxed),
            },
            "upstream": {
                "connect_attempts": attempts,
                "connect_failures": self.connect_failures.load(Relaxed),
                "connect_ms_avg": if attempts == 0 { 0 } else { self.connect_ms_total.load(Relaxed) / attempts },
                "connect_ms_max": self.connect_ms_max.load(Relaxed),
                "ttfb_ms_avg": if attempts == 0 { 0 } else { self.ttfb_ms_total.load(Relaxed) / attempts },
                "ttfb_ms_max": self.ttfb_ms_max.load(Relaxed),
                "bytes_rx": self.upstream_bytes_rx.load(Relaxed),
            },
            "sharing": {
                "upstreams_total": self.shared_upstreams_total.load(Relaxed),
                "dedup_hits": self.shared_dedup_total.load(Relaxed),
            },
            "fec": {
                "media_packets": self.fec_media_packets.load(Relaxed),
                "column_packets": self.fec_column_packets.load(Relaxed),
                "row_packets": self.fec_row_packets.load(Relaxed),
                "packets_recovered": self.fec_packets_recovered.load(Relaxed),
                "decode_failures": self.fec_decode_failures.load(Relaxed),
                "window_timeouts": self.fec_window_timeouts.load(Relaxed),
            },
        })
    }
}

/// Read the RTP sequence number from a packet (v2 only).
pub fn rtp_seq(packet: &[u8]) -> Option<u16> {
    if packet.len() < 12 || (packet[0] & 0xC0) != 0x80 {
        return None;
    }
    Some(u16::from_be_bytes([packet[2], packet[3]]))
}

/// Read the RTP timestamp from a packet (v2 only).
pub fn rtp_timestamp(packet: &[u8]) -> Option<u32> {
    if packet.len() < 12 || (packet[0] & 0xC0) != 0x80 {
        return None;
    }
    Some(u32::from_be_bytes([
        packet[4], packet[5], packet[6], packet[7],
    ]))
}

/// Per-stream RTP jitter buffer adapter.
///
/// `feed` takes one RTP packet (with its RTP header), strips the header and
/// returns the TS payloads that are ready in sequence order. `poll_timeout`
/// releases buffered packets when the watchdog deadline passed without the
/// missing sequence arriving.
pub struct RtpJitter {
    buffer: JitterBuffer,
    counters: Arc<QosCounters>,
    watchdog_ms: u64,
    last_progress: Instant,
    last_stats: (u64, u64, u64, u64, usize),
}

impl RtpJitter {
    pub fn new(cfg: &QosRuntime, counters: Arc<QosCounters>) -> Self {
        Self {
            buffer: JitterBuffer::new(cfg.jitter_config()),
            counters,
            watchdog_ms: cfg.jitter_watchdog_ms,
            last_progress: Instant::now(),
            last_stats: (0, 0, 0, 0, 0),
        }
    }

    fn sync_stats(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let st = self.buffer.stats();
        let (in_, out, drop, reord, max) = (
            st.packets_received,
            st.packets_output,
            st.packets_dropped,
            st.packets_reordered,
            st.buffer_max_used,
        );
        let (p_in, p_out, p_drop, p_reord, p_max) = self.last_stats;
        if in_ > p_in {
            self.counters.jb_packets_in.fetch_add(in_ - p_in, Relaxed);
        }
        if out > p_out {
            self.counters.jb_packets_out.fetch_add(out - p_out, Relaxed);
        }
        if drop > p_drop {
            self.counters
                .jb_packets_dropped
                .fetch_add(drop - p_drop, Relaxed);
        }
        if reord > p_reord {
            self.counters
                .jb_packets_reordered
                .fetch_add(reord - p_reord, Relaxed);
        }
        if max as u64 > p_max as u64 {
            QosCounters::bump_max(&self.counters.jb_buffer_max_used, max as u64);
        }
        self.last_stats = (in_, out, drop, reord, max);
    }

    /// Feed one RTP packet. Returns ordered TS payloads ready to send.
    pub fn feed(&mut self, packet: &[u8]) -> Vec<Bytes> {
        let Some(seq) = rtp_seq(packet) else {
            // Not RTP: pass the payload through untouched (some RTSP servers
            // interleave bare TS on the media channel).
            if packet.is_empty() {
                return Vec::new();
            }
            return vec![Bytes::copy_from_slice(packet)];
        };
        let payload = omni_core_network::strip_rtp_payload(packet);
        if payload.is_empty() {
            return Vec::new();
        }
        let ts = rtp_timestamp(packet).unwrap_or(0);
        let pkt = RtpPacket::new(Bytes::copy_from_slice(payload), seq, ts);
        self.last_progress = Instant::now();
        let out = self.buffer.push(pkt);
        self.sync_stats();
        out.into_iter().map(|p| p.data).collect()
    }

    /// Release buffered packets after the watchdog deadline. Returns an empty
    /// vector while packets are still arriving within the deadline.
    pub fn poll_timeout(&mut self) -> Vec<Bytes> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        if (self.last_progress.elapsed().as_millis() as u64) < self.watchdog_ms {
            return Vec::new();
        }
        let out = self.buffer.flush_ready();
        if !out.is_empty() {
            use std::sync::atomic::Ordering::Relaxed;
            self.counters.jb_watchdog_triggers.fetch_add(1, Relaxed);
            self.last_progress = Instant::now();
        }
        self.sync_stats();
        out.into_iter().map(|p| p.data).collect()
    }

    /// Number of packets waiting for a missing sequence.
    pub fn pending(&self) -> usize {
        self.buffer.pending()
    }
}

/// MPEG-TS continuity inspector.
///
/// Tracks the 4-bit continuity counter per PID. A counter that skips means
/// packets were lost upstream; a repeated counter means a duplicate. Only the
/// 188-byte packet header is inspected, payload bytes are never copied.
#[derive(Default)]
pub struct TsContinuity {
    last_cc: HashMap<u16, u8>,
    counters: Option<Arc<QosCounters>>,
}

impl TsContinuity {
    pub fn new(counters: Arc<QosCounters>) -> Self {
        Self {
            last_cc: HashMap::new(),
            counters: Some(counters),
        }
    }

    /// Inspect one chunk of a transport stream. Chunks do not need to start on
    /// a packet boundary in practice (upstream reads usually do), so the
    /// inspector resynchronises on the next 0x47 sync byte.
    pub fn feed(&mut self, data: &[u8]) {
        use std::sync::atomic::Ordering::Relaxed;
        const TS: usize = 188;
        let mut off = 0usize;
        while off + TS <= data.len() {
            if data[off] != 0x47 {
                match data[off..].iter().position(|&b| b == 0x47) {
                    Some(pos) => {
                        off += pos;
                        continue;
                    }
                    None => break,
                }
            }
            let pkt = &data[off..off + TS];
            let pid = (((pkt[1] & 0x1f) as u16) << 8) | pkt[2] as u16;
            let afc = (pkt[3] >> 4) & 0x03;
            let has_payload = afc == 1 || afc == 3;
            let cc = pkt[3] & 0x0f;
            if let Some(counters) = &self.counters {
                counters.ts_packets_inspected.fetch_add(1, Relaxed);
            }
            if has_payload {
                if let Some(prev) = self.last_cc.insert(pid, cc) {
                    let expected = (prev + 1) & 0x0f;
                    if cc != expected {
                        if cc == prev {
                            if let Some(c) = &self.counters {
                                c.ts_duplicates.fetch_add(1, Relaxed);
                            }
                        } else if let Some(c) = &self.counters {
                            c.ts_discontinuities.fetch_add(1, Relaxed);
                        }
                    }
                }
            }
            off += TS;
        }
    }
}

/// SMPTE 2022-1 FEC decoder adapter (column/row ports).
///
/// The decoder is driven by three packet streams: media (RTP seq + payload),
/// column FEC and row FEC. `on_*` methods return any recovered media packets so
/// the caller can feed them back into its reorder window.
pub struct FecPipeline {
    decoder: FecMatrixDecoder,
    counters: Arc<QosCounters>,
    last_stats: (u64, u64, u64, u64, u64, u64),
}

impl FecPipeline {
    pub fn new(cfg: &QosRuntime, counters: Arc<QosCounters>) -> Self {
        let decoder = FecMatrixDecoder::new(cfg.fec_rows, cfg.fec_cols);
        Self {
            decoder,
            counters,
            last_stats: (0, 0, 0, 0, 0, 0),
        }
    }

    fn sync_stats(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let st = self.decoder.stats();
        let cur = (
            st.media_packets,
            st.column_fec_packets,
            st.row_fec_packets,
            st.packets_recovered,
            st.decode_failures,
            st.window_timeouts,
        );
        let prev = self.last_stats;
        let deltas = [
            cur.0.saturating_sub(prev.0),
            cur.1.saturating_sub(prev.1),
            cur.2.saturating_sub(prev.2),
            cur.3.saturating_sub(prev.3),
            cur.4.saturating_sub(prev.4),
            cur.5.saturating_sub(prev.5),
        ];
        let targets = [
            &self.counters.fec_media_packets,
            &self.counters.fec_column_packets,
            &self.counters.fec_row_packets,
            &self.counters.fec_packets_recovered,
            &self.counters.fec_decode_failures,
            &self.counters.fec_window_timeouts,
        ];
        for (d, t) in deltas.iter().zip(targets.iter()) {
            if *d > 0 {
                t.fetch_add(*d, Relaxed);
            }
        }
        self.last_stats = cur;
    }

    pub fn on_media(&mut self, seq: u16, payload: Bytes) -> Vec<(u16, Bytes)> {
        self.decoder.on_media_packet(seq, payload);
        let recovered = self.decoder.try_decode();
        self.sync_stats();
        recovered
    }

    pub fn on_column_fec(&mut self, sn: u16, payload: Bytes) -> Vec<(u16, Bytes)> {
        self.decoder.on_column_fec_packet(sn, payload);
        let recovered = self.decoder.try_decode();
        self.sync_stats();
        recovered
    }

    pub fn on_row_fec(&mut self, sn: u16, payload: Bytes) -> Vec<(u16, Bytes)> {
        self.decoder.on_row_fec_packet(sn, payload);
        let recovered = self.decoder.try_decode();
        self.sync_stats();
        recovered
    }

    /// Run the window timeout sweep and return any recovered packets.
    pub fn poll(&mut self) -> Vec<(u16, Bytes)> {
        let recovered = self.decoder.try_decode();
        self.sync_stats();
        recovered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_reorders_out_of_order_rtp_packets() {
        let cfg = QosRuntime::default();
        let counters = QosCounters::new();
        let mut jb = RtpJitter::new(&cfg, Arc::clone(&counters));
        let rtp = |seq: u16, payload: &[u8]| {
            let mut p = vec![0x80u8, 33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            p[2] = (seq >> 8) as u8;
            p[3] = seq as u8;
            p.extend_from_slice(payload);
            p
        };
        // Packet 1 establishes the sequence; packet 3 arrives before packet 2.
        let out = jb.feed(&rtp(1, &[1, 1, 1]));
        assert_eq!(out.len(), 1);
        assert!(jb.feed(&rtp(3, &[3, 3, 3])).is_empty());
        let out = jb.feed(&rtp(2, &[2, 2, 2]));
        assert_eq!(out.len(), 2);
        assert_eq!(&out[0][..], &[2, 2, 2]);
        assert_eq!(&out[1][..], &[3, 3, 3]);
        assert!(counters.jb_packets_reordered.load(std::sync::atomic::Ordering::Relaxed) >= 1);
    }

    #[test]
    fn watchdog_flushes_delayed_packets_after_a_missing_sequence() {
        let mut cfg = QosRuntime::default();
        cfg.jitter_watchdog_ms = 5;
        let counters = QosCounters::new();
        let mut jb = RtpJitter::new(&cfg, Arc::clone(&counters));
        let rtp = |seq: u16, payload: &[u8]| {
            let mut p = vec![0x80u8, 33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            p[2] = (seq >> 8) as u8;
            p[3] = seq as u8;
            p.extend_from_slice(payload);
            p
        };
        assert!(jb.feed(&rtp(10, &[10])).len() == 1);
        assert!(jb.feed(&rtp(12, &[12])).is_empty()); // 11 missing
        std::thread::sleep(std::time::Duration::from_millis(12));
        let out = jb.poll_timeout();
        assert_eq!(out.len(), 1);
        assert_eq!(&out[0][..], &[12]);
    }

    #[test]
    fn ts_continuity_counts_lost_and_duplicate_packets() {
        let counters = QosCounters::new();
        let mut ts = TsContinuity::new(Arc::clone(&counters));
        let pkt = |pid: u16, cc: u8| {
            let mut p = vec![0u8; 188];
            p[0] = 0x47;
            p[1] = (pid >> 8) as u8;
            p[2] = pid as u8;
            p[3] = 0x10 | (cc & 0x0f);
            p
        };
        ts.feed(&pkt(256, 0));
        ts.feed(&pkt(256, 1));
        ts.feed(&pkt(256, 3)); // gap → discontinuity
        ts.feed(&pkt(256, 3)); // duplicate
        use std::sync::atomic::Ordering::Relaxed;
        assert_eq!(counters.ts_discontinuities.load(Relaxed), 1);
        assert_eq!(counters.ts_duplicates.load(Relaxed), 1);
        assert_eq!(counters.ts_packets_inspected.load(Relaxed), 4);
    }
}

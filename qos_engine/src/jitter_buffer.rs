//! RTP Jitter Buffer for packet reordering
//!
//! Implements RFC 1982 sequence number handling and packet reordering.
//!
//! **Key Features from Documentation:**
//! - BTreeMap<u16, RtpPacket> for automatic sorted reordering
//! - RFC 1982 u16 wraparound handling
//! - 40ms watchdog timeout for stuck buffer
//! - Configurable buffer size (16-64, default 32)

use bytes::Bytes;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// RTP packet with sequence number and timestamp
#[derive(Debug, Clone)]
pub struct RtpPacket {
    /// Packet data (TS payload after RTP header removal)
    pub data: Bytes,
    /// RTP sequence number
    pub seq: u16,
    /// RTP timestamp
    pub timestamp: u32,
    /// Receive time for latency tracking
    pub recv_time: Instant,
}

impl RtpPacket {
    pub fn new(data: Bytes, seq: u16, timestamp: u32) -> Self {
        Self {
            data,
            seq,
            timestamp,
            recv_time: Instant::now(),
        }
    }

    /// Create from raw UDP packet (if RTP header is present)
    pub fn from_udp_packet(packet: &[u8], strip_rtp: bool) -> Option<Self> {
        if packet.len() < 12 {
            return None;
        }

        // Check RTP version (should be 2)
        let version = (packet[0] >> 6) & 0x03;
        if version != 2 {
            return None;
        }

        let seq = ((u16::from(packet[2]) << 8) | u16::from(packet[3])).to_be_bytes();
        let seq = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);

        let data = if strip_rtp {
            if packet.len() > 12 {
                Bytes::copy_from_slice(&packet[12..])
            } else {
                return None;
            }
        } else {
            Bytes::copy_from_slice(packet)
        };

        Some(Self::new(data, seq, timestamp))
    }
}

/// Jitter Buffer configuration
#[derive(Debug, Clone)]
pub struct JitterBufferConfig {
    /// Maximum buffer size in packets (16-64, default 32)
    pub max_size: usize,

    /// Watchdog timeout in milliseconds (default 40ms)
    pub watchdog_timeout_ms: u64,

    /// Maximum sequence gap before forcing advance
    pub max_seq_gap: usize,
}

impl Default for JitterBufferConfig {
    fn default() -> Self {
        Self {
            max_size: 32,
            watchdog_timeout_ms: 40,
            max_seq_gap: 100,
        }
    }
}

/// RTP Jitter Buffer with RFC 1982 sequence number handling
pub struct JitterBuffer {
    /// Packet buffer sorted by sequence number (BTreeMap = Red-Black tree)
    buffer: BTreeMap<u16, RtpPacket>,
    /// Next expected sequence number
    expected_seq: u16,
    /// Whether a stream has established its first sequence number
    initialized: bool,
    /// Buffer configuration
    config: JitterBufferConfig,
    /// Last output time for watchdog
    last_output_time: Instant,
    /// Statistics
    stats: JitterBufferStats,
}

/// Jitter Buffer statistics
#[derive(Debug, Default)]
pub struct JitterBufferStats {
    pub packets_received: u64,
    pub packets_output: u64,
    pub packets_dropped: u64,
    pub watchdog_triggers: u64,
    pub buffer_max_used: usize,
    /// Packets that arrived ahead of a missing sequence (out-of-order / gap).
    /// They are held until the gap fills or the watchdog flushes the buffer.
    pub packets_reordered: u64,
}

impl JitterBuffer {
    /// Create a new Jitter Buffer
    pub fn new(config: JitterBufferConfig) -> Self {
        Self {
            buffer: BTreeMap::new(),
            expected_seq: 0,
            initialized: false,
            config,
            last_output_time: Instant::now(),
            stats: JitterBufferStats::default(),
        }
    }

    /// Push a packet into the buffer
    /// Returns packets that are ready to be output (in sequence order)
    pub fn push(&mut self, packet: RtpPacket) -> Vec<RtpPacket> {
        let seq = packet.seq;
        self.stats.packets_received += 1;

        // Initialize expected_seq on first packet
        if !self.initialized {
            self.expected_seq = seq;
            self.initialized = true;
        }

        // Check if this packet is too old (RFC 1982: more than half the sequence space behind)
        if self.is_too_old(seq) {
            self.stats.packets_dropped += 1;
            debug!("Dropping too-old packet: seq={}", seq);
            return vec![];
        }

        // Check for duplicate
        if self.buffer.contains_key(&seq) {
            debug!("Duplicate packet dropped: seq={}", seq);
            return vec![];
        }

        // Out-of-order arrival: a packet newer than the expected sequence means
        // one or more packets before it are missing. Count it so the weak-network
        // diagnostics can distinguish "network reordered/lost packets" from
        // "nothing arrived at all".
        if seq != self.expected_seq && Self::is_newer_than(seq, self.expected_seq) {
            self.stats.packets_reordered += 1;
        }

        // Check if buffer is full - force advance if needed
        if self.buffer.len() >= self.config.max_size {
            self.force_advance();
        }

        // Insert into buffer
        self.buffer.insert(seq, packet);

        // Track max buffer usage
        if self.buffer.len() > self.stats.buffer_max_used {
            self.stats.buffer_max_used = self.buffer.len();
        }

        // Drain packets that are now in sequence
        self.drain_sequential()
    }

    /// RFC 1982 sequence number comparison
    /// Returns true if seq is considered "newer" than expected
    /// Uses half-ring space comparison: diff must be positive and less than 32768
    #[inline]
    fn is_newer_than(seq: u16, expected: u16) -> bool {
        let diff = (seq as i32).wrapping_sub(expected as i32);
        diff > 0 && diff < 32768
    }

    /// RFC 1982: Check if sequence is too old to accept
    /// A sequence is "too old" if it's more than 32768 behind expected,
    /// or if it's more than max_seq_gap behind even if within half-ring
    fn is_too_old(&self, seq: u16) -> bool {
        let diff = self.expected_seq.wrapping_sub(seq) as i16;
        if diff > 0 && diff as usize > self.config.max_seq_gap {
            return true;
        }

        false
    }

    /// Force advance the expected sequence when buffer is full
    fn force_advance(&mut self) {
        if let Some((oldest_seq, _)) = self.buffer.first_key_value() {
            let oldest_seq = *oldest_seq;
            warn!(
                "Buffer full, forcing advance from {} to {}",
                self.expected_seq,
                oldest_seq.wrapping_add(1)
            );
            self.buffer.remove(&oldest_seq);
            self.expected_seq = oldest_seq.wrapping_add(1);
            self.stats.packets_dropped += 1;
        }
    }

    /// Drain packets that are in sequence from the buffer
    fn drain_sequential(&mut self) -> Vec<RtpPacket> {
        let mut result = Vec::new();

        while let Some(packet) = self.buffer.remove(&self.expected_seq) {
            result.push(packet);
            self.expected_seq = self.expected_seq.wrapping_add(1);
            self.last_output_time = Instant::now();
            self.stats.packets_output += 1;
        }

        result
    }

    /// Flush everything buffered after the watchdog deadline passed.
    ///
    /// A missing packet that never arrives would otherwise hold the buffer until
    /// it fills up (`max_size`). This skips the missing sequence(s), drains the
    /// buffered packets in sequence order, and counts one watchdog trigger. The
    /// caller invokes it when no packet arrived for `watchdog_timeout_ms`.
    pub fn flush_ready(&mut self) -> Vec<RtpPacket> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        // Skip the hole: the oldest buffered packet becomes the new expected
        // sequence, so the delayed packets are released in order.
        if let Some((oldest, _)) = self.buffer.first_key_value() {
            let oldest = *oldest;
            if oldest != self.expected_seq {
                self.expected_seq = oldest;
            }
        }
        let mut out = Vec::new();
        while let Some(packet) = self.buffer.remove(&self.expected_seq) {
            out.push(packet);
            self.expected_seq = self.expected_seq.wrapping_add(1);
            self.stats.packets_output += 1;
        }
        self.last_output_time = Instant::now();
        self.stats.watchdog_triggers += 1;
        out
    }

    /// Number of packets currently waiting in the buffer.
    pub fn pending(&self) -> usize {
        self.buffer.len()
    }

    /// Check watchdog timeout and force advance if stuck
    pub fn check_watchdog(&mut self) -> Vec<RtpPacket> {
        if self.buffer.is_empty() {
            return vec![];
        }

        let elapsed = self.last_output_time.elapsed();
        if elapsed.as_millis() as u64 > self.config.watchdog_timeout_ms {
            // Force advance: remove the oldest packet and move expected_seq forward
            if let Some((oldest_seq, _)) = self.buffer.first_key_value() {
                let oldest_seq = *oldest_seq;
                self.buffer.remove(&oldest_seq);
                self.expected_seq = oldest_seq.wrapping_add(1);
                self.last_output_time = Instant::now();
                self.stats.watchdog_triggers += 1;
                warn!("Watchdog triggered, advanced to seq {}", self.expected_seq);
            }
        }

        vec![]
    }

    /// Get current buffer size
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Check if buffer is empty
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// Get the expected next sequence number
    pub fn expected_seq(&self) -> u16 {
        self.expected_seq
    }

    /// Get buffer statistics
    pub fn stats(&self) -> &JitterBufferStats {
        &self.stats
    }

    /// Reset the buffer
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.expected_seq = 0;
        self.initialized = false;
        self.last_output_time = Instant::now();
    }
}

/// Multi-channel jitter buffer manager
pub struct JitterBufferManager {
    buffers: std::collections::HashMap<u32, JitterBuffer>,
    config: JitterBufferConfig,
}

impl JitterBufferManager {
    pub fn new(config: JitterBufferConfig) -> Self {
        Self {
            buffers: std::collections::HashMap::new(),
            config,
        }
    }

    /// Get or create buffer for a channel
    pub fn get_buffer(&mut self, channel_id: u32) -> &mut JitterBuffer {
        self.buffers
            .entry(channel_id)
            .or_insert_with(|| JitterBuffer::new(self.config.clone()))
    }

    /// Remove buffer for a channel
    pub fn remove_buffer(&mut self, channel_id: u32) {
        self.buffers.remove(&channel_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_reordering() {
        let config = JitterBufferConfig::default();
        let mut buffer = JitterBuffer::new(config);

        // Packet 1 arrives first
        let p1 = RtpPacket::new(Bytes::from_static(&[1, 2, 3]), 1, 1000);
        let out = buffer.push(p1);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].seq, 1);

        // Packet 3 arrives (packet 2 is missing)
        let p3 = RtpPacket::new(Bytes::from_static(&[7, 8, 9]), 3, 1002);
        let out = buffer.push(p3);
        assert!(out.is_empty()); // Packet 2 is missing, can't output yet

        // Packet 2 arrives
        let p2 = RtpPacket::new(Bytes::from_static(&[4, 5, 6]), 2, 1001);
        let out = buffer.push(p2);
        // Packet 1 was already released; now 2 unblocks 3 and releases both.
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].seq, 2);
        assert_eq!(out[1].seq, 3);
    }

    #[test]
    fn test_rfc1982_wraparound() {
        let config = JitterBufferConfig::default();
        let mut buffer = JitterBuffer::new(config);

        // Packets on both sides of the wraparound are reordered together.
        buffer.push(RtpPacket::new(Bytes::from_static(&[1]), 65534, 1000));
        let out = buffer.push(RtpPacket::new(Bytes::from_static(&[2]), 0, 1001));
        assert!(out.is_empty());
        let out = buffer.push(RtpPacket::new(Bytes::from_static(&[3]), 65535, 1002));
        assert_eq!(
            out.iter().map(|p| p.seq).collect::<Vec<_>>(),
            vec![65535, 0]
        );
    }

    #[test]
    fn test_duplicate_rejection() {
        let config = JitterBufferConfig::default();
        let mut buffer = JitterBuffer::new(config);

        let p1 = RtpPacket::new(Bytes::from_static(&[1]), 100, 1000);
        buffer.push(p1);

        let p1_dup = RtpPacket::new(Bytes::from_static(&[1]), 100, 1000);
        let out = buffer.push(p1_dup);
        assert!(out.is_empty());
        assert_eq!(buffer.len(), 1);
    }

    #[test]
    fn test_buffer_full_force_advance() {
        let mut config = JitterBufferConfig::default();
        config.max_size = 5; // Small buffer for testing
        let mut buffer = JitterBuffer::new(config);

        // Seq 2 is missing, so the following packets wait in the buffer.
        buffer.push(RtpPacket::new(Bytes::from_static(&[1]), 1, 1001));
        for seq in [3, 4, 5, 6, 7] {
            let p = RtpPacket::new(Bytes::from(vec![seq as u8]), seq, 1000 + seq as u32);
            buffer.push(p);
        }

        // Now buffer is full, and we're waiting for seq 6
        assert_eq!(buffer.len(), 5);

        // Push seq 10 (way ahead, but not in sequence)
        let p10 = RtpPacket::new(Bytes::from_static(&[10]), 10, 1010);
        buffer.push(p10);

        // Should force advance and accept seq 10
        assert!(buffer.len() < 5);
    }
}

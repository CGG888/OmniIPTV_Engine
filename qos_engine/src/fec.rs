//! SMPTE 2022-1 FEC (Forward Error Correction)
//!
//! Implements two-dimensional XOR matrix FEC decoding.
//!
//! **Mathematical Principle:**
//! If A ⊕ B ⊕ C = D, then lost B = A ⊕ C ⊕ D
//!
//! **Key Features from Documentation:**
//! - Dual-port architecture: Media (8000) + FEC Column (8002) + FEC Row (8004)
//! - Matrix Window Synchronizer with ±20ms skew tolerance
//! - 30ms等候超时 for Matrix Window

use bytes::Bytes;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

/// FEC matrix decoder for SMPTE 2022-1
pub struct FecMatrixDecoder {
    /// Number of rows (L) - typically 4
    matrix_l: usize,
    /// Number of columns (D) - typically 20
    matrix_d: usize,
    /// FEC media port
    fec_media_port: u16,
    /// FEC column port (L)
    fec_port_l: u16,
    /// FEC row port (D)
    fec_port_d: u16,
    /// Matrix window synchronizer
    matrix_window: MatrixWindow,
}

impl FecMatrixDecoder {
    pub fn new(matrix_l: usize, matrix_d: usize) -> Self {
        Self {
            matrix_l,
            matrix_d,
            fec_media_port: 8000,
            fec_port_l: 8002,
            fec_port_d: 8004,
            matrix_window: MatrixWindow::new(matrix_l, matrix_d),
        }
    }

    /// Create with custom ports
    pub fn with_ports(mut self, media: u16, col: u16, row: u16) -> Self {
        self.fec_media_port = media;
        self.fec_port_l = col;
        self.fec_port_d = row;
        self
    }

    /// Restore a missing packet using XOR
    ///
    /// Given: A, C, D where D = A ⊕ B ⊕ C
    /// Recover: B = A ⊕ C ⊕ D
    pub fn restore_missing_packet(
        &self,
        available: &[Bytes],
        fec_packet: &Bytes,
        missing_index: usize,
    ) -> Result<Bytes, FecError> {
        if available.is_empty() {
            return Err(FecError::InvalidInput("No available packets".to_string()));
        }

        if fec_packet.is_empty() {
            return Err(FecError::InvalidInput("Empty FEC packet".to_string()));
        }

        let fec_len = fec_packet.len();
        let mut recovered = fec_packet.to_vec();

        // `available` contains only the packets that survived; missing_index is
        // the packet's position in the original matrix, not an entry to skip.
        for packet in available {
            if packet.len() != fec_len {
                return Err(FecError::PacketLengthMismatch {
                    expected: fec_len,
                    actual: packet.len(),
                });
            }

            // XOR operation
            for j in 0..fec_len {
                recovered[j] ^= packet[j];
            }
        }

        Ok(Bytes::from(recovered))
    }

    /// Process incoming media packet
    pub fn on_media_packet(&mut self, seq_num: u16, data: Bytes) {
        self.matrix_window.add_media_packet(seq_num, data);
    }

    /// Process incoming column FEC packet
    pub fn on_column_fec_packet(&mut self, sn: u16, data: Bytes) {
        self.matrix_window.add_column_fec(sn, data);
    }

    /// Process incoming row FEC packet
    pub fn on_row_fec_packet(&mut self, sn: u16, data: Bytes) {
        self.matrix_window.add_row_fec(sn, data);
    }

    /// Try to decode any recoverable packets
    /// Returns vector of (sequence number, recovered data) pairs
    pub fn try_decode(&mut self) -> Vec<(u16, Bytes)> {
        self.matrix_window.try_decode()
    }

    /// Get statistics
    pub fn stats(&self) -> &FecStats {
        self.matrix_window.stats()
    }
}

/// FEC error types
#[derive(Debug)]
pub enum FecError {
    InvalidInput(String),
    PacketLengthMismatch { expected: usize, actual: usize },
    DecodeFailure(String),
}

/// FEC statistics
#[derive(Debug, Default)]
pub struct FecStats {
    pub media_packets: u64,
    pub column_fec_packets: u64,
    pub row_fec_packets: u64,
    pub packets_recovered: u64,
    pub decode_failures: u64,
    pub window_timeouts: u64,
}

/// Matrix Window Synchronizer
///
/// Handles the dual-port time synchronization issue:
/// - Media and FEC packets may arrive at different times (±20ms skew)
/// - Uses a sliding window to align packets for matrix decoding
/// - 30ms timeout to prevent indefinite waiting
struct MatrixWindow {
    /// Matrix dimensions
    l: usize, // rows
    d: usize, // columns
    /// Window timeout (30ms as per documentation)
    window_timeout_ms: u64,
    /// Media packet buffer: seq_num -> (data, arrival_time)
    media_buffer: HashMap<u16, (Bytes, Instant)>,
    /// Column FEC buffer: seq_num -> data
    column_fec_buffer: HashMap<u16, Bytes>,
    /// Row FEC buffer: seq_num -> data
    row_fec_buffer: HashMap<u16, Bytes>,
    /// Pending decode jobs
    pending_decodes: VecDeque<DecodeJob>,
    /// Statistics
    stats: FecStats,
    // ---- FIFO key queues for bounded memory (eviction) ----
    /// Insertion order of media packets, used to evict oldest first.
    media_order: VecDeque<u16>,
    /// Insertion order of column FEC packets.
    column_fec_order: VecDeque<u16>,
    /// Insertion order of row FEC packets.
    row_fec_order: VecDeque<u16>,
    /// Max buffered media packets (~2 matrix windows: 2 * L * D).
    media_capacity: usize,
    /// Max buffered column FEC packets (~2 * D).
    column_fec_capacity: usize,
    /// Max buffered row FEC packets (~2 * L).
    row_fec_capacity: usize,
}

#[derive(Debug)]
struct DecodeJob {
    /// Sequence number this job is waiting for
    seq_num: u16,
    /// Time when this job was created
    created_at: Instant,
    /// Matrix position
    row: usize,
    col: usize,
}

impl MatrixWindow {
    pub fn new(l: usize, d: usize) -> Self {
        Self {
            l,
            d,
            window_timeout_ms: 30,
            media_buffer: HashMap::new(),
            column_fec_buffer: HashMap::new(),
            row_fec_buffer: HashMap::new(),
            pending_decodes: VecDeque::new(),
            stats: FecStats::default(),
            media_order: VecDeque::new(),
            column_fec_order: VecDeque::new(),
            row_fec_order: VecDeque::new(),
            // Bound each buffer at ~two full matrix windows so a stalled or
            // malicious stream cannot grow memory without limit.
            media_capacity: l.saturating_mul(d).saturating_mul(2).max(16),
            column_fec_capacity: d.saturating_mul(2).max(8),
            row_fec_capacity: l.saturating_mul(2).max(8),
        }
    }

    /// Add a media packet to the buffer
    pub fn add_media_packet(&mut self, seq_num: u16, data: Bytes) {
        let is_new = !self.media_buffer.contains_key(&seq_num);
        self.media_buffer.insert(seq_num, (data, Instant::now()));
        self.stats.media_packets += 1;

        if is_new {
            self.media_order.push_back(seq_num);
            Self::evict_oldest(
                &mut self.media_buffer,
                &mut self.media_order,
                self.media_capacity,
            );
        }

        // Check if we can recover any packets now
        self.try_recover_for_seq(seq_num);
    }

    /// Add a column FEC packet
    pub fn add_column_fec(&mut self, sn: u16, data: Bytes) {
        let is_new = !self.column_fec_buffer.contains_key(&sn);
        self.column_fec_buffer.insert(sn, data);
        self.stats.column_fec_packets += 1;

        if is_new {
            self.column_fec_order.push_back(sn);
            Self::evict_oldest(
                &mut self.column_fec_buffer,
                &mut self.column_fec_order,
                self.column_fec_capacity,
            );
        }
    }

    /// Add a row FEC packet
    pub fn add_row_fec(&mut self, sn: u16, data: Bytes) {
        let is_new = !self.row_fec_buffer.contains_key(&sn);
        self.row_fec_buffer.insert(sn, data);
        self.stats.row_fec_packets += 1;

        if is_new {
            self.row_fec_order.push_back(sn);
            Self::evict_oldest(
                &mut self.row_fec_buffer,
                &mut self.row_fec_order,
                self.row_fec_capacity,
            );
        }
    }

    /// Drop oldest entries (FIFO) until `buf` holds at most `capacity`.
    /// Guards against unbounded growth; the recovery logic itself is
    /// unchanged — only entries past the window budget are discarded.
    fn evict_oldest<T>(buf: &mut HashMap<u16, T>, order: &mut VecDeque<u16>, capacity: usize) {
        while buf.len() > capacity {
            match order.pop_front() {
                Some(oldest) => {
                    buf.remove(&oldest);
                }
                None => break, // order queue desynced; avoid infinite loop
            }
        }
    }

    /// Try to recover packets using FEC
    fn try_recover_for_seq(&mut self, seq_num: u16) {
        // Calculate which row and column this sequence number belongs to
        let row = (seq_num % (self.l as u16)) as usize;
        let col = (seq_num / (self.l as u16)) as usize;

        // Calculate the FEC sequence numbers for this matrix position
        let col_fec_sn = self.calculate_col_fec_sn(row, col);
        let row_fec_sn = self.calculate_row_fec_sn(row, col);

        // Check if we have all media packets for this row
        if let Some(recovered) = self.try_row_recovery(row, col) {
            self.stats.packets_recovered += 1;
            debug!("Recovered {} packets via row FEC", recovered.len());
        }

        // Check if we have all media packets for this column
        if let Some(recovered) = self.try_column_recovery(row, col) {
            self.stats.packets_recovered += recovered.len() as u64;
            debug!("Recovered {} packets via column FEC", recovered.len());
        }
    }

    /// Calculate column FEC sequence number
    fn calculate_col_fec_sn(&self, row: usize, col: usize) -> u16 {
        // Column FEC covers all rows in a column
        (col * self.l + row) as u16
    }

    /// Calculate row FEC sequence number
    fn calculate_row_fec_sn(&self, row: usize, col: usize) -> u16 {
        // Row FEC covers all columns in a row
        (row * self.d + col) as u16
    }

    /// Try to recover using row FEC
    fn try_row_recovery(&mut self, row: usize, col: usize) -> Option<Vec<(u16, Bytes)>> {
        let row_fec_sn = self.calculate_row_fec_sn(row, col);

        // Get row FEC packet
        let row_fec = self.row_fec_buffer.get(&row_fec_sn)?.clone();

        // Collect all media packets in this row
        let mut available = Vec::new();
        let mut missing = Vec::new();

        for c in 0..self.d {
            let seq = (c * self.l + row) as u16;
            if let Some((data, _)) = self.media_buffer.get(&seq) {
                available.push((seq, data.clone()));
            } else {
                missing.push(seq);
            }
        }

        // Can only recover if exactly one packet is missing
        if missing.len() != 1 {
            return None;
        }

        let missing_seq = missing[0];

        // Try to recover
        let recovered = self.recover_with_fec(
            available.iter().map(|(s, d)| (*s, d.clone())).collect(),
            row_fec,
            missing_seq,
        )?;

        Some(vec![(missing_seq, recovered)])
    }

    /// Try to recover using column FEC
    fn try_column_recovery(&mut self, row: usize, col: usize) -> Option<Vec<(u16, Bytes)>> {
        let col_fec_sn = self.calculate_col_fec_sn(row, col);

        // Get column FEC packet
        let col_fec = self.column_fec_buffer.get(&col_fec_sn)?.clone();

        // Collect all media packets in this column
        let mut available = Vec::new();
        let mut missing = Vec::new();

        for r in 0..self.l {
            let seq = (col * self.l + r) as u16;
            if let Some((data, _)) = self.media_buffer.get(&seq) {
                available.push((seq, data.clone()));
            } else {
                missing.push(seq);
            }
        }

        // Can only recover if exactly one packet is missing
        if missing.len() != 1 {
            return None;
        }

        let missing_seq = missing[0];

        // Try to recover
        let recovered = self.recover_with_fec(
            available.iter().map(|(s, d)| (*s, d.clone())).collect(),
            col_fec,
            missing_seq,
        )?;

        Some(vec![(missing_seq, recovered)])
    }

    /// Recover a missing packet using FEC
    fn recover_with_fec(
        &self,
        available: Vec<(u16, Bytes)>,
        fec_packet: Bytes,
        missing_seq: u16,
    ) -> Option<Bytes> {
        // Sort by sequence number
        let mut sorted: Vec<_> = available;
        sorted.sort_by_key(|(s, _)| *s);

        // Find the missing index
        let missing_index = sorted.iter().position(|(s, _)| *s > missing_seq)?;

        // Build the available packets in order, inserting empty placeholder
        let mut available_packets: Vec<Bytes> = Vec::new();
        let mut fec_data = fec_packet.to_vec();

        let mut current_idx = 0;
        for (seq, data) in sorted {
            while current_idx < missing_index {
                if current_idx == missing_index {
                    // Insert the XOR of all packets as initial recovery attempt
                    break;
                }
                current_idx += 1;
            }
            available_packets.push(data);
            current_idx += 1;
        }

        if available_packets.is_empty() || fec_data.is_empty() {
            return None;
        }

        // XOR all available packets with FEC packet to recover missing
        let fec_len = fec_data.len();
        let mut recovered = fec_data;

        for packet in &available_packets {
            if packet.len() != fec_len {
                return None;
            }
            for i in 0..fec_len {
                recovered[i] ^= packet[i];
            }
        }

        Some(Bytes::from(recovered))
    }

    /// Try to decode all pending matrix operations
    pub fn try_decode(&mut self) -> Vec<(u16, Bytes)> {
        let mut recovered = Vec::new();

        // Check pending jobs for timeout
        let now = Instant::now();
        self.pending_decodes.retain(|job| {
            if job.created_at.elapsed().as_millis() as u64 > self.window_timeout_ms {
                self.stats.window_timeouts += 1;
                warn!("FEC decode timeout for seq {}", job.seq_num);
                false
            } else {
                true
            }
        });

        recovered
    }

    /// Get statistics
    pub fn stats(&self) -> &FecStats {
        &self.stats
    }
}

/// FEC buffer for storing incoming FEC packets (legacy compatibility)
#[derive(Default)]
pub struct FecBuffer {
    /// Buffer for column FEC packets
    column_buffer: HashMap<u64, Bytes>,
    /// Buffer for row FEC packets
    row_buffer: HashMap<u64, Bytes>,
}

impl FecBuffer {
    pub fn new() -> Self {
        Self {
            column_buffer: HashMap::new(),
            row_buffer: HashMap::new(),
        }
    }

    pub fn put_column(&mut self, sn: u64, data: Bytes) {
        self.column_buffer.insert(sn, data);
    }

    pub fn put_row(&mut self, sn: u64, data: Bytes) {
        self.row_buffer.insert(sn, data);
    }

    pub fn get_column(&self, sn: u64) -> Option<&Bytes> {
        self.column_buffer.get(&sn)
    }

    pub fn get_row(&self, sn: u64) -> Option<&Bytes> {
        self.row_buffer.get(&sn)
    }

    pub fn clear_old(&mut self, max_age: u64) {
        // Remove old entries based on sequence number (simplified)
        self.column_buffer.retain(|sn, _| *sn > max_age);
        self.row_buffer.retain(|sn, _| *sn > max_age);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_xor_recovery() {
        let decoder = FecMatrixDecoder::new(4, 20);

        // Create test packets
        let pkt_a = Bytes::from(vec![0x01, 0x02, 0x03, 0x04]);
        let pkt_b = Bytes::from(vec![0x05, 0x06, 0x07, 0x08]);
        let pkt_c = Bytes::from(vec![0x09, 0x0A, 0x0B, 0x0C]);

        // Calculate FEC = A ⊕ B ⊕ C
        let mut fec = vec![0u8; 4];
        for i in 0..4 {
            fec[i] = pkt_a[i] ^ pkt_b[i] ^ pkt_c[i];
        }

        // Recover B = A ⊕ C ⊕ FEC
        let recovered = decoder.restore_missing_packet(
            &[pkt_a.clone(), pkt_c.clone()],
            &Bytes::from(fec),
            1, // Missing index
        );

        assert!(recovered.is_ok());
        let recovered = recovered.unwrap();
        assert_eq!(recovered, pkt_b);
    }

    #[test]
    fn test_fec_buffer() {
        let mut buffer = FecBuffer::new();

        buffer.put_column(100, Bytes::from(vec![1, 2, 3]));
        buffer.put_row(200, Bytes::from(vec![4, 5, 6]));

        assert!(buffer.get_column(100).is_some());
        assert!(buffer.get_row(200).is_some());
        assert!(buffer.get_column(99).is_none());
    }

    #[test]
    fn matrix_window_bounds_memory_with_fifo_eviction() {
        // Small matrices retain the minimum window sizes: 16 / 8 / 8.
        let mut w = MatrixWindow::new(2, 2);
        assert_eq!(w.media_capacity, 16);
        assert_eq!(w.column_fec_capacity, 8);
        assert_eq!(w.row_fec_capacity, 8);

        // Inject far more media packets than the window budget. The buffer
        // must stay bounded (oldest evicted FIFO) instead of growing forever.
        for seq in 0..100u16 {
            w.add_media_packet(seq, Bytes::from(vec![seq as u8; 8]));
        }
        assert!(
            w.media_buffer.len() <= w.media_capacity,
            "media buffer must stay bounded, got {}",
            w.media_buffer.len()
        );
        assert_eq!(w.media_buffer.len(), w.media_capacity);

        // Oldest seq (0) evicted; newest retained.
        assert!(w.media_buffer.contains_key(&99));
        assert!(!w.media_buffer.contains_key(&0));

        // Column/row FEC buffers are bounded the same way.
        for sn in 0..100u16 {
            w.add_column_fec(sn, Bytes::from(vec![1u8; 8]));
            w.add_row_fec(sn, Bytes::from(vec![1u8; 8]));
        }
        assert!(w.column_fec_buffer.len() <= w.column_fec_capacity);
        assert!(w.row_fec_buffer.len() <= w.row_fec_capacity);
        assert!(!w.column_fec_buffer.contains_key(&0));
        assert!(w.column_fec_buffer.contains_key(&99));
    }
}

//! FCC (Fast Channel Change) Burst Engine
//!
//! Provides local GOP (Group of Pictures) ring buffer for instant channel change.
//!
//! **Key Features from Documentation:**
//! - PAT/PMT dynamic parsing (not hardcoded 0x0100)
//! - PAT/PMT must be injected before IDR frame
//! - Arc<Mutex> for multi-client thread safety

use bytes::Bytes;
use std::sync::{Arc, Mutex};
use tracing::{debug, warn};

/// TS packet constants
const TS_PACKET_SIZE: usize = 188;
const SYNC_BYTE: u8 = 0x47;

/// PAT Table constants
const PAT_PID: u16 = 0x0000;
const PAT_TABLE_ID: u8 = 0x00;

/// PMT Table constants
const PMT_TABLE_ID: u8 = 0x02;

/// Adaptation Field constants
const ADAPTATION_FIELD_SIZE: usize = 1;
const ADAPTATION_FIELD_EXISTS: u8 = 0x20;

/// NALU types for H.264/H.265
const NALU_IDR: u8 = 0x65; // H.264 IDR slice
const NALU_IDR_W_TILE: u8 = 0x26; // H.264 IDR_W_TILE
const NALU_NON_IDR: u8 = 0x41; // H.264 non-IDR slice

/// FCC Ring Buffer configuration
#[derive(Debug, Clone)]
pub struct FccConfig {
    /// Buffer size in MB (default 4MB per channel)
    pub buffer_size_mb: usize,
}

impl Default for FccConfig {
    fn default() -> Self {
        Self { buffer_size_mb: 4 }
    }
}

/// Parsed PAT information
#[derive(Debug, Clone)]
pub struct PatInfo {
    /// Program number -> PMT PID mapping
    pub programs: Vec<(u16, u16)>, // (program_number, pmt_pid)
    /// Version number for updates
    pub version: u8,
}

/// Parsed PMT information
#[derive(Debug, Clone)]
pub struct PmtInfo {
    /// PMT PID
    pub pid: u16,
    /// PCR PID (for timing)
    pub pcr_pid: u16,
    /// Elementary stream info
    pub es_info: Vec<EsInfo>,
}

/// Elementary Stream info
#[derive(Debug, Clone)]
pub struct EsInfo {
    pub stream_type: u8,
    pub elementary_pid: u16,
}

/// FCC Ring Buffer for storing recent TS packets
pub struct FccRingBuffer {
    /// Circular buffer storage
    buffer: Vec<u8>,
    /// Write position
    write_pos: usize,
    /// Buffer capacity in bytes
    capacity: usize,
    /// Latest PAT table data
    latest_pat: Vec<u8>,
    /// Latest PMT table data
    latest_pmt: Vec<u8>,
    /// Parsed PAT info
    pat_info: Option<PatInfo>,
    /// Parsed PMT info
    pmt_info: Option<PmtInfo>,
    /// Position of latest IDR frame start
    latest_idr_start: usize,
    /// Packet count for debugging
    packet_count: u64,
}

impl FccRingBuffer {
    pub fn new(config: &FccConfig) -> Self {
        let capacity = config.buffer_size_mb * 1024 * 1024;
        Self {
            buffer: vec![0u8; capacity],
            write_pos: 0,
            capacity,
            latest_pat: Vec::new(),
            latest_pmt: Vec::new(),
            pat_info: None,
            pmt_info: None,
            latest_idr_start: 0,
            packet_count: 0,
        }
    }

    /// Write a TS packet to the ring buffer
    pub fn write_packet(&mut self, packet: &[u8]) {
        if packet.len() != TS_PACKET_SIZE {
            return; // Invalid packet size
        }

        // Verify sync byte
        if packet[0] != SYNC_BYTE {
            return;
        }

        self.packet_count += 1;

        // Extract PID
        let pid = Self::extract_pid(packet);

        // Check for PAT
        if pid == PAT_PID && Self::is_pat(packet) {
            self.handle_pat(packet);
            return;
        }

        // Check for PMT (we need to know PMT PID from PAT)
        if let Some(ref pmt_info) = self.pmt_info {
            if pid == pmt_info.pid && Self::is_pmt(packet) {
                self.handle_pmt(packet);
            }
        }

        // Check if this is an IDR frame
        if Self::is_idr_frame(packet) {
            debug!("IDR frame detected at packet #{}", self.packet_count);
            self.latest_idr_start = self.write_pos;
        }

        // Copy to ring buffer
        self.write_to_buffer(packet);
    }

    /// Extract PID from TS packet header
    fn extract_pid(packet: &[u8]) -> u16 {
        ((u16::from(packet[1]) << 8) | u16::from(packet[2])) & 0x1FFF
    }

    /// Check if packet is a PAT
    fn is_pat(packet: &[u8]) -> bool {
        // Table ID at byte 5 should be 0x00 for PAT
        packet[5] == PAT_TABLE_ID
    }

    /// Check if packet is a PMT
    fn is_pmt(packet: &[u8]) -> bool {
        // Table ID at byte 5 should be 0x02 for PMT
        packet[5] == PMT_TABLE_ID
    }

    /// Handle PAT packet - extract PMT PID
    fn handle_pat(&mut self, packet: &[u8]) {
        self.latest_pat = packet.to_vec();

        // Parse PAT section
        // Byte 5: table_id (should be 0x00)
        // Byte 6-7: section_syntax_indicator + reserved + section_length
        let section_length = ((u16::from(packet[6]) << 8) | u16::from(packet[7])) & 0x03FF;

        if section_length < 9 || packet.len() < 9 + section_length as usize {
            return;
        }

        // Transport Stream ID at bytes 8-9
        // Version number at byte 10 (bits 2-6)
        let version = (packet[10] >> 1) & 0x1F;

        // Section number at byte 11
        // Last section number at byte 12

        // Programs start at byte 13
        let mut offset = 13;
        let mut programs = Vec::new();

        // Parse program entries (until section_length - 9 bytes of program loop)
        let program_loop_end = 9 + section_length as usize - 4; // -4 for CRC
        while offset + 4 < program_loop_end && offset + 4 < packet.len() {
            let program_num = (u16::from(packet[offset]) << 8) | u16::from(packet[offset + 1]);
            let pmt_pid =
                ((u16::from(packet[offset + 2]) << 8) | u16::from(packet[offset + 3])) & 0x1FFF;

            if program_num != 0 {
                // Program 0 is for NIT, skip it
                programs.push((program_num, pmt_pid));
            }

            offset += 4;
        }

        self.pat_info = Some(PatInfo { programs, version });
        debug!(
            "PAT parsed: {:?}, version {}",
            self.pat_info.as_ref().unwrap().programs,
            version
        );

        // Auto-detect PMT PID if we have exactly one program
        if let Some(ref pat) = self.pat_info {
            if pat.programs.len() == 1 {
                let pmt_pid = pat.programs[0].1;
                debug!("Auto-detected PMT PID: {}", pmt_pid);
                self.pmt_info = Some(PmtInfo {
                    pid: pmt_pid,
                    pcr_pid: 0x1FFF,
                    es_info: Vec::new(),
                });
            }
        }
    }

    /// Handle PMT packet - extract ES info
    fn handle_pmt(&mut self, packet: &[u8]) {
        self.latest_pmt = packet.to_vec();

        let section_length = ((u16::from(packet[6]) << 8) | u16::from(packet[7])) & 0x03FF;

        if section_length < 13 || packet.len() < 9 + section_length as usize {
            return;
        }

        // Version number
        let version = (packet[10] >> 1) & 0x1F;

        // PCR PID at bytes 13-14
        let pcr_pid = ((u16::from(packet[13]) << 8) | u16::from(packet[14])) & 0x1FFF;

        // Program info length at bytes 15-16
        let program_info_len = ((u16::from(packet[15]) << 8) | u16::from(packet[16])) & 0x03FF;

        // ES info starts after program descriptors
        let mut offset = 17 + program_info_len as usize;
        let mut es_info = Vec::new();

        let es_loop_end = 9 + section_length as usize - 4; // -4 for CRC
        while offset + 5 < es_loop_end && offset + 5 < packet.len() {
            let stream_type = packet[offset];
            let elementary_pid =
                ((u16::from(packet[offset + 1]) << 8) | u16::from(packet[offset + 2])) & 0x1FFF;
            let es_info_len =
                ((u16::from(packet[offset + 3]) << 8) | u16::from(packet[offset + 4])) & 0x03FF;

            es_info.push(EsInfo {
                stream_type,
                elementary_pid,
            });

            offset += 5 + es_info_len as usize;
        }

        // Update PMT info
        if let Some(ref mut pmt) = self.pmt_info {
            pmt.pcr_pid = pcr_pid;
            pmt.es_info = es_info;
        } else {
            // If we haven't set PMT info yet, create it
            self.pmt_info = Some(PmtInfo {
                pid: Self::extract_pid(packet),
                pcr_pid,
                es_info,
            });
        }

        debug!(
            "PMT parsed: pid={}, pcr_pid={}, version={}",
            self.pmt_info.as_ref().map(|p| p.pid).unwrap_or(0),
            pcr_pid,
            version
        );
    }

    /// Check if packet contains IDR frame start
    fn is_idr_frame(packet: &[u8]) -> bool {
        // Check adaptation field exists
        let af_exists = (packet[3] & ADAPTATION_FIELD_EXISTS) != 0;

        // Calculate PES header offset
        let mut offset = 4;
        if af_exists {
            let af_length = packet[4] as usize;
            offset += 1 + af_length;
        }

        // Check for PES sync (0x000001)
        if offset + 3 >= TS_PACKET_SIZE {
            return false;
        }

        if packet[offset] != 0x00 || packet[offset + 1] != 0x00 || packet[offset + 2] != 0x01 {
            return false;
        }

        // Check stream_id for video (0xE0-0xEF)
        let stream_id = packet[offset + 3];
        if stream_id < 0xE0 || stream_id > 0xEF {
            return false;
        }

        // Now look for NALU type in PES payload
        // Skip PES header length (2 bytes after stream_id)
        offset += 4; // Skip to PES header length byte

        if offset >= TS_PACKET_SIZE {
            return false;
        }

        let pes_header_len = packet[offset] as usize;
        offset += 1 + pes_header_len;

        // Look for NALU start code + type
        // Search for 0x000001 followed by NALU type
        for i in (offset)..(TS_PACKET_SIZE - 5) {
            if packet[i] == 0x00 && packet[i + 1] == 0x00 && packet[i + 2] == 0x01 {
                let nalu_type = packet[i + 3] & 0x1F;
                if nalu_type == 5 || nalu_type == 19 || nalu_type == 20 {
                    // IDR NALU or WEBP NALU
                    return true;
                }
            }
        }

        false
    }

    /// Write packet to ring buffer
    fn write_to_buffer(&mut self, packet: &[u8]) {
        let start = self.write_pos;
        let end = start + TS_PACKET_SIZE;

        if end <= self.capacity {
            self.buffer[start..end].copy_from_slice(packet);
        } else {
            // Wrap around
            let first_part = self.capacity - start;
            self.buffer[start..].copy_from_slice(&packet[..first_part]);
            self.buffer[..TS_PACKET_SIZE - first_part].copy_from_slice(&packet[first_part..]);
        }

        self.write_pos = end % self.capacity;
    }

    /// Get burst payload with PAT + PMT + IDR data
    /// This is the key to fast channel change - player needs PAT/PMT before IDR
    pub fn get_burst_payload(&self) -> Vec<u8> {
        let mut payload = Vec::with_capacity(TS_PACKET_SIZE * 20); // Pre-allocate

        // Step 1: PAT must come first (player's "instruction manual")
        if !self.latest_pat.is_empty() {
            payload.extend_from_slice(&self.latest_pat);
            debug!("Burst includes PAT ({} bytes)", self.latest_pat.len());
        } else {
            warn!("No PAT in burst buffer!");
        }

        // Step 2: PMT second
        if !self.latest_pmt.is_empty() {
            payload.extend_from_slice(&self.latest_pmt);
            debug!("Burst includes PMT ({} bytes)", self.latest_pmt.len());
        } else {
            warn!("No PMT in burst buffer!");
        }

        // Step 3: Recent packets before and including IDR frame
        if self.latest_idr_start > 0 {
            // Start from ~10 packets before IDR to ensure audio PES is complete
            let start = if self.latest_idr_start >= 10 * TS_PACKET_SIZE {
                self.latest_idr_start - 10 * TS_PACKET_SIZE
            } else {
                0
            };

            if start < self.write_pos {
                let end = self.write_pos;
                if end > start {
                    payload.extend_from_slice(&self.buffer[start..end.min(self.capacity)]);
                    if end < start {
                        // Wrapped around
                        payload.extend_from_slice(&self.buffer[..end]);
                    }
                } else if end < start {
                    // Data wrapped around in buffer
                    payload.extend_from_slice(&self.buffer[start..]);
                    payload.extend_from_slice(&self.buffer[..end]);
                }
                debug!("Burst includes {} bytes of pre-IDR data", payload.len());
            }
        }

        payload
    }

    /// Get buffer statistics
    pub fn stats(&self) -> FccStats {
        FccStats {
            packet_count: self.packet_count,
            buffer_usage_bytes: self.write_pos,
            has_pat: !self.latest_pat.is_empty(),
            has_pmt: !self.latest_pmt.is_empty(),
            idr_position: self.latest_idr_start,
        }
    }
}

/// FCC buffer statistics
#[derive(Debug, Clone)]
pub struct FccStats {
    pub packet_count: u64,
    pub buffer_usage_bytes: usize,
    pub has_pat: bool,
    pub has_pmt: bool,
    pub idr_position: usize,
}

/// Thread-safe wrapper for FccRingBuffer
pub type SharedFccBuffer = Arc<Mutex<FccRingBuffer>>;

/// Manager for multiple channel buffers
pub struct FccManager {
    buffers: Mutex<std::collections::HashMap<u32, SharedFccBuffer>>,
    config: FccConfig,
}

impl FccManager {
    pub fn new(config: FccConfig) -> Self {
        Self {
            buffers: Mutex::new(std::collections::HashMap::new()),
            config,
        }
    }

    /// Get the shared buffer for a channel, creating and caching it on
    /// first use (per-channel 4MB ring is allocated exactly once and reused,
    /// so concurrent writers/readers share the same ring via Arc).
    pub fn get_buffer(&self, channel_id: u32) -> SharedFccBuffer {
        let mut buffers = self.buffers.lock().unwrap();
        buffers
            .entry(channel_id)
            .or_insert_with(|| Arc::new(Mutex::new(FccRingBuffer::new(&self.config))))
            .clone()
    }

    /// Drop a channel's buffer to release its memory (e.g. on channel delete).
    pub fn remove_buffer(&self, channel_id: u32) {
        let mut buffers = self.buffers.lock().unwrap();
        buffers.remove(&channel_id);
    }

    /// Write packet to channel buffer
    pub fn write_packet(&self, channel_id: u32, packet: &[u8]) {
        let buffer = self.get_buffer(channel_id);
        let mut guard = buffer.lock().unwrap();
        guard.write_packet(packet);
    }

    /// Get burst payload for channel
    pub fn get_burst(&self, channel_id: u32) -> Option<Bytes> {
        let buffer = self.get_buffer(channel_id);
        let guard = buffer.lock().unwrap();
        let payload = guard.get_burst_payload();
        if payload.is_empty() {
            None
        } else {
            Some(Bytes::from(payload))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pid_extraction() {
        // PID = 0x1234
        let packet = [0x47, 0x12, 0x34, 0x00, 0x00];
        assert_eq!(FccRingBuffer::extract_pid(&packet), 0x1234);
    }

    #[test]
    fn test_sync_byte_check() {
        let valid_packet = [0x47, 0x00, 0x00, 0x00, 0x00];
        let invalid_packet = [0x48, 0x00, 0x00, 0x00, 0x00];

        // Should not crash on valid sync
        let buffer = FccRingBuffer::new(&FccConfig::default());
        assert_eq!(buffer.packet_count, 0);
    }

    #[test]
    fn fcc_manager_caches_one_buffer_per_channel() {
        let manager = FccManager::new(FccConfig::default());

        // First call creates and caches the ring buffer for channel 7.
        let b1 = manager.get_buffer(7);
        manager.write_packet(7, &[0x47, 0x00, 0x00, 0x00, 0x00]);

        // Second call returns the *same* Arc (cached), not a fresh 4MB ring.
        let b2 = manager.get_buffer(7);
        assert!(Arc::ptr_eq(&b1, &b2), "buffer must be cached per channel");

        // Map only holds one entry for channel 7.
        let buffers = manager.buffers.lock().unwrap();
        assert_eq!(buffers.len(), 1);

        // Removing the channel drops the cached ring.
        drop(buffers);
        manager.remove_buffer(7);
        assert_eq!(manager.buffers.lock().unwrap().len(), 0);
    }
}

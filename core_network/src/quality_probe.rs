//! Quality probe: read a source's SPS and report its real resolution.
//!
//! The engine never had this: quality tags came from the operator portal
//! attributes or an M3U `tag=` attribute, so an imported source had no way to
//! learn what it actually carries. This module demuxes MPEG-TS far enough to
//! find the video elementary stream, then hands the SPS to [`crate::sps`].
//!
//! Two facts measured on the Hunan Changde IPTV network shape the design:
//!
//! * a plain IGMP join lands mid-GOP, so the first packets carry only non-IDR
//!   slices — the SPS arrives with the next IDR (0.23 s on a 4K source, 0.69 s
//!   on an HD source at the measured bitrates);
//! * an FCC fast start begins on an IDR, so the SPS is in the first datagram.
//!
//! The probe therefore returns **as soon as an SPS parses** and is bounded by a
//! caller-supplied timeout instead of a fixed capture window.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use crate::sps::{parse_sps, VideoInfo};

/// MPEG-TS packet size.
const TS_PACKET: usize = 188;
/// Upper bound on the buffered video elementary stream (bytes).
const ES_CAP: usize = 1 << 20;
/// PTS samples kept for the frame-rate fallback.
const PTS_SAMPLES: usize = 8;
/// Guardrail: a multicast probe never reads more than this many bytes without
/// an SPS (a failed source used to pull ~9.5 MB in 2 s; 4 MiB still covers a
/// UHD IDR gap).
pub const MULTICAST_MAX_BYTES: u64 = 4 << 20;
/// Guardrail: give up early when a multicast probe received zero bytes (group
/// unreachable / no traffic) instead of waiting out the full timeout.
pub const MULTICAST_EMPTY_TIMEOUT_MS: u64 = 500;
/// How much of the probe timeout may be spent on the FCC fast-start burst
/// before falling back to a plain IGMP join.
pub const FCC_PROBE_BUDGET_MS: u64 = 800;

/// What a probe learned about one source.
#[derive(Debug, Clone, Default)]
pub struct ProbeOutcome {
    pub info: Option<VideoInfo>,
    /// Frame rate derived from PTS deltas (used when the SPS has no VUI timing).
    pub fps_from_pts: Option<f64>,
    pub bytes: u64,
    pub elapsed: Duration,
    /// Why nothing was found, when `info` is `None`.
    pub reason: Option<String>,
}

impl ProbeOutcome {
    /// Frame rate from the SPS when present, else the PTS estimate.
    pub fn fps(&self) -> Option<f64> {
        self.info.as_ref().and_then(|i| i.fps).or(self.fps_from_pts)
    }
}

/// Incremental MPEG-TS demuxer that stops at the first parsable SPS.
pub struct SpsFinder {
    ts: Vec<u8>,
    pmt_pid: Option<u16>,
    video_pid: Option<u16>,
    video_stream_type: Option<u8>,
    es: Vec<u8>,
    scan_from: usize,
    pts: Vec<u64>,
}

impl Default for SpsFinder {
    fn default() -> Self {
        Self::new()
    }
}

impl SpsFinder {
    pub fn new() -> Self {
        Self {
            ts: Vec::new(),
            pmt_pid: None,
            video_pid: None,
            video_stream_type: None,
            es: Vec::new(),
            scan_from: 0,
            pts: Vec::new(),
        }
    }

    pub fn video_stream_type(&self) -> Option<u8> {
        self.video_stream_type
    }

    /// Feed raw transport-stream bytes (any chunking). Returns the parsed video
    /// info as soon as an SPS is available.
    pub fn feed(&mut self, data: &[u8]) -> Option<VideoInfo> {
        self.ts.extend_from_slice(data);
        loop {
            // Align to a sync byte; drop garbage when the stream is misaligned.
            if self.ts.len() < TS_PACKET {
                return None;
            }
            if self.ts[0] != 0x47 {
                match self.ts.iter().position(|&b| b == 0x47) {
                    Some(pos) => {
                        self.ts.drain(..pos);
                    }
                    None => {
                        self.ts.clear();
                        return None;
                    }
                }
                if self.ts.len() < TS_PACKET {
                    return None;
                }
            }
            if self.ts.len() < TS_PACKET {
                return None;
            }
            let packet: Vec<u8> = self.ts[..TS_PACKET].to_vec();
            self.ts.drain(..TS_PACKET);
            if let Some(info) = self.handle_packet(&packet) {
                return Some(info);
            }
        }
    }

    fn handle_packet(&mut self, p: &[u8]) -> Option<VideoInfo> {
        if p.len() < TS_PACKET || p[0] != 0x47 {
            return None;
        }
        if p[1] & 0x80 != 0 {
            return None; // transport error indicator
        }
        let pusi = p[1] & 0x40 != 0;
        let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
        let afc = (p[3] >> 4) & 0x03;
        let mut off = 4usize;
        if afc & 0x02 != 0 {
            let af_len = p[4] as usize;
            off = 5 + af_len;
        }
        if afc & 0x01 == 0 || off >= TS_PACKET {
            return None; // no payload
        }
        let payload = &p[off..];

        if pid == 0 {
            if pusi {
                self.parse_pat(payload);
            }
            return None;
        }
        if Some(pid) == self.pmt_pid {
            if pusi {
                self.parse_pmt(payload);
            }
            return None;
        }
        if Some(pid) != self.video_pid {
            return None;
        }
        self.push_video(payload, pusi);
        self.scan_sps()
    }

    fn section(payload: &[u8]) -> Option<&[u8]> {
        if payload.is_empty() {
            return None;
        }
        let pointer = payload[0] as usize;
        let start = 1 + pointer;
        if start + 3 > payload.len() {
            return None;
        }
        let section = &payload[start..];
        let section_length = (((section[1] & 0x0F) as usize) << 8) | section[2] as usize;
        let end = (3 + section_length).min(section.len());
        if end <= 3 {
            return None;
        }
        Some(&section[..end])
    }

    fn parse_pat(&mut self, payload: &[u8]) {
        let Some(section) = Self::section(payload) else {
            return;
        };
        if section[0] != 0x00 {
            return;
        }
        // table_id(1) + section_length(2) + tsid(2) + version(1) + sec(1) + last(1)
        let mut i = 8usize;
        while i + 4 <= section.len() {
            let program = ((section[i] as u16) << 8) | section[i + 1] as u16;
            let pid = (((section[i + 2] & 0x1F) as u16) << 8) | section[i + 3] as u16;
            if program != 0 {
                self.pmt_pid = Some(pid);
                return;
            }
            i += 4;
        }
    }

    fn parse_pmt(&mut self, payload: &[u8]) {
        let Some(section) = Self::section(payload) else {
            return;
        };
        if section[0] != 0x02 || section.len() < 12 {
            return;
        }
        let program_info_len = (((section[10] & 0x0F) as usize) << 8) | section[11] as usize;
        let mut i = 12 + program_info_len;
        while i + 5 <= section.len() {
            let stream_type = section[i];
            let pid = (((section[i + 1] & 0x1F) as u16) << 8) | section[i + 2] as u16;
            let es_info_len = (((section[i + 3] & 0x0F) as usize) << 8) | section[i + 4] as usize;
            if matches!(stream_type, 0x01 | 0x02 | 0x10 | 0x1B | 0x24 | 0x27) {
                self.video_pid = Some(pid);
                self.video_stream_type = Some(stream_type);
                return;
            }
            i += 5 + es_info_len;
        }
    }

    fn push_video(&mut self, payload: &[u8], pusi: bool) {
        let mut es_start = 0usize;
        if pusi && payload.len() >= 14 && payload[0] == 0 && payload[1] == 0 && payload[2] == 1 {
            let pts_dts = (payload[7] >> 6) & 0x03;
            let header_len = payload[8] as usize;
            if pts_dts & 0x02 != 0 && payload.len() >= 14 {
                let b = &payload[9..14];
                let pts = (((b[0] >> 1) & 0x07) as u64) << 30
                    | (b[1] as u64) << 22
                    | (((b[2] >> 1) as u64) << 15)
                    | (b[3] as u64) << 7
                    | ((b[4] >> 1) as u64);
                if self.pts.len() < PTS_SAMPLES {
                    self.pts.push(pts);
                }
            }
            es_start = (9 + header_len).min(payload.len());
        }
        self.es.extend_from_slice(&payload[es_start..]);
        if self.es.len() > ES_CAP {
            let drop = self.es.len() - ES_CAP;
            self.es.drain(..drop);
            self.scan_from = self.scan_from.saturating_sub(drop);
        }
    }

    fn scan_sps(&mut self) -> Option<VideoInfo> {
        let mut i = self.scan_from;
        while i + 4 < self.es.len() {
            if self.es[i] == 0 && self.es[i + 1] == 0 && self.es[i + 2] == 1 {
                let nal_start = i + 3;
                let mut end = nal_start;
                while end + 2 < self.es.len()
                    && !(self.es[end] == 0 && self.es[end + 1] == 0 && self.es[end + 2] == 1)
                {
                    end += 1;
                }
                // `parse_sps` already applies the plausibility gate; an
                // implausible false-positive SPS falls through and scanning
                // continues to the next NAL/start-code.
                if let Some(info) = parse_sps(&self.es[nal_start..end]) {
                    return Some(info);
                }
                i = end;
                continue;
            }
            i += 1;
        }
        self.scan_from = self.es.len().saturating_sub(4);
        None
    }

    /// Frame rate from the collected PTS samples (90 kHz clock).
    pub fn fps_from_pts(&self) -> Option<f64> {
        if self.pts.len() < 3 {
            return None;
        }
        let mut deltas: Vec<u64> = self
            .pts
            .windows(2)
            .map(|w| w[1].saturating_sub(w[0]))
            .collect();
        deltas.retain(|&d| d > 0);
        if deltas.is_empty() {
            return None;
        }
        deltas.sort_unstable();
        let median = deltas[deltas.len() / 2];
        if median == 0 {
            return None;
        }
        Some(90_000.0 / median as f64)
    }
}

/// Multicast probe configuration.
#[derive(Debug, Clone)]
pub struct MulticastProbeCfg {
    pub timeout: Duration,
    pub interface_ip: Ipv4Addr,
    pub interface_name: Option<String>,
    /// Optional `?fcc=ip:port` endpoint; when present the probe first tries the
    /// operator's FCC unicast burst (starts on an IDR, so the SPS arrives in
    /// the first datagram) and falls back to a plain IGMP join on refusal.
    pub fcc_server: Option<SocketAddr>,
}

impl Default for MulticastProbeCfg {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(2000),
            interface_ip: Ipv4Addr::UNSPECIFIED,
            interface_name: None,
            fcc_server: None,
        }
    }
}

/// One bounded FCC fast-start attempt for a probe.
///
/// Reuses the production [`crate::fcc::Session`] state machine (FMT 2 request,
/// redirect handling, media-port probing) but stops at the first parsable SPS
/// and always sends the FMT 5 termination when the server was accepted. Any
/// refusal, timeout or malformed burst returns `None` so the caller falls back
/// to the plain multicast join.
async fn probe_fcc_burst(
    group: Ipv4Addr,
    port: u16,
    server: SocketAddr,
    cfg: &MulticastProbeCfg,
    budget: Duration,
) -> Option<(VideoInfo, u64, Option<f64>)> {
    use std::io::ErrorKind;

    let mut sess =
        crate::fcc::Session::start(group, port, server, cfg.interface_name.as_deref()).ok()?;
    let deadline = Instant::now() + budget;
    let mut finder = SpsFinder::new();
    let mut buf = vec![0u8; 65536];
    let mut bytes = 0u64;
    let result = loop {
        if Instant::now() >= deadline {
            break None;
        }
        match sess.recv_from(&mut buf) {
            Ok((n, _)) => {
                match sess.on_datagram(&buf[..n]) {
                    crate::fcc::Action::ForwardMedia => {
                        if let Some(ts) = crate::channel::fcc_media_payload(&buf[..n]) {
                            bytes += ts.len() as u64;
                            if let Some(info) = finder.feed(ts) {
                                break Some((info, bytes, finder.fps_from_pts()));
                            }
                            if bytes >= MULTICAST_MAX_BYTES {
                                break None;
                            }
                        }
                    }
                    crate::fcc::Action::SwitchToMulticast => break None,
                    crate::fcc::Action::ResendRequest => {
                        let _ = sess.resend_request();
                    }
                    crate::fcc::Action::Ignore => {}
                }
                sess.reprobe();
            }
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(2)).await;
                sess.reprobe();
            }
            Err(_) => break None,
        }
    };
    if sess.should_terminate() {
        sess.send_term(0);
    }
    result
}

/// Join one multicast group and read its SPS.
///
/// Plain IGMP join only (no FCC): the FCC fast start would deliver the SPS in
/// the first datagram, but a standalone handshake is out of scope for this
/// round — the timeout covers the wait for the next IDR instead.
pub async fn probe_multicast(
    group: Ipv4Addr,
    port: u16,
    cfg: &MulticastProbeCfg,
) -> crate::Result<ProbeOutcome> {
    let started = Instant::now();
    let mut out = ProbeOutcome::default();

    // Fast start: the FCC unicast burst begins on an IDR, so the SPS is in its
    // first datagram instead of waiting for the next multicast IDR.
    if let Some(server) = cfg.fcc_server {
        let budget = cfg.timeout.min(Duration::from_millis(FCC_PROBE_BUDGET_MS));
        if let Some((info, bytes, fps_from_pts)) =
            probe_fcc_burst(group, port, server, cfg, budget).await
        {
            out.info = Some(info);
            out.fps_from_pts = fps_from_pts;
            out.bytes = bytes;
            out.elapsed = started.elapsed();
            return Ok(out);
        }
    }

    let mcast_started = Instant::now();
    let config = crate::config::MulticastConfig {
        multicast_ip: group,
        port,
        interface_ip: cfg.interface_ip,
        interface_name: cfg.interface_name.clone(),
        recv_buffer_size: 1 << 20,
        multicast_ttl: 64,
    };
    let socket = crate::igmp::create_multicast_socket(&config)?;
    let socket = socket.into_std()?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    let socket = tokio::net::UdpSocket::from_std(socket)?;

    let mut finder = SpsFinder::new();
    let mut buf = vec![0u8; 65536];
    let empty_deadline = cfg
        .timeout
        .min(Duration::from_millis(MULTICAST_EMPTY_TIMEOUT_MS));
    let mut hit_byte_cap = false;
    while started.elapsed() < cfg.timeout {
        if out.bytes == 0 && mcast_started.elapsed() >= empty_deadline {
            break;
        }
        let remaining = cfg.timeout.saturating_sub(started.elapsed());
        let wait = remaining.min(Duration::from_millis(200));
        match tokio::time::timeout(wait, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => {
                out.bytes += n as u64;
                let ts = crate::channel::strip_rtp_payload(&buf[..n]);
                if let Some(info) = finder.feed(ts) {
                    out.info = Some(info);
                    out.fps_from_pts = finder.fps_from_pts();
                    out.elapsed = started.elapsed();
                    return Ok(out);
                }
                if out.bytes >= MULTICAST_MAX_BYTES {
                    hit_byte_cap = true;
                    break;
                }
            }
            Ok(Err(_)) => break,
            Err(_) => continue,
        }
    }

    out.fps_from_pts = finder.fps_from_pts();
    out.elapsed = started.elapsed();
    if out.info.is_none() {
        out.reason = Some(multicast_missing_reason(
            out.bytes,
            hit_byte_cap,
            cfg.timeout,
            out.elapsed,
        ));
    }
    Ok(out)
}

/// Stable reason text for a multicast probe that produced no SPS, shared by
/// the loop above and its unit tests.
fn multicast_missing_reason(
    bytes: u64,
    hit_byte_cap: bool,
    timeout: Duration,
    elapsed: Duration,
) -> String {
    if bytes == 0 {
        format!(
            "{} ms 内未收到组播数据（0 字节，已提前结束；上限 {} ms）",
            elapsed.as_millis(),
            timeout.as_millis()
        )
    } else if hit_byte_cap {
        format!(
            "组播读取达到上限 {} MiB，仍未解析到 SPS（已收 {} 字节，耗时 {} ms）",
            MULTICAST_MAX_BYTES / (1024 * 1024),
            bytes,
            elapsed.as_millis()
        )
    } else {
        format!(
            "{} ms 内未解析到 SPS（已收 {} 字节）",
            timeout.as_millis(),
            bytes
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal TS stream: PAT → PMT → one video PES carrying an SPS.
    fn ts_with_sps(sps: &[u8], stream_type: u8) -> Vec<u8> {
        fn packet(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
            let mut p = vec![0u8; TS_PACKET];
            p[0] = 0x47;
            p[1] = ((pusi as u8) << 6) | ((pid >> 8) as u8 & 0x1F);
            p[2] = (pid & 0xFF) as u8;
            p[3] = 0x10; // payload only
            let n = payload.len().min(TS_PACKET - 4);
            p[4..4 + n].copy_from_slice(&payload[..n]);
            p
        }

        let mut out = Vec::new();
        // PAT: program 1 → PMT PID 0x1000
        // table_id(1) + section_length(2)=13 + tsid(2) + version(1) + sec(1) + last(1)
        // + program(2) + reserved|PMT_PID(2) + CRC(4)
        let pat: Vec<u8> = vec![
            0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let mut pat_payload = vec![0x00u8];
        pat_payload.extend_from_slice(&pat);
        out.extend(packet(0, true, &pat_payload));

        // PMT: stream_type → video PID 0x0100
        let pmt: Vec<u8> = vec![
            0x02,
            0xB0,
            0x12,
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0xE1,
            0x00,
            0xF0,
            0x00,
            stream_type,
            0xE1,
            0x00,
            0xF0,
            0x00,
            0x00,
            0x00,
            0x00,
        ];
        let mut pmt_payload = vec![0x00u8];
        pmt_payload.extend_from_slice(&pmt);
        out.extend(packet(0x1000, true, &pmt_payload));

        // Video PES with an Annex-B SPS.
        let mut es = vec![0u8, 0, 0, 1];
        es.extend_from_slice(sps);
        let mut pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        pes.extend_from_slice(&[0x21, 0x00, 0x01, 0x00, 0x01]); // PTS
        pes.extend_from_slice(&es);
        out.extend(packet(0x0100, true, &pes));
        out
    }

    const H264_SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x29, 0xac, 0x2b, 0x40, 0x3c, 0x02, 0x23, 0xef, 0x01, 0x10, 0x00, 0x00,
        0x3e, 0x80, 0x00, 0x0c, 0x35, 0x0e, 0x00, 0x00, 0x30, 0x1e, 0xe6, 0x20, 0x00, 0x02, 0xb4,
        0x62, 0x6e, 0xf2, 0xe0, 0xf8, 0xe1, 0x35, 0x00, 0x00,
    ];
    const HEVC_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x40, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
        0x00, 0x03, 0x00, 0x96, 0xa0, 0x01, 0xe0, 0x20, 0x02, 0x20, 0x7c, 0x4e, 0x5a, 0xd2, 0x90,
        0x84, 0x64, 0xb0, 0xc0, 0x6d, 0x42, 0x44, 0x82, 0x41, 0x00, 0x00, 0x03, 0x03, 0xe8, 0x00,
        0x00, 0x61, 0xa8, 0x08, 0x00,
    ];

    #[test]
    fn finds_an_h264_sps_behind_pat_and_pmt() {
        let mut f = SpsFinder::new();
        let info = f.feed(&ts_with_sps(H264_SPS, 0x1B)).expect("sps");
        assert_eq!((info.codec, info.width, info.height), ("h264", 1920, 1080));
        assert_eq!(f.video_stream_type(), Some(0x1B));
    }

    #[test]
    fn finds_a_hevc_sps() {
        let mut f = SpsFinder::new();
        let info = f.feed(&ts_with_sps(HEVC_SPS, 0x24)).expect("sps");
        assert_eq!((info.codec, info.width, info.height), ("hevc", 3840, 2160));
    }

    #[test]
    fn survives_chunked_and_misaligned_input() {
        let ts = ts_with_sps(H264_SPS, 0x1B);
        let mut f = SpsFinder::new();
        // Garbage prefix, then the stream in 7-byte chunks.
        let mut data = vec![0xAA, 0xBB, 0xCC];
        data.extend_from_slice(&ts);
        let mut found = None;
        for chunk in data.chunks(7) {
            if let Some(info) = f.feed(chunk) {
                found = Some(info);
                break;
            }
        }
        let info = found.expect("sps");
        assert_eq!((info.width, info.height), (1920, 1080));
    }

    #[test]
    fn returns_none_without_a_video_pid() {
        let mut f = SpsFinder::new();
        // Only PAT/PMT-less packets: no SPS can appear.
        assert!(f.feed(&[0x47, 0x1F, 0xFF, 0x10, 0x00]).is_none());
        assert!(f.fps_from_pts().is_none());
    }

    #[test]
    fn derives_fps_from_pts_deltas() {
        let mut f = SpsFinder::new();
        f.pts = vec![0, 3600, 7200, 10800];
        let fps = f.fps_from_pts().expect("fps");
        assert!((fps - 25.0).abs() < 0.01, "{fps}");
    }

    #[test]
    fn zero_byte_probe_fails_fast_with_a_clear_reason() {
        let reason = multicast_missing_reason(
            0,
            false,
            Duration::from_millis(2000),
            Duration::from_millis(500),
        );
        assert!(reason.contains("0 字节"), "{reason}");
        assert!(reason.contains("提前结束"), "{reason}");
        assert!(reason.contains("500 ms"), "{reason}");
    }

    #[test]
    fn multicast_byte_cap_stops_the_probe_with_a_clear_reason() {
        let reason = multicast_missing_reason(
            MULTICAST_MAX_BYTES,
            true,
            Duration::from_millis(2000),
            Duration::from_millis(900),
        );
        assert!(reason.contains("上限 4 MiB"), "{reason}");
        assert!(reason.contains("4194304"), "{reason}");
        // A normal timeout report still names the waited time and byte count.
        let timeout = multicast_missing_reason(
            512,
            false,
            Duration::from_millis(2000),
            Duration::from_millis(2000),
        );
        assert!(timeout.contains("2000 ms"), "{timeout}");
        assert!(timeout.contains("512 字节"), "{timeout}");
    }

    #[tokio::test]
    async fn fcc_burst_finds_sps_in_first_unicast_media() {
        use std::net::SocketAddrV4;
        use tokio::net::UdpSocket;

        const PK_REQ_LEN: usize = 40;
        let server = UdpSocket::bind("127.0.0.1:0").await.expect("udp server");
        let server_addr = server.local_addr().expect("server addr");
        let server_port = server_addr.port();
        let mcast = Ipv4Addr::new(239, 76, 253, 151);
        let ts = ts_with_sps(H264_SPS, 0x1B);
        let task = tokio::spawn(async move {
            let mut req = [0u8; 512];
            let (n, client) = server.recv_from(&mut req).await.expect("request");
            assert!(n >= PK_REQ_LEN);
            assert_eq!(req[0] & 0x1F, 2, "FMT 2 request");
            let client_port = u16::from_be_bytes([req[16], req[17]]);
            let mut resp = [0u8; 40];
            resp[0] = 0x83; // FMT 3
            resp[1] = 205; // RTCP RTPFB
            resp[13] = 2; // unicast is coming
            resp[14..16].copy_from_slice(&server_port.to_be_bytes());
            resp[16..18].copy_from_slice(&client_port.to_be_bytes());
            resp[20..24].copy_from_slice(&[127, 0, 0, 1]);
            server.send_to(&resp, client).await.expect("fmt3");
            // RTP/MPEG-TS burst: 12-byte RTP header + the SPS-bearing TS.
            let mut rtp = vec![0x80u8, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
            rtp.extend_from_slice(&ts);
            server.send_to(&rtp, client).await.expect("media");
        });

        let cfg = MulticastProbeCfg {
            timeout: Duration::from_millis(600),
            interface_ip: Ipv4Addr::UNSPECIFIED,
            interface_name: None,
            fcc_server: Some(server_addr),
        };
        let got = probe_fcc_burst(
            mcast,
            9000,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), server_port)),
            &cfg,
            Duration::from_millis(400),
        )
        .await
        .expect("fcc burst sps");
        assert_eq!(
            (got.0.codec, got.0.width, got.0.height),
            ("h264", 1920, 1080)
        );
        assert!(got.1 >= 564, "bytes={}", got.1);
        task.await.expect("mock fcc task");
    }
}

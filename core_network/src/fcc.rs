//! 运营商 FCC（Fast Channel Change，快速换台）——**电信/中兴制式**（FMT 2/3/4/5）。
//!
//! ## 为什么需要它
//!
//! 组播换台的等待时间来自"等下一个 I 帧"（典型 0.5–2 s）。运营商的 FCC 服务在
//! 机顶盒换台时先推一路**单播**流（从最近的 I 帧开始，略快于实时），机顶盒立刻
//! 出画，同时照常 IGMP join 组播；等组播追平到同一位置，FCC 服务器用一条
//! RTCP **同步通知**告诉你"现在切"，此刻切到组播即无感。
//!
//! 湖南电信的 FCC 服务器是 `124.232.149.47:15970`，制式即本模块实现的
//! 电信 FMT 2/3/4/5（华为制式 FMT 5/6/8/9/12 未实现）。
//!
//! ## 线上协议（逐字节，UDP 直发 FCC 服务器；信令与单播媒体**同一个 socket**）
//!
//! 请求 FMT 2（40B）：`[0]=0x82`、`[1]=205`、`[2..4]=htons(9)`、`[8..12]=组播IP`、
//! `[16..18]=本端RTP接收端口`、`[18..20]=组播端口`、`[20..24]=组播IP`。
//! 响应 FMT 3（≥36B）：`[12]=result_code`（非 0 = 回退组播）、`[13]=type`
//! （1=不需要单播直接组播／2=即将下发单播／3=重定向）、`[14..16]`新信令端口、
//! `[16..18]`新媒体端口、`[20..24]`新服务器 IP、`[24..28]`有效期、
//! `[28..32]`速率、`[32..36]`同步后速率。
//! 同步 FMT 4（12B）：**切组播的时刻**。终止 FMT 5（16B）：`[12]=stop位`、
//! `[14..16]=首个组播序号`，切换后必须补发，否则服务器会持续推单播。
//!
//! ## 来源说明
//!
//! 协议事实参照公开实现 rtp2httpd（GPL-2.0）的 `fcc_telecom.c` / `fcc.h` 核对，
//! **代码为本项目自行实现**（未复制其源码）。

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::fd::RawFd;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// RTCP payload type used by every FCC packet (Generic RTP Feedback).
pub const PT_RTPFB: u8 = 205;
/// Telecom FCC request packet length (FMT 2).
pub const PK_LEN_REQ: usize = 40;
/// Telecom FCC termination packet length (FMT 5).
pub const PK_LEN_TERM: usize = 16;

const FMT_REQ: u8 = 2;
const FMT_RESP: u8 = 3;
const FMT_SYNC: u8 = 4;
const FMT_TERM: u8 = 5;

/// Max time to wait for the FMT 3 answer after sending a request.
pub const SIGNALING_TIMEOUT: Duration = Duration::from_millis(80);
/// Max gap without unicast media before giving up on the FCC stream.
pub const MEDIA_TIMEOUT: Duration = Duration::from_millis(1000);
/// Total wait for the first unicast packet after the server accepted. Longer
/// than [`MEDIA_TIMEOUT`] because the burst can take a moment to start when the
/// server had to redirect us to a media node (see [`Session::reprobe`]).
pub const MEDIA_WAIT: Duration = Duration::from_millis(1500);
/// How often to re-poke the media port while waiting for the burst.
pub const REPROBE_INTERVAL: Duration = Duration::from_millis(150);
/// No-media gap that means "the burst is over, switch to multicast".
///
/// The FCC burst is **finite**: the server pushes from an I-frame up to the
/// live edge (~2 s of content) and then stops, expecting the client to move to
/// the multicast feed. The explicit FMT 4 sync notification does not always
/// arrive (field log: state stayed `UnicastActive` until the player gave up
/// after ~2 s, on every channel whose FCC request was accepted, while
/// FCC-refused channels played for 22 s). The reference implementation has the
/// same fallback (`FCC_TIMEOUT_UNICAST_SEC`); the burst packets arrive every
/// fraction of a millisecond, so a gap an order of magnitude smaller than its
/// 1 s is already conclusive and gets the picture back sooner.
pub const BURST_END_GAP: Duration = Duration::from_millis(200);
/// Sample window for the delivery-rate check below.
pub const RATE_SAMPLE: Duration = Duration::from_millis(200);
/// Below this fraction of `speed_after_sync`, the burst has caught up.
pub const RATE_MIN_RATIO: f64 = 0.6;
/// Hard cap on the unicast phase.
///
/// Field log: after the ~2 s burst the server keeps *trickling* (about 3 Mbps
/// against a 9.2 Mbps stream) instead of stopping, so "no media for 200 ms"
/// never becomes true and the session sat until the 15 s sync deadline while the
/// player starved. FCC is a startup accelerator — a couple of seconds of unicast
/// is all it is for; the multicast is live and already joined, so switching after
/// the cap is always safe.
///
/// 2026-12-11 (field feedback): 3 s made the burst→multicast handover land while
/// the player had barely buffered, and the switch showed as a light 花屏 on many
/// channels. The cap only bounds a *healthy* unicast that never publishes its
/// sync notification — a trickling server is still caught by the delivery-rate
/// check ([`RATE_MIN_RATIO`]) long before the cap — so 6 s just keeps the smooth
/// unicast riding a little longer before the rendezvous.
pub const UNICAST_MAX: Duration = Duration::from_secs(12);
/// Minimum healthy unicast dwell before a production hand-over is allowed.
///
/// A finite burst that merely outruns the encoder by a small margin can reach
/// the rendezvous within a second or two and then hand over just as the player
/// has built its first tiny buffer. Keeping a genuinely full-rate unicast in
/// charge for longer gives the decoder time to settle and avoids gambling the
/// picture on a multicast window that was lossy while both feeds competed for
/// the same uplink. A fading/trickling burst still trips the delivery-rate or
/// idle checks above, which open the gate immediately.
pub const UNICAST_SOAK: Duration = Duration::from_secs(8);
/// Max wait for the FMT 4 sync notification before switching anyway.
pub const SYNC_TIMEOUT: Duration = Duration::from_secs(15);
/// Redirects followed before falling back to plain multicast.
pub const MAX_REDIRECTS: u32 = 5;
/// UDP receive buffer for the burst (the unicast phase runs slightly faster
/// than real time, so a small buffer drops the head of the stream).
///
/// 16 MB, the same request the multicast socket makes: the field's preludes run
/// 1.3–3.1 s, and a redirect chain can have a second node pushing into the same
/// socket (the arbiter drops its datagrams, but the *kernel* still queues them
/// first). At 4 MB the socket was the smallest buffer in the path on a 4K
/// channel (~9 MB/s of arrivals).
const RECV_BUFFER_BYTES: usize = 16 << 20;

/// Build the FMT 2 request for `mcast`/`mcast_port`, telling the server which
/// local UDP port will receive the unicast RTP.
pub fn build_request(mcast: Ipv4Addr, mcast_port: u16, client_port: u16) -> [u8; PK_LEN_REQ] {
    let mut pk = [0u8; PK_LEN_REQ];
    pk[0] = 0x80 | FMT_REQ;
    pk[1] = PT_RTPFB;
    pk[2..4].copy_from_slice(&((PK_LEN_REQ / 4 - 1) as u16).to_be_bytes());
    // pk[4..8] sender SSRC = 0
    pk[8..12].copy_from_slice(&mcast.octets()); // media source SSRC = group IP
                                                // pk[12..16] FCI version 0 + reserved
    pk[16..18].copy_from_slice(&client_port.to_be_bytes());
    pk[18..20].copy_from_slice(&mcast_port.to_be_bytes());
    pk[20..24].copy_from_slice(&mcast.octets());
    pk
}

/// Build the FMT 5 termination for `mcast`. `seqn` is the first multicast
/// sequence number after the switch; `0` sets the "force" stop bit (used when
/// the caller cannot observe multicast sequence numbers).
pub fn build_term(mcast: Ipv4Addr, seqn: u16) -> [u8; PK_LEN_TERM] {
    let mut pk = [0u8; PK_LEN_TERM];
    pk[0] = 0x80 | FMT_TERM;
    pk[1] = PT_RTPFB;
    pk[2..4].copy_from_slice(&((PK_LEN_TERM / 4 - 1) as u16).to_be_bytes());
    pk[8..12].copy_from_slice(&mcast.octets());
    pk[12] = if seqn == 0 { 1 } else { 0 };
    pk[14..16].copy_from_slice(&seqn.to_be_bytes());
    pk
}

/// Parsed FMT 3 server response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Response {
    /// 0 = accepted; anything else = the server refused (fall back to multicast).
    pub result: u8,
    /// 1 = join multicast, no unicast needed; 2 = unicast is coming;
    /// 3 = redirect to another FCC server.
    pub kind: u8,
    pub signal_port: u16,
    pub media_port: u16,
    pub server_ip: Option<Ipv4Addr>,
    pub valid_time: u32,
    pub speed_bps: u32,
    pub speed_after_sync_bps: u32,
}

/// One datagram received on the FCC socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packet {
    /// FMT 3 answer to our FMT 2 request.
    Response(Response),
    /// FMT 4: multicast has caught up — switch now.
    Sync,
    /// Anything else (RTCP of another kind, truncated, foreign).
    Ignored,
}

/// Classify a datagram from the FCC socket.
pub fn parse(buf: &[u8]) -> Packet {
    if buf.len() < 12 {
        return Packet::Ignored;
    }
    match buf[0] & 0x1F {
        FMT_RESP if buf[1] == PT_RTPFB && buf.len() >= 36 => {
            let ip = Ipv4Addr::new(buf[20], buf[21], buf[22], buf[23]);
            Packet::Response(Response {
                result: buf[12],
                kind: buf[13],
                signal_port: u16::from_be_bytes([buf[14], buf[15]]),
                media_port: u16::from_be_bytes([buf[16], buf[17]]),
                server_ip: if ip.is_unspecified() { None } else { Some(ip) },
                valid_time: u32::from_be_bytes([buf[24], buf[25], buf[26], buf[27]]),
                speed_bps: u32::from_be_bytes([buf[28], buf[29], buf[30], buf[31]]),
                speed_after_sync_bps: u32::from_be_bytes([buf[32], buf[33], buf[34], buf[35]]),
            })
        }
        FMT_SYNC => Packet::Sync,
        _ => Packet::Ignored,
    }
}

/// How long after media starts we keep comparing sources.
const ARBITER_WINDOW: Duration = Duration::from_millis(150);
/// A locked source that has been silent this long loses the lock.
const ARBITER_STALL: Duration = Duration::from_millis(300);
/// Minimum bytes before "the other source is faster" can win.
const ARBITER_MIN_BYTES: u64 = 64 * 1024;

/// Picks which FCC node's feed reaches the player when a redirect chain left
/// several nodes pushing at once.
///
/// Field log: three nodes answered `accepted` and datagrams alternated between
/// two packetisations on one socket — interleaving them is what no decoder can
/// follow. The first node to deliver wins the **first frame** (FCC is a startup
/// accelerator; waiting for a measurement would delay the picture), then a short
/// arbitration window compares throughput and the clearly faster node takes
/// over; a locked node that falls silent also loses the lock.
#[derive(Debug, Default)]
pub struct SourceArbiter {
    started: Option<Instant>,
    locked: Option<Ipv4Addr>,
    bytes: std::collections::HashMap<Ipv4Addr, u64>,
    last_seen: std::collections::HashMap<Ipv4Addr, Instant>,
    switches: u32,
    dropped: u64,
    /// Distinct nodes that have pushed media (see [`SourceArbiter::accept`]): the
    /// caller acts on the *first* sign of a second one, which is where the
    /// double-push starts costing the uplink.
    nodes: u32,
}

impl SourceArbiter {
    /// Record one media datagram; `true` = forward it to the client.
    pub fn accept(&mut self, ip: Ipv4Addr, bytes: usize, now: Instant) -> bool {
        if !self.bytes.contains_key(&ip) {
            self.nodes = self.nodes.saturating_add(1);
        }
        *self.bytes.entry(ip).or_insert(0) += bytes as u64;
        self.last_seen.insert(ip, now);
        let started = *self.started.get_or_insert(now);

        let Some(current) = self.locked else {
            // First media of the burst: it starts the picture immediately.
            self.locked = Some(ip);
            return true;
        };
        if current == ip {
            return true;
        }

        let current_bytes = *self.bytes.get(&current).unwrap_or(&0);
        let candidate_bytes = *self.bytes.get(&ip).unwrap_or(&0);
        let current_silent_for = now.duration_since(*self.last_seen.get(&current).unwrap_or(&now));
        let stalled = current_silent_for >= ARBITER_STALL;
        // "Clearly faster": at least a third more bytes than the current feed,
        // and enough of them that a single burst of retransmissions cannot win.
        let faster = now.duration_since(started) <= ARBITER_WINDOW
            && candidate_bytes >= ARBITER_MIN_BYTES
            && candidate_bytes * 3 >= current_bytes * 4;

        if stalled || faster {
            self.locked = Some(ip);
            self.switches = self.switches.saturating_add(1);
            true
        } else {
            self.dropped = self.dropped.saturating_add(1);
            false
        }
    }

    /// The source currently feeding the client.
    pub fn locked(&self) -> Option<Ipv4Addr> {
        self.locked
    }

    /// Whether datagrams from `ip` may be forwarded right now.
    pub fn accepts(&self, ip: Ipv4Addr) -> bool {
        self.locked.map(|l| l == ip).unwrap_or(true)
    }

    pub fn switches(&self) -> u32 {
        self.switches
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Every node that has pushed media into this socket. `locked()` names the one
    /// whose feed is forwarded; the others are the redirect chain's losers, still
    /// pushing (and still loading the uplink) until they are told to stop.
    pub fn pushing(&self) -> Vec<Ipv4Addr> {
        self.bytes.keys().copied().collect()
    }

    /// How many distinct nodes have pushed. Cheap enough to read per datagram,
    /// which is what lets the caller stop a loser the moment it appears instead of
    /// on the next sweep.
    pub fn nodes(&self) -> u32 {
        self.nodes
    }

    /// `10.255.168.35=2.10MiB, 10.255.168.38=0.50MiB` — every node that pushed.
    pub fn stats(&self) -> String {
        let mut rows: Vec<(Ipv4Addr, u64)> = self.bytes.iter().map(|(k, v)| (*k, *v)).collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1));
        rows.iter()
            .map(|(ip, bytes)| format!("{}={:.2}MiB", ip, *bytes as f64 / 1048576.0))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// True when the datagram is RTCP control rather than RTP media.
///
/// Mirrors the reference implementation's `is_rtcp_packet`: version 2, payload
/// type in the RTCP range (200–211 — SR/RR/SDES/BYE/APP/RTPFB/PSFB/XR…), and a
/// length field that fits. Checking only `PT != 205` (as this did initially)
/// let every other RTCP type through as "media", and its bytes were then
/// stripped of 12 bytes and spliced into the client's TS.
pub fn is_rtcp(buf: &[u8]) -> bool {
    if buf.len() < 8 || (buf[0] >> 6) & 0x03 != 2 {
        return false;
    }
    let pt = buf[1];
    if !(200..=211).contains(&pt) {
        return false;
    }
    let len_words = u16::from_be_bytes([buf[2], buf[3]]);
    let packet_len = (len_words as usize + 1) * 4;
    packet_len > 0 && packet_len <= buf.len()
}

/// True when the datagram is RTP media (v2 and not RTCP).
pub fn is_rtp_media(buf: &[u8]) -> bool {
    buf.len() >= 12 && (buf[0] & 0xC0) == 0x80 && !is_rtcp(buf)
}

/// One-line description of a datagram for the "first packet" diagnostic.
///
/// Field logs could only say "1771 packets forwarded" while the player kept
/// giving up; this says *what* those packets were (RTP header fields, payload
/// head bytes, TS alignment).
pub fn describe_datagram(buf: &[u8]) -> String {
    if buf.len() < 12 {
        return format!("{}B (shorter than an RTP header)", buf.len());
    }
    let payload = crate::channel::strip_rtp_payload(buf);
    let head: String = payload
        .iter()
        .take(8)
        .map(|b| format!("{:02x}", b))
        .collect();
    format!(
        "{}B rtp=v{} pt={} seq={} ts={} ssrc=0x{:08X} payload={}B head={} ts_ok={} rtcp={}",
        buf.len(),
        (buf[0] >> 6) & 0x03,
        buf[1] & 0x7F,
        u16::from_be_bytes([buf[2], buf[3]]),
        u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
        u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
        payload.len(),
        head,
        crate::channel::looks_like_mpegts(payload),
        is_rtcp(buf)
    )
}

/// FCC session state (mirrors the operator state machine).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Request sent, waiting for FMT 3.
    Requested,
    /// Server accepted, waiting for the first unicast packet.
    UnicastPending,
    /// Unicast media is flowing to the client.
    UnicastActive,
    /// Sync notification seen (or timeout): the multicast feed takes over.
    Multicast,
    /// Server refused / unrecoverable: plain multicast from the start.
    Failed,
}

/// What the caller should do after [`Session::on_datagram`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// RTP media: strip the header and write it to the client.
    ForwardMedia,
    /// Stop the unicast phase, send the termination packet and splice the
    /// multicast feed (success, refusal, or timeout — all end the same way).
    SwitchToMulticast,
    /// The server moved/redirected: re-send the request and restart the
    /// signaling deadline.
    ResendRequest,
    /// Nothing to do.
    Ignore,
}

/// A live FCC conversation with one operator server.
pub struct Session {
    sock: UdpSocket,
    server: SocketAddr,
    mcast: Ipv4Addr,
    mcast_port: u16,
    state: State,
    redirects: u32,
    media_port: u16,
    /// When we last poked the server's media port (see [`Session::reprobe`]).
    last_probe: Option<std::time::Instant>,
    /// Datagrams sent to the server's media port (diagnostics).
    probes: u32,
    /// Stream bitrate the server declared for the phase *after* the sync
    /// (`speed_after_sync_bps` of the accepted response), used to recognise the
    /// end of the burst by a drop in delivery rate.
    speed_after_sync_bps: u32,
    /// Chooses which node's feed reaches the player when several push at once
    /// (field log: three accepts from three nodes, two packetisations mixed on
    /// one socket). Interleaving them is what no decoder can follow.
    arbiter: SourceArbiter,
    /// Number of unicast datagrams forwarded (diagnostics).
    pub unicast_packets: u64,
    /// Payload bytes forwarded from the unicast burst (diagnostics).
    pub unicast_bytes: u64,
}

impl Session {
    /// Open the signaling/media socket (pinned to `iface` when given) and send
    /// the FMT 2 request. The same socket receives both the RTCP answers and
    /// the unicast RTP burst, exactly as the protocol expects.
    pub fn start(
        mcast: Ipv4Addr,
        mcast_port: u16,
        server: SocketAddr,
        iface: Option<&str>,
    ) -> io::Result<Self> {
        let sock = open_socket(iface)?;
        let mut session = Self {
            sock,
            server,
            mcast,
            mcast_port,
            state: State::Requested,
            redirects: 0,
            media_port: 0,
            last_probe: None,
            unicast_packets: 0,
            unicast_bytes: 0,
            probes: 0,
            speed_after_sync_bps: 0,
            arbiter: SourceArbiter::default(),
        };
        session.send_request()?;
        Ok(session)
    }

    /// Local UDP port advertised in the request (the server pushes media here).
    pub fn local_port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    /// fd for `poll(2)`.
    pub fn fd(&self) -> RawFd {
        use std::os::fd::AsRawFd;
        self.sock.as_raw_fd()
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn server(&self) -> SocketAddr {
        self.server
    }

    /// Datagrams sent three times, like the reference implementation: FCC
    /// signaling is a single UDP round trip and must survive a lost packet.
    fn send_reliable(&self, payload: &[u8]) {
        self.send_reliable_to(self.server, payload);
    }

    /// [`Session::send_reliable`] to an explicit endpoint (the redirect chain can
    /// leave several nodes pushing, and the losers have their own addresses).
    fn send_reliable_to(&self, target: SocketAddr, payload: &[u8]) {
        for _ in 0..3 {
            if self.sock.send_to(payload, target).is_err() {
                break;
            }
        }
    }

    fn send_request(&mut self) -> io::Result<()> {
        let port = self.local_port();
        if port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "FCC socket has no local port",
            ));
        }
        let pk = build_request(self.mcast, self.mcast_port, port);
        self.send_reliable(&pk);
        self.state = State::Requested;
        Ok(())
    }

    /// Re-poke the server's media port while waiting for the burst.
    ///
    /// Field log: after a redirect the server answers `accepted` with a media
    /// port and then stays silent long enough for the player to give up, while
    /// the probe itself is a single UDP packet. The probe is therefore sent
    /// three times at the accept and then roughly every
    /// [`REPROBE_INTERVAL`] until media flows.
    pub fn reprobe(&mut self) {
        if self.state != State::UnicastPending || self.media_port == 0 {
            return;
        }
        let now = std::time::Instant::now();
        if let Some(last) = self.last_probe {
            if now.duration_since(last) < REPROBE_INTERVAL {
                return;
            }
        }
        let ip = match self.server.ip() {
            std::net::IpAddr::V4(v4) => v4,
            _ => return,
        };
        let media = SocketAddr::from(SocketAddrV4::new(ip, self.media_port));
        for _ in 0..3 {
            let _ = self.sock.send_to(&[], media);
        }
        self.probes = self.probes.saturating_add(3);
        self.last_probe = Some(now);
    }

    /// Number of probes sent to the server's media port (diagnostics).
    pub fn probes(&self) -> u32 {
        self.probes
    }

    /// Read one datagram together with its source (the socket is non-blocking).
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.sock.recv_from(buf)
    }

    /// Offer one media datagram to the source arbiter; `true` = forward it.
    pub fn accept_media(&mut self, ip: Ipv4Addr, bytes: usize) -> bool {
        self.arbiter.accept(ip, bytes, std::time::Instant::now())
    }

    /// Whether datagrams from `ip` may be forwarded right now.
    pub fn accepts_media_from(&self, ip: Ipv4Addr) -> bool {
        self.arbiter.accepts(ip)
    }

    /// The source currently feeding the client (diagnostics).
    pub fn media_source(&self) -> Option<Ipv4Addr> {
        self.arbiter.locked()
    }

    /// Stream bitrate the server declared for after the sync (diagnostics).
    pub fn speed_after_sync(&self) -> u32 {
        self.speed_after_sync_bps
    }

    /// How many times the feed switched to another node (diagnostics).
    pub fn source_switches(&self) -> u32 {
        self.arbiter.switches()
    }

    /// Bytes seen per pushing node (diagnostics).
    pub fn source_stats(&self) -> String {
        self.arbiter.stats()
    }

    /// Read one datagram (the socket is non-blocking) without its source.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.sock.recv(buf)
    }

    /// Feed one datagram to the state machine.
    pub fn on_datagram(&mut self, buf: &[u8]) -> Action {
        if is_rtp_media(buf) {
            if self.state != State::Multicast && self.state != State::Failed {
                self.state = State::UnicastActive;
                self.unicast_packets = self.unicast_packets.saturating_add(1);
                self.unicast_bytes = self.unicast_bytes.saturating_add(buf.len() as u64);
            }
            return Action::ForwardMedia;
        }
        match parse(buf) {
            Packet::Sync => {
                self.state = State::Multicast;
                info!(
                    "FCC sync notification {}:{} — multicast caught up, switching ({} unicast packets)",
                    self.mcast, self.mcast_port, self.unicast_packets
                );
                Action::SwitchToMulticast
            }
            Packet::Response(r) => self.on_response(r),
            Packet::Ignored => Action::Ignore,
        }
    }

    fn on_response(&mut self, r: Response) -> Action {
        if r.result != 0 {
            // The operator's FCC server answers with a result code when it will
            // not serve this channel (not FCC-enabled, unknown group, capacity).
            // Log it: "state Failed" alone is undiagnosable from the outside.
            self.state = State::Failed;
            warn!(
                "FCC {}:{} refused by {} — result={} type={} (falling back to multicast)",
                self.mcast, self.mcast_port, self.server, r.result, r.kind
            );
            return Action::SwitchToMulticast;
        }

        let current_ip = match self.server.ip() {
            std::net::IpAddr::V4(v4) => v4,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        let target_ip = r.server_ip.unwrap_or(current_ip);
        let target_port = if r.signal_port != 0 {
            r.signal_port
        } else {
            self.server.port()
        };

        // A server that "redirects" to where we already are is a loop: ignore it
        // instead of spending the whole redirect budget on it.
        if r.kind == 3
            && self.redirects > 0
            && target_ip == current_ip
            && target_port == self.server.port()
        {
            return Action::Ignore;
        }

        // Endpoint updates. A changed port is **not** a reason to re-send the
        // request: the reference implementation pokes the new endpoint with a
        // zero-length datagram and keeps waiting for media. Re-sending made the
        // server answer again (the same response, with the same new port), which
        // moved the endpoint again — an endless ping-pong in which the unicast
        // stream never started. Field log: three redirects, then "accepted" four
        // times across two servers, zero media packets, and the player gave up.
        let mut signal_moved = false;
        let mut media_moved = false;
        if target_ip != current_ip {
            self.server = SocketAddr::from(SocketAddrV4::new(target_ip, self.server.port()));
            signal_moved = true;
            media_moved = true;
        }
        if r.signal_port != 0 && r.signal_port != self.server.port() {
            self.server.set_port(r.signal_port);
            signal_moved = true;
        }
        if r.media_port != 0 && r.media_port != self.media_port {
            self.media_port = r.media_port;
            media_moved = true;
        }

        match r.kind {
            // No unicast needed: join multicast right away.
            1 => {
                self.state = State::Multicast;
                info!(
                    "FCC {}:{} server says no unicast needed (type=1), using multicast",
                    self.mcast, self.mcast_port
                );
                Action::SwitchToMulticast
            }
            // Unicast is coming: poke the endpoints and wait for media. The
            // media port is where the RTP burst arrives; a zero-length datagram
            // there is what makes some servers start pushing.
            2 => {
                if media_moved {
                    let media = SocketAddr::from(SocketAddrV4::new(target_ip, self.media_port));
                    // Three copies, like every other FCC datagram: the probe is
                    // what makes the server start pushing, and it is a single
                    // UDP packet on a link that just lost nothing.
                    for _ in 0..3 {
                        let _ = self.sock.send_to(&[], media);
                    }
                    self.probes = self.probes.saturating_add(3);
                    self.last_probe = Some(std::time::Instant::now());
                }
                if signal_moved {
                    for _ in 0..3 {
                        let _ = self.sock.send_to(&[], self.server);
                    }
                }
                info!(
                    "FCC {}:{} accepted by {} (type=2, local {} → server media {}, valid={}s, \
                     {} bps → {} bps after sync){}",
                    self.mcast,
                    self.mcast_port,
                    self.server,
                    self.local_port(),
                    self.media_port,
                    r.valid_time,
                    r.speed_bps,
                    r.speed_after_sync_bps,
                    if media_moved {
                        ", media port probed"
                    } else {
                        ""
                    }
                );
                if self.state != State::UnicastActive {
                    self.state = State::UnicastPending;
                }
                if r.speed_after_sync_bps > 0 {
                    self.speed_after_sync_bps = r.speed_after_sync_bps;
                }
                Action::Ignore
            }
            // Redirect to another FCC server: this one *is* worth re-asking, at
            // the new address.
            3 => {
                self.redirects += 1;
                if self.redirects > MAX_REDIRECTS {
                    self.state = State::Failed;
                    warn!(
                        "FCC {}:{} too many redirects ({}), using multicast",
                        self.mcast, self.mcast_port, self.redirects
                    );
                    Action::SwitchToMulticast
                } else {
                    info!(
                        "FCC {}:{} redirected to {} (redirect #{})",
                        self.mcast, self.mcast_port, self.server, self.redirects
                    );
                    Action::ResendRequest
                }
            }
            // Unknown action: plain multicast is always a safe answer.
            other => {
                self.state = State::Failed;
                warn!(
                    "FCC {}:{} unsupported response type={} (result={}), using multicast",
                    self.mcast, self.mcast_port, other, r.result
                );
                Action::SwitchToMulticast
            }
        }
    }

    /// Re-send the request after a redirect / endpoint change.
    pub fn resend_request(&mut self) -> io::Result<()> {
        self.send_request()
    }

    /// Whether a termination packet is owed: the server started serving us and
    /// keeps pushing until it is told to stop.
    pub fn should_terminate(&self) -> bool {
        matches!(
            self.state,
            State::Multicast | State::UnicastActive | State::UnicastPending
        )
    }

    /// FMT 5 termination. `seqn` = first multicast sequence number after the
    /// switch, or 0 to set the "force" stop bit when it is not observable.
    pub fn send_term(&self, seqn: u16) {
        self.send_reliable(&build_term(self.mcast, seqn));
    }

    /// Every node pushing media into this session (see [`SourceArbiter::pushing`]).
    pub fn pushing_nodes(&self) -> Vec<Ipv4Addr> {
        self.arbiter.pushing()
    }

    /// How many distinct nodes have pushed (see [`SourceArbiter::nodes`]).
    pub fn pushing_nodes_count(&self) -> u32 {
        self.arbiter.nodes()
    }

    /// Tell a node that pushed but did **not** win the arbitration to stop.
    ///
    /// A redirect chain can leave two (or three) operator nodes streaming at once,
    /// and they share the same uplink: 2 × 53 Mbps of burst plus the multicast is
    /// ~146 Mbps on a ~100 Mbps IPTV line, which drops packets in **both** streams
    /// (field 2026-10-04: 21% burst loss *and* 22% multicast loss in the same
    /// second on a 4K channel, while the same two-node chain on a 26 Mbps channel
    /// lost nothing at all). The engine drops a loser's datagrams in software, but
    /// that does not stop them from arriving — this is the same FMT 5 termination
    /// it already sends at the hand-off, addressed to the losing node. `seqn` 0
    /// sets the protocol's "force" stop bit, which is what an unwanted feed needs.
    pub fn send_stop_to(&self, target: SocketAddr, seqn: u16) {
        self.send_reliable_to(target, &build_term(self.mcast, seqn));
    }
}

/// Open the FCC UDP socket, pinned to `iface` when given.
fn open_socket(iface: Option<&str>) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    use std::os::fd::AsRawFd;

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_nonblocking(true)?;
    // The burst is faster than real time; a default-sized receive buffer drops
    // its head. `socket2`'s setter is the **plain** option, so the kernel clamps
    // it to `net.core.rmem_max` (measured on the field device: a 4 MB request
    // became 0.34 MB ≈ 290 ms of a 9.4 Mbps burst, i.e. loss whenever the burst
    // arrives in a clump). Go through the engine's helper so `SO_RCVBUFFORCE` is
    // tried first (it needs CAP_NET_ADMIN, which we have as root) and the
    // granted size is logged instead of silently ignored.
    match crate::iface::set_socket_buffer(
        socket.as_raw_fd(),
        crate::iface::BufferKind::Recv,
        RECV_BUFFER_BYTES as u32,
    ) {
        Ok((got, forced)) => crate::iface::log_socket_buffer(
            "FCC burst socket",
            crate::iface::BufferKind::Recv,
            RECV_BUFFER_BYTES as u32,
            got,
            forced,
        ),
        Err(e) => tracing::warn!("FCC burst socket recv buffer failed: {}", e),
    }

    let wildcard = SocketAddr::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
    match iface.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => match crate::iface::pin_socket(&socket, name)? {
            // SO_BINDTODEVICE pins the device but leaves the address unbound.
            crate::iface::Pin::Device => socket.bind(&wildcard.into())?,
            // The fallback already bound the interface's own IPv4:0.
            crate::iface::Pin::Address => {}
        },
        None => socket.bind(&wildcard.into())?,
    }
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MCAST: Ipv4Addr = Ipv4Addr::new(239, 76, 253, 150);

    #[test]
    fn request_matches_the_telecom_layout() {
        let pk = build_request(MCAST, 9000, 51000);
        assert_eq!(pk.len(), PK_LEN_REQ);
        assert_eq!(pk[0], 0x82); // V=2, FMT=2
        assert_eq!(pk[1], PT_RTPFB);
        assert_eq!(u16::from_be_bytes([pk[2], pk[3]]), 9); // 40/4-1
        assert_eq!(&pk[4..8], &[0, 0, 0, 0]); // sender SSRC
        assert_eq!(&pk[8..12], &MCAST.octets()); // media source SSRC
        assert_eq!(&pk[12..16], &[0, 0, 0, 0]); // FCI version + reserved
        assert_eq!(u16::from_be_bytes([pk[16], pk[17]]), 51000); // client port
        assert_eq!(u16::from_be_bytes([pk[18], pk[19]]), 9000); // group port
        assert_eq!(&pk[20..24], &MCAST.octets()); // group IP
        assert!(pk[24..].iter().all(|b| *b == 0));
    }

    #[test]
    fn termination_matches_the_telecom_layout() {
        let pk = build_term(MCAST, 4321);
        assert_eq!(pk.len(), PK_LEN_TERM);
        assert_eq!(pk[0], 0x85); // V=2, FMT=5
        assert_eq!(pk[1], PT_RTPFB);
        assert_eq!(u16::from_be_bytes([pk[2], pk[3]]), 3); // 16/4-1
        assert_eq!(&pk[8..12], &MCAST.octets());
        assert_eq!(pk[12], 0); // normal stop
        assert_eq!(u16::from_be_bytes([pk[14], pk[15]]), 4321);

        // seqn 0 means "we cannot name the multicast sequence" → force bit.
        let forced = build_term(MCAST, 0);
        assert_eq!(forced[12], 1);
        assert_eq!(u16::from_be_bytes([forced[14], forced[15]]), 0);
    }

    #[test]
    fn parses_a_server_response() {
        let mut buf = [0u8; 40];
        buf[0] = 0x80 | FMT_RESP;
        buf[1] = PT_RTPFB;
        buf[12] = 0; // accepted
        buf[13] = 2; // unicast will start
        buf[14..16].copy_from_slice(&15970u16.to_be_bytes());
        buf[16..18].copy_from_slice(&16000u16.to_be_bytes());
        buf[20..24].copy_from_slice(&Ipv4Addr::new(124, 232, 149, 47).octets());
        buf[28..32].copy_from_slice(&8_000_000u32.to_be_bytes());
        buf[32..36].copy_from_slice(&4_000_000u32.to_be_bytes());

        match parse(&buf) {
            Packet::Response(r) => {
                assert_eq!(r.result, 0);
                assert_eq!(r.kind, 2);
                assert_eq!(r.signal_port, 15970);
                assert_eq!(r.media_port, 16000);
                assert_eq!(r.server_ip, Some(Ipv4Addr::new(124, 232, 149, 47)));
                assert_eq!(r.speed_bps, 8_000_000);
                assert_eq!(r.speed_after_sync_bps, 4_000_000);
            }
            other => panic!("expected a response, got {other:?}"),
        }
    }

    #[test]
    fn zero_server_ip_is_reported_as_absent() {
        let mut buf = [0u8; 36];
        buf[0] = 0x80 | FMT_RESP;
        buf[1] = PT_RTPFB;
        buf[13] = 1;
        match parse(&buf) {
            Packet::Response(r) => assert_eq!(r.server_ip, None),
            other => panic!("expected a response, got {other:?}"),
        }
    }

    #[test]
    fn short_or_foreign_datagrams_are_ignored() {
        assert_eq!(parse(&[]), Packet::Ignored);
        assert_eq!(parse(&[0x84]), Packet::Ignored);
        // FMT 3 but truncated below the FCI layout.
        assert_eq!(parse(&[0x83, PT_RTPFB, 0, 0]), Packet::Ignored);
        // FMT 4 only needs the RTCP header.
        assert_eq!(
            parse(&[0x84, PT_RTPFB, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Packet::Sync
        );
    }

    #[test]
    fn the_fastest_pushing_node_wins_the_feed() {
        let a = Ipv4Addr::new(10, 255, 168, 35);
        let b = Ipv4Addr::new(10, 255, 168, 38);
        let t0 = std::time::Instant::now();
        let mut arb = SourceArbiter::default();

        // The first node to deliver starts the picture, even before any
        // measurement exists (FCC is a startup accelerator).
        assert!(arb.accept(a, 408, t0));
        assert_eq!(arb.locked(), Some(a));
        // A second node's feed is dropped while the first is healthy.
        assert!(!arb.accept(b, 408, t0 + Duration::from_millis(10)));
        assert_eq!(arb.dropped(), 1);

        // Inside the window a clearly faster node (a third more bytes, and
        // enough of them) takes over.
        for i in 0..200u64 {
            let _ = arb.accept(a, 408, t0 + Duration::from_millis(20 + i));
            let _ = arb.accept(b, 1400, t0 + Duration::from_millis(20 + i));
        }
        assert_eq!(arb.locked(), Some(b));
        assert!(arb.switches() >= 1);
        assert!(arb.stats().contains("10.255.168.38"));
    }

    #[test]
    fn a_silent_source_loses_the_lock() {
        let a = Ipv4Addr::new(10, 0, 0, 1);
        let b = Ipv4Addr::new(10, 0, 0, 2);
        let t0 = std::time::Instant::now();
        let mut arb = SourceArbiter::default();
        assert!(arb.accept(a, 1400, t0));
        // `a` goes quiet. Before the stall window closes a slower `b` cannot
        // take over: the current feed is merely idle, not gone.
        assert!(!arb.accept(b, 408, t0 + Duration::from_millis(200)));
        assert_eq!(arb.locked(), Some(a));
        // Once `a` has been silent past the stall window, something beats
        // nothing: `b` takes over even though it is slower.
        assert!(arb.accept(b, 408, t0 + Duration::from_millis(400)));
        assert_eq!(arb.locked(), Some(b));
        // The silent source is not let back in afterwards.
        assert!(!arb.accept(a, 1400, t0 + Duration::from_millis(410)));
    }

    #[test]
    fn rtp_media_is_distinguished_from_rtcp() {
        let rtp = [0x80, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0x47];
        assert!(is_rtp_media(&rtp));
        let rtcp = [0x84, PT_RTPFB, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(!is_rtp_media(&rtcp));
        assert!(!is_rtp_media(&[0x47; 20])); // bare TS is not RTP
    }

    #[test]
    fn every_rtcp_type_is_control_not_media() {
        // Regression: only PT 205 used to be recognised, so an RTCP SR/RR/XR
        // (PT 200/201/207…) was treated as media, had 12 bytes chopped off and
        // was spliced into the client's TS stream.
        for pt in 200u8..=211 {
            let mut rtcp = [0u8; 32];
            rtcp[0] = 0x80; // version 2
            rtcp[1] = pt;
            rtcp[2..4].copy_from_slice(&7u16.to_be_bytes()); // (7+1)*4 = 32 bytes
            assert!(is_rtcp(&rtcp), "PT {pt} must be RTCP");
            assert!(!is_rtp_media(&rtcp), "PT {pt} must not be media");
        }
        // An RTP payload type (e.g. 33 = MPEG-TS) is media.
        let media = [0x80u8, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
        assert!(!is_rtcp(&media));
        assert!(is_rtp_media(&media));
        // A length field that overflows the datagram is not accepted as RTCP.
        let bad = [0x80u8, 200, 0xFF, 0xFF, 0, 0, 0, 0];
        assert!(!is_rtcp(&bad));
    }

    #[test]
    fn the_first_datagram_description_names_the_fields() {
        let mut dg = vec![
            0x80u8, 33, 0x04, 0xD2, 0, 0, 0x64, 0, 0xEF, 0x4C, 0xFD, 0x96,
        ];
        dg.extend(std::iter::repeat(0x47).take(188)); // one TS packet
        let text = describe_datagram(&dg);
        assert!(text.contains("pt=33"), "{text}");
        assert!(text.contains("seq=1234"), "{text}");
        assert!(text.contains("ssrc=0xEF4CFD96"), "{text}");
        assert!(text.contains("head=4747"), "{text}");
        assert!(text.contains("ts_ok=true"), "{text}");
    }

    #[test]
    fn state_machine_switches_on_sync_and_on_refusal() {
        let mut s = Session {
            sock: UdpSocket::bind(("127.0.0.1", 0)).expect("udp socket"),
            server: SocketAddr::from((Ipv4Addr::new(124, 232, 149, 47), 15970)),
            mcast: MCAST,
            mcast_port: 9000,
            state: State::Requested,
            redirects: 0,
            media_port: 0,
            unicast_packets: 0,
            unicast_bytes: 0,
            last_probe: None,
            probes: 0,
            speed_after_sync_bps: 0,
            arbiter: SourceArbiter::default(),
        };
        s.sock.set_nonblocking(true).ok();

        // Accepted → wait for unicast.
        let mut ok = [0u8; 40];
        ok[0] = 0x80 | FMT_RESP;
        ok[1] = PT_RTPFB;
        ok[13] = 2;
        assert_eq!(s.on_datagram(&ok), Action::Ignore);
        assert_eq!(s.state(), State::UnicastPending);

        // First media packet flips to UNICAST_ACTIVE and is forwarded.
        let rtp = [0x80, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0x47];
        assert_eq!(s.on_datagram(&rtp), Action::ForwardMedia);
        assert_eq!(s.state(), State::UnicastActive);
        assert_eq!(s.unicast_packets, 1);

        // Sync notification ends the unicast phase.
        let sync = [0x84, PT_RTPFB, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(s.on_datagram(&sync), Action::SwitchToMulticast);
        assert_eq!(s.state(), State::Multicast);

        // A refusal also ends it (fallback to plain multicast).
        let mut bad = [0u8; 40];
        bad[0] = 0x80 | FMT_RESP;
        bad[1] = PT_RTPFB;
        bad[12] = 7; // "channel not served here"
        bad[13] = 2;
        let mut s2 = Session {
            sock: UdpSocket::bind(("127.0.0.1", 0)).expect("udp socket"),
            server: s.server,
            mcast: MCAST,
            mcast_port: 9000,
            state: State::Requested,
            redirects: 0,
            media_port: 0,
            unicast_packets: 0,
            unicast_bytes: 0,
            last_probe: None,
            probes: 0,
            speed_after_sync_bps: 0,
            arbiter: SourceArbiter::default(),
        };
        assert_eq!(s2.on_datagram(&bad), Action::SwitchToMulticast);
        assert_eq!(s2.state(), State::Failed);
    }

    #[test]
    fn an_endpoint_change_is_probed_not_re_asked() {
        // Regression (field log): every endpoint move used to re-send the FMT 2
        // request, the server answered with the same new port again, and the
        // ping-pong never let the unicast stream start — "accepted" four times,
        // zero media packets, player gave up. A move must stay quiet.
        let mut s = Session {
            sock: UdpSocket::bind(("127.0.0.1", 0)).expect("udp socket"),
            server: SocketAddr::from((Ipv4Addr::new(124, 232, 149, 47), 15970)),
            mcast: MCAST,
            mcast_port: 9000,
            state: State::Requested,
            redirects: 0,
            media_port: 0,
            unicast_packets: 0,
            unicast_bytes: 0,
            last_probe: None,
            probes: 0,
            speed_after_sync_bps: 0,
            arbiter: SourceArbiter::default(),
        };
        s.sock.set_nonblocking(true).ok();

        let mut ok = [0u8; 40];
        ok[0] = 0x80 | FMT_RESP;
        ok[1] = PT_RTPFB;
        ok[13] = 2; // unicast is coming
        ok[14..16].copy_from_slice(&47769u16.to_be_bytes()); // new signal port
        ok[16..18].copy_from_slice(&16000u16.to_be_bytes()); // media port

        assert_eq!(s.on_datagram(&ok), Action::Ignore);
        assert_eq!(s.state(), State::UnicastPending);
        assert_eq!(s.server().port(), 47769);
        // Same answer again (the server repeats it): still nothing to send.
        assert_eq!(s.on_datagram(&ok), Action::Ignore);
        assert_eq!(s.server().port(), 47769);
    }

    #[test]
    fn a_redirect_to_the_current_server_is_ignored() {
        let mut s = Session {
            sock: UdpSocket::bind(("127.0.0.1", 0)).expect("udp socket"),
            server: SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 15970)),
            mcast: MCAST,
            mcast_port: 9000,
            state: State::Requested,
            redirects: 1, // we already followed one
            media_port: 0,
            unicast_packets: 0,
            unicast_bytes: 0,
            last_probe: None,
            probes: 0,
            speed_after_sync_bps: 0,
            arbiter: SourceArbiter::default(),
        };
        s.sock.set_nonblocking(true).ok();
        let mut self_redirect = [0u8; 40];
        self_redirect[0] = 0x80 | FMT_RESP;
        self_redirect[1] = PT_RTPFB;
        self_redirect[13] = 3;
        self_redirect[20..24].copy_from_slice(&Ipv4Addr::new(10, 0, 0, 1).octets()); // same server
        assert_eq!(s.on_datagram(&self_redirect), Action::Ignore);
        assert_eq!(s.redirects, 1); // budget untouched
    }

    #[test]
    fn redirects_are_followed_then_given_up() {
        let mut s = Session {
            sock: UdpSocket::bind(("127.0.0.1", 0)).expect("udp socket"),
            server: SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), 15970)),
            mcast: MCAST,
            mcast_port: 9000,
            state: State::Requested,
            redirects: 0,
            media_port: 0,
            unicast_packets: 0,
            unicast_bytes: 0,
            last_probe: None,
            probes: 0,
            speed_after_sync_bps: 0,
            arbiter: SourceArbiter::default(),
        };
        s.sock.set_nonblocking(true).ok();
        let mut redirect = [0u8; 40];
        redirect[0] = 0x80 | FMT_RESP;
        redirect[1] = PT_RTPFB;
        redirect[13] = 3;

        // A load balancer bouncing us to a new server each time: follow it.
        for i in 0..MAX_REDIRECTS {
            redirect[20..24].copy_from_slice(&Ipv4Addr::new(10, 0, 0, 2 + i as u8).octets());
            redirect[14..16].copy_from_slice(&(15970 + i as u16).to_be_bytes());
            assert_eq!(
                s.on_datagram(&redirect),
                Action::ResendRequest,
                "redirect #{}",
                i + 1
            );
        }
        // One too many: fall back to multicast instead of looping forever.
        redirect[20..24].copy_from_slice(&Ipv4Addr::new(10, 0, 0, 99).octets());
        redirect[14..16].copy_from_slice(&16000u16.to_be_bytes());
        assert_eq!(s.on_datagram(&redirect), Action::SwitchToMulticast);
        assert_eq!(s.state(), State::Failed);
    }
}

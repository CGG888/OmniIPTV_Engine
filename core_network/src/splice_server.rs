//! Front HTTP server with Linux splice() zero-copy streaming.
//!
//! This is the **single public-facing TCP listener**. It reads each HTTP
//! request's first line and forks:
//!
//! ```text
//! client
//!   |
//!   v
//! front server (public port from config [server])
//!   |-- GET /rtp/<mcast-ip:port> -> join multicast, then per-stream:
//!   |      raw TS     -> splice() UDP->pipe->TCP (kernel zero-copy)
//!   |      TS-over-RTP -> userspace RTP header strip + write (rtp2httpd
//!   |                     style; splice cannot strip headers in-kernel)
//!   +-- everything else -> byte tunnel to the internal axum API
//!                          server bound on 127.0.0.1:<random port>
//! ```
//!
//! axum therefore never listens on the public port; the front server does.
//! One public port, one process - the same shape as rtp2httpd/udpxy.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::channel::{ChannelCfg, ChannelKey, ChannelRegistry};
use crate::policy::{Admission, SourceAddr, SourcePolicy};

/// Configuration handed to the front server at startup.
#[derive(Debug, Clone)]
pub struct FrontServerConfig {
    /// Public bind address (config `[server] bind_address:port`).
    pub public_addr: SocketAddr,
    /// Internal axum API server (127.0.0.1:<ephemeral>).
    pub backend_addr: SocketAddr,
    /// Multicast receive interface name (e.g. "eth2"); None = default route.
    pub multicast_interface: Option<String>,
    /// UDP receive buffer size in bytes.
    pub recv_buffer_size: u32,
    /// Multicast TTL.
    pub multicast_ttl: u32,
    /// Drain window: how long to keep a channel after its last viewer leaves.
    pub igmp_leave_delay_ms: u64,
    /// Max concurrent multicast channels (each holds a UDP fd + rx thread).
    pub max_channels: usize,
    /// Max concurrent client subscriptions (each holds TCP fd + 2 pipe fds).
    pub max_subscriptions: usize,
}

/// Start the front server on a background thread. Blocks forever on accept.
///
/// Returns the accept-loop handle plus the shared [`ChannelRegistry`] so the
/// web API layer can expose live channel/subscription diagnostics.
/// `policy` enforces one-active-source-per-channel admission on every
/// `/rtp/` join (backup-source requests are redirected to the active source).
pub fn start_front_server(
    cfg: FrontServerConfig,
    policy: Arc<SourcePolicy>,
) -> io::Result<(thread::JoinHandle<()>, Arc<ChannelRegistry>)> {
    let channel_cfg = ChannelCfg {
        multicast_interface: cfg.multicast_interface.clone(),
        recv_buffer_size: cfg.recv_buffer_size,
        multicast_ttl: cfg.multicast_ttl,
        leave_delay: Duration::from_millis(cfg.igmp_leave_delay_ms),
        // Tunables exposed on the front-server config; default to conservative
        // values that fit an OpenWrt box with a 1024-fd ulimit.
        max_channels: cfg.max_channels,
        max_subscriptions: cfg.max_subscriptions,
    };
    let registry: Arc<ChannelRegistry> = Arc::new(ChannelRegistry::new(channel_cfg));
    let registry_handle = Arc::clone(&registry);

    let listener = TcpListener::bind(cfg.public_addr)?;
    info!(
        "Front server listening on {} (backend: {}, multicast iface: {:?})",
        cfg.public_addr, cfg.backend_addr, cfg.multicast_interface
    );

    let handle = thread::spawn(move || {
        let mut backoff = Duration::from_millis(5);
        for client in listener.incoming() {
            match client {
                Ok(stream) => {
                    backoff = Duration::from_millis(5); // reset on success
                    // One thread per client -matches rtp2httpd; blocking IO.
                    let backend = cfg.backend_addr;
                    let miface = cfg.multicast_interface.clone();
                    let registry = Arc::clone(&registry);
                    let policy = Arc::clone(&policy);
                    let _ = thread::spawn(move || {
                        if let Err(e) =
                            handle_client(stream, backend, miface, registry, policy)
                        {
                            // ConnectionReset/BrokenPipe are normal client disconnects.
                            if e.kind() != io::ErrorKind::ConnectionReset
                                && e.kind() != io::ErrorKind::BrokenPipe
                                && e.kind() != io::ErrorKind::UnexpectedEof
                            {
                                warn!("Client error: {}", e);
                            }
                        }
                    });
                }
                Err(e) => {
                    // EMFILE/ENFILE (fd exhaustion) or transient accept errors:
                    // back off instead of hammering the log. Under a channel
                    // scan storm this previously produced hundreds of
                    // thousands of WARN lines and starved the process.
                    warn!("Accept error: {}", e);
                    thread::sleep(backoff);
                    if backoff < Duration::from_millis(500) {
                        backoff *= 2;
                    }
                }
            }
        }
    });

    Ok((handle, registry_handle))
}

/// HTTP/1.1 request head captured from the client: the request line plus all
/// headers through the terminating blank line (`\r\n\r\n`). The complete head
/// is needed so tunneled requests can be rewritten (X-Omni-Peer injection and
/// deterministic Connection: close) without colliding with the client's own
/// headers. Bytes read past the blank line (an over-read into a request body)
/// stay in the buffer and are preserved in order when the head is replayed.
fn read_request_head(client: &mut TcpStream) -> io::Result<Vec<u8>> {
    // Slow clients must not pin a thread forever.
    client.set_read_timeout(Some(Duration::from_secs(10)))?;

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        let n = client.read(&mut chunk)?;
        if n == 0 {
            if buf.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty request"));
            }
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        // Cap the head at 16 KiB; stop once the header block is complete.
        if buf.len() >= 16 * 1024 || buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    client.set_read_timeout(None)?;
    Ok(buf)
}

/// First line of an HTTP request, e.g. "GET /rtp/239.1.1.1:5146 HTTP/1.1".
fn request_line(head: &[u8]) -> String {
    let end = head
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head.len());
    String::from_utf8_lossy(&head[..end]).into_owned()
}

/// Reduce an HTTP request target to its origin-form path. HTTP proxies (and
/// some browser/extension stacks behind them) send absolute-form request lines
/// — "GET http://host:port/rtp/239.1.1.1:5146 HTTP/1.1" — instead of a bare
/// path. Normalize first so `/rtp/<ip:port>` is still recognized here and is
/// never tunneled to the axum backend (which has no /rtp route and answers 404).
fn origin_form_path(target: &str) -> &str {
    let rest = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"));
    match rest {
        Some(after_scheme) => match after_scheme.find('/') {
            Some(i) => &after_scheme[i..],
            None => "/",
        },
        None => target,
    }
}

/// Handle one accepted client connection.
fn handle_client(
    mut client: TcpStream,
    backend: SocketAddr,
    miface: Option<String>,
    registry: Arc<ChannelRegistry>,
    policy: Arc<SourcePolicy>,
) -> io::Result<()> {
    let _ = client.set_nodelay(true);

    // --- 1. Read the HTTP request head and decide the route -----------------
    let head = match read_request_head(&mut client) {
        Ok(h) => h,
        // Idle client (no request within read timeout) or early EOF: close quietly.
        Err(e)
            if e.kind() == io::ErrorKind::UnexpectedEof
                || e.kind() == io::ErrorKind::WouldBlock
                || e.kind() == io::ErrorKind::TimedOut =>
        {
            return Ok(())
        }
        Err(e) => return Err(e),
    };
    let line = request_line(&head);

    // --- 2. /rtp/<ip:port> (and the /live/<ip:port> alias) -> shared stream --
    // Accept the stream marker wherever it appears in the (normalized) request
    // target. Browsers always send origin-form, but some proxies/extension
    // stacks rewrite the request line (absolute-form or extra prefixes);
    // classification must never fall through to axum, which has no /rtp route
    // and answers 404 — that is what the console player observed. /live/ is an
    // identical alias used by the console to sidestep browser rules that block
    // URLs containing "/rtp/"; both register the same ChannelRegistry view.
    let stream_markers: [&str; 2] = ["/rtp/", "/live/"];
    let target = origin_form_path(line.split_whitespace().nth(1).unwrap_or(""));

    // Per-request routing debug (level-filtered so INFO stays clean — the old
    // INFO lines fired on every request during the MSE 404 diagnosis).
    debug!(path = %target, raw = %line, "incoming request");
    let hit = stream_markers
        .iter()
        .filter_map(|m| target.find(*m).map(|i| (i, m.len())))
        .min_by_key(|(i, _)| *i);
    if let Some((i, len)) = hit {
        let addr_path = &target[i + len..];

        // Strip query string (?fcc=... or ?rtp=1) and trailing garbage.
        let addr_path = addr_path.split('?').next().unwrap_or(addr_path);

        // HEAD requests are channel-list probes: return a static metadata
        // response WITHOUT joining the multicast group or creating a
        // subscription (probe storms must never pull real streams).
        let method = line.split_whitespace().next().unwrap_or("GET");
        if method.eq_ignore_ascii_case("HEAD") {
            info!("rtp HEAD probe {} (static metadata, no join)", addr_path);
            let _ = client.write_all(
                b"HTTP/1.1 200 OK\r\n\
                  Content-Type: video/mp2t\r\n\
                  Cache-Control: no-cache\r\n\
                  Content-Length: 0\r\n\
                  Connection: close\r\n\r\n",
            );
            return Ok(());
        }

        return handle_rtp_subscribe(client, addr_path, miface, registry, policy);
    }

    // --- 3. Everything else ->tunnel to the internal axum backend -----------
    // Any stream-looking request that still did not classify would be answered
    // 404 by axum — log it so exotic request shapes stay visible.
    if stream_markers
        .iter()
        .any(|m| target.to_ascii_lowercase().contains(*m))
    {
        warn!("unclassified /rtp-looking request line: {}", line);
    }
    let peer = client
        .peer_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)))
        .to_string();
    // A WebSocket upgrade must survive the 101 handshake, so it is relayed
    // without forcing Connection: close (detected from the request target or
    // the Upgrade header — the full head is available now).
    let ws_upgrade = target == "/ws" || contains_ignore_case(&head, b"upgrade: websocket");
    // Every other tunneled request is told to close: rewritten_head drops the
    // client's own Connection header and injects a single "Connection: close",
    // so the backend reliably closes each relayed connection after its response.
    // The browser then opens a fresh connection per request and each request's
    // first (only) line is re-classified here — /rtp//live/ stream requests can
    // no longer slip past the front server into axum, where no ChannelRegistry
    // entry (and thus no /status row with the real client address) would exist.
    debug!(path = %target, ws_upgrade = %ws_upgrade, "tunneling request to backend");
    tunnel_to_backend(client, backend, &head, &peer, !ws_upgrade)
}

/// Stream `/rtp/<ip:port>` via the per-channel registry: subscribe (reusing
/// the channel's single IGMP join when others watch it too), write the HTTP
/// response, then splice the private pipe ->TCP until the client leaves.
fn handle_rtp_subscribe(
    mut client: TcpStream,
    addr_path: &str,
    miface: Option<String>,
    registry: Arc<ChannelRegistry>,
    policy: Arc<SourcePolicy>,
) -> io::Result<()> {
    // Parse "<ip>:<port>".
    let (ip_str, port_str) = match addr_path.split_once(':') {
        Some((ip, p)) => (ip, p.split_whitespace().next().unwrap_or(p)),
        None => {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return Ok(());
        }
    };
    let multicast_ip: Ipv4Addr = match ip_str.parse() {
        Ok(ip) => ip,
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return Ok(());
        }
    };
    let port: u16 = match port_str.trim_end_matches(" HTTP/1.1").parse() {
        Ok(p) => p,
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            return Ok(());
        }
    };

    let key = ChannelKey::new(miface, multicast_ip, port);

    // Peer identity so log timelines can separate concurrent players (each
    // player app / instance has its own source IP:port) and so the registry
    // diagnostics can list per-client connections.
    let peer_addr = client
        .peer_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
    let peer = peer_addr.to_string();

    // --- Join admission: one active source per logical channel --------------
    // A player may hold several candidate URLs per channel and request them
    // (nearly) simultaneously; every join pulls a full-rate multicast stream.
    // Only the channel's *active* source may be joined — backup-source
    // requests are redirected (302) to the active source instead of joining a
    // second feed. Addresses owned by no channel stay unmanaged.
    let addr = SourceAddr::new(multicast_ip, port);
    match policy.check(addr) {
        Admission::Unmanaged | Admission::Active => {}
        Admission::Backup(channel_id) => {
            // Follow mode: the viewer picked this channel's backup source, so
            // instead of redirecting we promote it to the channel's current
            // active source and let the join proceed.
            if policy.is_follow_enabled() && policy.promote_active(channel_id, addr) {
                info!(
                    "follow: channel {} active -> {}:{} (requested by {})",
                    channel_id, multicast_ip, port, peer
                );
            } else {
                let redirect = policy
                    .active_of(channel_id)
                    .filter(|a| *a != addr)
                    .map(|a| format!("/rtp/{}:{}", a.multicast_ip, a.port));
                match redirect {
                    Some(location) => {
                        policy.inc_redirect();
                        info!(
                            "rtp backup {}:{} requested by {} → redirect to {}",
                            multicast_ip, port, peer, location
                        );
                        let msg = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            location
                        );
                        let _ = client.write_all(msg.as_bytes());
                        return Ok(());
                    }
                    None => {
                        policy.inc_rejected();
                        warn!(
                            "rtp backup {}:{} requested by {} but channel {} has no active multicast source",
                            multicast_ip, port, peer, channel_id
                        );
                        let msg = "HTTP/1.1 503 Service Unavailable\r\n\r\nno active multicast source for this channel";
                        let _ = client.write_all(msg.as_bytes());
                        return Ok(());
                    }
                }
            }
        }
    }

    // Subscribe -joins the group if we are the first viewer of this channel,
    // otherwise reuses the shared receiver (one IGMP join per channel).
    let subscription = match registry.subscribe(&key, peer_addr) {
        Ok(sub) => sub,
        Err(e) => {
            // Rejections are otherwise invisible in the log (they were only
            // inferable from caps being pinned at their limits). Log them so
            // saturation / join failures are directly observable.
            warn!(
                "rtp subscribe {}:{} rejected (peer {}): {} (active channels={}, subscriptions={})",
                multicast_ip,
                port,
                peer,
                e,
                registry.channel_count(),
                registry.subscription_count()
            );
            let msg = format!("HTTP/1.1 503 Service Unavailable\r\n\r\nIGMP join failed: {}", e);
            let _ = client.write_all(msg.as_bytes());
            return Ok(());
        }
    };

    // Frame the streamed TS body as close-delimited (RFC 7230 §3.3.3): a
    // response without Content-Length and without Transfer-Encoding is legal
    // only when the server closes the connection to mark the end of body.
    // keep-alive + no framing is ambiguous; browser fetch/MediaSource stacks
    // reject such responses even when curl/VLC tolerate them (console player
    // reported errors on otherwise healthy /rtp streams). The raw TS keeps
    // flowing until teardown closes the socket, which curl/VLC still read as
    // a normal endless stream.
    let headers = b"HTTP/1.1 200 OK\r\n\
                   Content-Type: video/mp2t\r\n\
                   Cache-Control: no-cache\r\n\
                   Connection: close\r\n\
                   X-Forwarded-By: OmniIPTV-Engine/1.0\r\n\r\n";
    client.write_all(headers)?;
    let _ = client.flush();

    info!(
        "streaming {}:{} to client via shared channel (peer {})",
        multicast_ip, port, peer
    );

    // Consume the private pipe ->TCP (kernel zero-copy splice).
    let result = splice_pipe_to_tcp(subscription.rx_pipe_r.as_raw_fd(), client.as_raw_fd());

    // subscription drops here ->unsubscribes from the channel.
    info!(
        "stream {}:{} session ended (peer {})",
        multicast_ip, port, peer
    );
    result
}

/// splice(pipe_r ->tcp) until EOF/error. The pipe write end lives in the
/// channel; when the channel tears down (drain elapsed, slow-subscriber drop)
/// it closes the write end and this loop sees EOF.
fn splice_pipe_to_tcp(pipe_r: libc::c_int, tcp_fd: libc::c_int) -> io::Result<()> {
    // Read timeout used purely as a keep-alive tick: while the channel is
    // alive but momentarily idle we keep waiting; if the pipe write end is
    // closed (teardown) poll reports POLLHUP which we handle below.
    let tick_ms: libc::c_int = 5000;
    loop {
        let mut fds = [
            libc::pollfd { fd: pipe_r, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: tcp_fd, events: libc::POLLHUP | libc::POLLERR, revents: 0 },
        ];
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, tick_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Ok(());
        }
        if r == 0 {
            continue; // idle keep-alive tick
        }
        if fds[1].revents != 0 {
            return Ok(()); // client disconnected
        }
        // Pipe writers closed AND pipe drained → EOF (channel teardown or the
        // channel dropped us). Without this, POLLHUP-only would busy-loop.
        if fds[0].revents & libc::POLLHUP != 0 && fds[0].revents & libc::POLLIN == 0 {
            return Ok(());
        }
        if fds[0].revents & libc::POLLIN == 0 {
            continue;
        }

        // Drain the pipe fully before returning to poll: a single 64 KiB
        // splice per poll under-supplies high-bitrate (4K) streams and lets
        // the pipe fill up, which would make the channel drop frames for us.
        loop {
            let r = unsafe {
                libc::splice(
                    pipe_r,
                    ptr::null_mut(),
                    tcp_fd,
                    ptr::null_mut(),
                    65536,
                    libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
                )
            };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    // Pipe drained (or TCP full). If TCP is the bottleneck,
                    // back off a moment and re-poll rather than spin.
                    std::thread::sleep(Duration::from_millis(1));
                    // Distinguish "pipe empty" (back to poll) from "TCP full"
                    // (keep waiting on POLLOUT via poll on the tcp fd).
                    let mut p = [libc::pollfd {
                        fd: pipe_r,
                        events: libc::POLLIN,
                        revents: 0,
                    }];
                    let pr = unsafe { libc::poll(p.as_mut_ptr(), 1, 0) };
                    if pr > 0 && p[0].revents & libc::POLLIN != 0 {
                        continue; // more pipe data waiting → keep splicing
                    }
                    break; // pipe empty → back to outer poll
                }
                return Ok(()); // pipe error
            }
            if r == 0 {
                return Ok(()); // EOF (all writers closed and drained)
            }
        }
    }
}

/// Case-insensitive substring scan (header tokens like `upgrade: websocket`).
fn contains_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Rewrite the request head replayed to the backend:
/// - `X-Omni-Peer` is injected right after the request line (the real client
///   address, so backend endpoints that stream through the shared
///   [`ChannelRegistry`] register the true viewer);
/// - when `close_after`, any `Connection:` header the client sent is dropped
///   and a single `Connection: close` is injected instead — with no conflicting
///   `keep-alive` token the backend (hyper/axum) deterministically closes each
///   relayed connection after its response. The browser then opens a fresh
///   connection per request, and every request's first (only) line is
///   re-classified here (see [`handle_client`]).
///
/// `head` must contain the complete header block (through the blank line); any
/// bytes read past it (an over-read into a request body) are preserved verbatim
/// at the end. If the header block is incomplete (overlong/odd client) the head
/// is forwarded unmodified.
fn rewritten_head(head: &[u8], peer: &str, close_after: bool) -> Vec<u8> {
    // Separator = blank line ending the header block. `over` holds only the
    // bytes read past it (a body prefix); the separator itself is re-emitted
    // exactly once below, so a body is never shifted by duplicated CRLFs
    // (which would silently drop the body's last bytes under Content-Length).
    let Some(sep) = head.windows(4).position(|w| w == b"\r\n\r\n") else {
        return head.to_vec();
    };
    let block = &head[..sep];
    let over = &head[sep + 4..];

    let mut out = Vec::with_capacity(head.len() + peer.len() + 32);
    let mut first = true;
    for line in block.split(|b| *b == b'\n') {
        let line = match line.strip_suffix(b"\r") {
            Some(l) => l,
            None => line,
        };
        if line.is_empty() {
            continue; // trailing empty piece after the final \n
        }
        if first {
            // Request line, followed immediately by the injected peer header.
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(b"X-Omni-Peer: ");
            out.extend_from_slice(peer.as_bytes());
            out.extend_from_slice(b"\r\n");
            first = false;
            continue;
        }
        // Drop the client's own Connection header (keep-alive conflicts with
        // our injected close) and any Expect: 100-continue (we answer the
        // interim response ourselves before reading the body).
        if close_after
            && (line
                .get(..11)
                .map(|p| p.eq_ignore_ascii_case(b"connection:"))
                == Some(true)
                || line
                    .get(..7)
                    .map(|p| p.eq_ignore_ascii_case(b"expect:"))
                    == Some(true))
        {
            continue;
        }
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    if close_after {
        out.extend_from_slice(b"Connection: close\r\n");
    }
    // Exactly one blank line (header terminator), then the preserved
    // over-read body bytes verbatim.
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(over);
    out
}
/// Case-insensitive parse of a numeric header (e.g. `content-length`) from a
/// raw HTTP request head block. Only decimal digits are consumed.
fn header_u64(head: &[u8], name: &[u8]) -> Option<u64> {
    let mut i = 0;
    while i < head.len() {
        let eol = head[i..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| i + p)
            .unwrap_or(head.len());
        let mut line_end = eol;
        if line_end > i && head[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        let line = &head[i..line_end];
        if line.len() > name.len() && line[..name.len()].eq_ignore_ascii_case(name) {
            let mut n: u64 = 0;
            let mut any = false;
            for &c in &line[name.len()..] {
                if c.is_ascii_digit() {
                    n = n.saturating_mul(10).saturating_add(u64::from(c - b'0'));
                    any = true;
                } else if any {
                    break;
                }
            }
            if any {
                return Some(n);
            }
            return None;
        }
        i = eol.saturating_add(1);
    }
    None
}

/// Request method (first token of the request line), uppercased semantics via
/// case-insensitive compares.
fn request_method(head: &[u8]) -> &[u8] {
    head.split(|b| *b == b' ' || *b == b'\t').next().unwrap_or(&[])
}

/// Whether the request normally carries a body (POST/PUT/PATCH).
fn is_body_method(head: &[u8]) -> bool {
    let m = request_method(head);
    m.eq_ignore_ascii_case(b"POST") || m.eq_ignore_ascii_case(b"PUT") || m.eq_ignore_ascii_case(b"PATCH")
}

/// Read exactly `remaining` bytes from the client and forward them upstream.
/// A client EOF before that still ends the loop so a broken peer never hangs
/// the worker thread. Returns the number of bytes actually forwarded.
fn forward_body(client: &mut TcpStream, upstream: &mut TcpStream, mut remaining: u64) -> io::Result<u64> {
    let mut buf = [0u8; 65536];
    let mut sent = 0u64;
    while remaining > 0 {
        let want = usize::try_from(remaining).unwrap_or(buf.len()).min(buf.len());
        let n = client.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        upstream.write_all(&buf[..n])?;
        sent += n as u64;
        remaining -= n as u64;
    }
    Ok(sent)
}

/// Byte-for-byte tunnel to the backend axum server.
///
/// The client request head (already read for routing) is replayed to the
/// backend (see [`rewritten_head`]), then both directions are copied until
/// either side closes. For regular HTTP requests with a `Content-Length`, the
/// body is forwarded **to the exact length first** and the write side is shut
/// down before the response is relayed — otherwise a fast backend response
/// (with the injected `Connection: close`) can close the relay while a large
/// POST body is still in flight, truncating it (axum then answers
/// `Failed to parse the request body as JSON: … EOF`). WebSocket upgrades and
/// requests without a content length keep the raw bidirectional relay.
fn tunnel_to_backend(
    mut client: TcpStream,
    backend: SocketAddr,
    head: &[u8],
    peer: &str,
    close_after: bool,
) -> io::Result<()> {
    let mut upstream = TcpStream::connect(backend)?;
    let _ = upstream.set_nodelay(true);

    // Replay the rewritten request head (peer header + deterministic close).
    // Any over-read body bytes are preserved inside; the rest of the client's
    // body follows via the copy loops below.
    let forwarded = rewritten_head(head, peer, close_after);
    upstream.write_all(&forwarded)?;
    upstream.flush()?;

    if close_after {
        // Regular request: prefer exact Content-Length forwarding so response
        // relay cannot race the tail of a large body.
        let hdr_end = head.windows(4).position(|w| w == b"\r\n\r\n");
        let already = hdr_end
            .map(|e| head.len().saturating_sub(e + 4) as u64)
            .unwrap_or(0);
        if let Some(total) = header_u64(head, b"content-length:") {
            // The browser may gate the body behind Expect: 100-continue; we
            // already removed Expect from the replayed head, so answer it here
            // before reading the body.
            if contains_ignore_case(head, b"expect: 100-continue") {
                let _ = client.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                let _ = client.flush();
            }
            let sent = forward_body(&mut client, &mut upstream, total.saturating_sub(already))?;
            tracing::info!(
                "proxy: forwarded request body by content-length cl={} rest={} sent={}",
                total,
                already,
                sent
            );
            let _ = upstream.shutdown(std::net::Shutdown::Write);
            let copied = io::copy(&mut upstream, &mut client);
            match copied {
                Ok(0) => {
                    // Backend consumed the full request then closed without
                    // writing a single response byte: a handler panic/abort on
                    // the axum side (spawned task dies -> connection drops),
                    // which would otherwise look like a bare client-side
                    // "Failed to fetch" with no server log.
                    tracing::warn!(
                        "proxy: backend closed before any response byte (handler panic/abort on backend?)"
                    );
                    tracing::info!("proxy: response relayed bytes=0");
                }
                Ok(n) => tracing::info!("proxy: response relayed bytes={}", n),
                Err(e) => tracing::warn!("proxy: response relay failed: {}", e),
            }
            return Ok(());
        }
        if is_body_method(head) {
            tracing::info!(
                chunked = contains_ignore_case(head, b"transfer-encoding: chunked"),
                "proxy: body request without content-length -> raw relay"
            );
        }
    }

    // WebSocket upgrade / no content length: raw relay.
    // backend ->client on a helper thread. When the backend closes (e.g.
    // "Connection: close"), shut down the client write side so the client
    // sees EOF and drops the connection, which unblocks the copy below.
    let mut client2 = client.try_clone()?;
    let mut upstream2 = upstream.try_clone()?;
    let b2c = thread::spawn(move || {
        let _ = io::copy(&mut upstream2, &mut client2);
        let _ = client2.shutdown(std::net::Shutdown::Write);
    });

    // client ->backend on this thread (counted, so truncation is measurable).
    let mut sent: u64 = 0;
    let mut eof = false;
    loop {
        let mut buf = [0u8; 65536];
        match client.read(&mut buf) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => {
                upstream.write_all(&buf[..n])?;
                sent += n as u64;
            }
            Err(_) => break,
        }
    }
    if is_body_method(head) {
        tracing::info!(
            sent = sent,
            eof = eof,
            chunked = contains_ignore_case(head, b"transfer-encoding: chunked"),
            "proxy: raw body relay finished"
        );
    }
    // Client side finished; tell the backend the request side is done so it
    // can close its end (unblocks the b2c thread for non-keep-alive clients).
    let _ = upstream.shutdown(std::net::Shutdown::Write);

    // Wait for the reverse direction to finish up.
    let _ = b2c.join();
    Ok(())
}

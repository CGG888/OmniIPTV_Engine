//! Front HTTP server with Linux splice() zero-copy streaming.
//!
//! This is the **single public-facing TCP listener**. It reads each HTTP
//! request's first line and forks:
//!
//! ```text
//! client
//!   │
//!   ▼
//! front server (public port from config [server])
//!   ├── GET /rtp/<mcast-ip:port>  → join multicast, then per-stream:
//!   │        raw TS   → splice() UDP→pipe→TCP (kernel zero-copy)
//!   │        TS-over-RTP → userspace RTP header strip + write (rtp2httpd
//!   │                      style; splice cannot strip headers in-kernel)
//!   └── everything else          → byte tunnel to the internal axum API
//!                                   server bound on 127.0.0.1:<random port>
//! ```
//!
//! The first datagram is peeked to classify the stream (RTP vs raw TS).
//! axum therefore never listens on the public port; the front server does.
//! One public port, one process — the same shape as rtp2httpd/udpxy.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::ptr;
use std::thread;
use std::time::Duration;
use tracing::{debug, info, warn};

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
}

/// Start the front server on a background thread. Blocks forever on accept.
pub fn start_front_server(cfg: FrontServerConfig) -> io::Result<thread::JoinHandle<()>> {
    let listener = TcpListener::bind(cfg.public_addr)?;
    info!(
        "Front server listening on {} (backend: {}, multicast iface: {:?})",
        cfg.public_addr, cfg.backend_addr, cfg.multicast_interface
    );

    let handle = thread::spawn(move || {
        for client in listener.incoming() {
            match client {
                Ok(stream) => {
                    // One thread per client — matches rtp2httpd; splice() is blocking.
                    let backend = cfg.backend_addr;
                    let miface = cfg.multicast_interface.clone();
                    let rbuf = cfg.recv_buffer_size;
                    let ttl = cfg.multicast_ttl;
                    let _ = thread::spawn(move || {
                        if let Err(e) = handle_client(stream, backend, miface, rbuf, ttl) {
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
                Err(e) => warn!("Accept error: {}", e),
            }
        }
    });

    Ok(handle)
}

/// HTTP/1.1 request head captured from the client (first line + headers).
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
        // We only need the first line to route. Cap the head at 16 KiB.
        if buf.len() >= 16 * 1024 || buf.windows(2).any(|w| w == b"\r\n") {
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

/// Handle one accepted client connection.
fn handle_client(
    mut client: TcpStream,
    backend: SocketAddr,
    miface: Option<String>,
    rbuf: u32,
    ttl: u32,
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

    // --- 2. /rtp/<ip:port> → splice zero-copy streaming ---------------------
    if let Some(addr_path) = line
        .split_whitespace()
        .nth(1)
        .and_then(|p| p.strip_prefix("/rtp/"))
    {
        // Strip query string (?fcc=... or ?rtp=1) and trailing garbage.
        let addr_path = addr_path.split('?').next().unwrap_or(addr_path);
        return handle_rtp_stream(client, addr_path, miface, rbuf, ttl);
    }

    // --- 3. Everything else → tunnel to the internal axum backend -----------
    tunnel_to_backend(client, backend, &head)
}

/// Join the multicast group for `addr_path` and splice it to the client.
fn handle_rtp_stream(
    mut client: TcpStream,
    addr_path: &str,
    miface: Option<String>,
    rbuf: u32,
    ttl: u32,
) -> io::Result<()> {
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

    // Create + join the multicast socket (same semantics as igmp.rs).
    let udp_fd = match create_multicast_socket(multicast_ip, port, miface, rbuf, ttl) {
        Ok(fd) => fd,
        Err(e) => {
            let msg = format!("HTTP/1.1 503 Service Unavailable\r\n\r\nIGMP join failed: {}", e);
            let _ = client.write_all(msg.as_bytes());
            return Ok(());
        }
    };

    let headers = b"HTTP/1.1 200 OK\r\n\
                   Content-Type: video/mp2t\r\n\
                   Connection: keep-alive\r\n\
                   Cache-Control: no-cache\r\n\
                   X-Forwarded-By: OmniIPTV-Engine/1.0\r\n\r\n";
    client.write_all(headers)?;
    let _ = client.flush();

    // Probe the first datagram to decide the path:
    //   - RTP-wrapped TS ((buf[0] & 0xC0) == 0x80) → strip the RTP header in
    //     userspace before forwarding (mirrors rtp2httpd); a splice() path
    //     cannot strip headers in-kernel.
    //   - raw TS → keep the kernel zero-copy splice path.
    let is_rtp = probe_is_rtp(udp_fd);

    info!(
        "stream {}:{} → {} ({}), client {}",
        multicast_ip,
        port,
        if is_rtp { "RTP+strip" } else { "raw TS splice" },
        if is_rtp { "userspace" } else { "zero-copy" },
        client.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "?".into())
    );

    // RTP-wrapped streams must go through the userspace header-stripping
    // forwarder (headers cannot be removed in-kernel). Raw TS gets the
    // zero-copy splice path; if the kernel rejects splice() reads from
    // datagram sockets (EINVAL), fall back to the userspace copy forwarder.
    let res = if is_rtp {
        stream_udp_userspace(udp_fd, &mut client, true)
    } else {
        match splice_stream_loop(udp_fd, client.as_raw_fd()) {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                warn!("splice not supported for UDP sockets on this kernel; falling back to userspace copy");
                stream_udp_userspace(udp_fd, &mut client, false)
            }
            Err(e) => Err(e),
        }
    };

    unsafe { libc::close(udp_fd) };
    info!("stream {}:{} session ended", multicast_ip, port);
    res
}

/// Peek the first pending UDP datagram and decide whether it is RTP-wrapped
/// (RTP version 2 header => first byte 0x80). Returns false when no packet
/// arrives within the probe window (treated as raw TS).
fn probe_is_rtp(udp_fd: libc::c_int) -> bool {
    let mut first = [0u8; 1];
    for _ in 0..50 {
        let mut fds = [libc::pollfd { fd: udp_fd, events: libc::POLLIN, revents: 0 }];
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 1, 100) };
        if r < 0 {
            return false;
        }
        if r == 0 {
            // still no data — keep waiting up to ~5 s total
            continue;
        }
        let n = unsafe {
            libc::recvfrom(
                udp_fd,
                first.as_mut_ptr() as *mut libc::c_void,
                first.len(),
                libc::MSG_PEEK,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                continue;
            }
            return false;
        }
        // RTP version 2 sets the top two bits (0x80). Raw MPEG-TS starts with
        // 0x47 sync bytes, so a leading 0x80 indicates an RTP header.
        return n >= 1 && (first[0] & 0xC0) == 0x80;
    }
    false
}

/// Forward a multicast UDP stream to an HTTP client in userspace.
///
/// Two modes, mirroring rtp2httpd:
/// - `strip_rtp == true`:  strip the RTP header from each datagram before
///   forwarding (TS-over-RTP channels). This cannot be done with splice(),
///   because headers cannot be removed in-kernel.
/// - `strip_rtp == false`: forward datagrams verbatim (raw TS over UDP).
///
/// Either way this is a plain poll()+recv()+write() blocking loop with no
/// async runtime and no per-packet allocation, so CPU stays low on small
/// devices — the same shape as rtp2httpd's startRTPstream().
fn stream_udp_userspace(
    udp_fd: libc::c_int,
    client: &mut TcpStream,
    strip_rtp: bool,
) -> io::Result<()> {
    // Large enough for one full-size UDP datagram (TS over RTP ≤ MTU, plus
    // headroom for larger multicast bursts).
    let mut buf = [0u8; 65536];

    loop {
        // --- poll: wait for UDP data or TCP close (5 s tick) ----------------
        let tcp_fd = client.as_raw_fd();
        let mut fds = [
            libc::pollfd { fd: udp_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: tcp_fd, events: libc::POLLHUP | libc::POLLERR, revents: 0 },
        ];
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, 5000) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Ok(()); // poll failure → end the session quietly
        }
        if r == 0 {
            // 5 s with no multicast data — the source may be idle. rtp2httpd
            // behaves the same (its select() times out and ends the session).
            info!("stream idle (no UDP data for 5s), ending session");
            return Ok(());
        }
        if fds[1].revents != 0 {
            // client disconnected
            return Ok(());
        }
        if fds[0].revents & libc::POLLIN == 0 {
            continue;
        }

        // --- recv datagrams that are queued --------------------------------
        loop {
            let n = unsafe {
                libc::recvfrom(
                    udp_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    break; // drained for now
                }
                return Ok(());
            }
            if n == 0 {
                continue;
            }
            let n_usize = n as usize;

            if !strip_rtp {
                // Raw TS: forward the whole datagram.
                if let Err(e) = client.write_all(&buf[..n_usize]) {
                    return Err(e);
                }
                continue;
            }

            // Strip the RTP header (mirrors rtp2httpd):
            //   [0]&0xC0 must be 0x80 (RTP v2) else malformed → drop
            if n_usize < 12 || (buf[0] & 0xC0) != 0x80 {
                debug!("RTP stream: malformed/short datagram ({} bytes), dropping", n_usize);
                continue;
            }
            let mut payload_start = 12 + (((buf[0] & 0x0F) as usize) * 4); // CSRC count
            if (buf[0] & 0x10) != 0 && payload_start + 4 <= n_usize {
                // extension header present: 4-byte ext header, then
                // (buf[payload_start+2..=3]) * 4 bytes of extension data
                let ext_len = u16::from_be_bytes([
                    buf[payload_start + 2],
                    buf[payload_start + 3],
                ]) as usize;
                payload_start += 4 + ext_len * 4;
            }
            let mut payload_end = n_usize;
            if (buf[0] & 0x20) != 0 && n_usize > payload_start {
                // padding: last octet says how many padding bytes
                let pad = buf[n_usize - 1] as usize;
                payload_end = payload_end.saturating_sub(pad);
            }
            if payload_end > payload_start {
                if let Err(e) = client.write_all(&buf[payload_start..payload_end]) {
                    // client gone
                    return Err(e);
                }
            }
        }
    }
}

/// Create a raw UDP multicast socket (libc), mirroring `igmp.rs` semantics:
/// bind to the multicast IP, join via ip_mreqn + interface index.
fn create_multicast_socket(
    multicast_ip: Ipv4Addr,
    port: u16,
    interface_name: Option<String>,
    recv_buffer_size: u32,
    multicast_ttl: u32,
) -> io::Result<libc::c_int> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    // SO_RCVBUF
    let rcvbuf: libc::c_int = recv_buffer_size as libc::c_int;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &rcvbuf as *const _ as *const libc::c_void,
            std::mem::size_of_val(&rcvbuf) as libc::socklen_t,
        );
    }

    // Bind to the multicast IP (this is what allows receiving for the group).
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_port = port.to_be();
    sin.sin_addr.s_addr = u32::from(multicast_ip).to_be();
    let ret = unsafe {
        libc::bind(
            fd,
            &sin as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        let e = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(e);
    }

    // Interface index by name (needed when the iface has no IPv4 address).
    let iface_index: libc::c_int = interface_name
        .as_deref()
        .and_then(|n| {
            let c = std::ffi::CString::new(n).ok()?;
            let idx = unsafe { libc::if_nametoindex(c.as_ptr()) };
            if idx == 0 {
                warn!(
                    "if_nametoindex('{}') failed: {}",
                    n,
                    io::Error::last_os_error()
                );
                None
            } else {
                debug!("iface '{}' → index {}", n, idx);
                Some(idx as libc::c_int)
            }
        })
        .unwrap_or(0);

    // IP_ADD_MEMBERSHIP with ip_mreqn (struct is repr(C) identical to kernel's).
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
        imr_address: libc::in_addr { s_addr: libc::INADDR_ANY },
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
        let e = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(io::Error::new(
            e.kind(),
            format!("IP_ADD_MEMBERSHIP {}:{} failed: {}", multicast_ip, port, e),
        ));
    }

    // IP_MULTICAST_TTL + IP_MULTICAST_LOOP (harmless for receive-only).
    let ttl: libc::c_int = multicast_ttl as libc::c_int;
    unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_TTL,
            &ttl as *const _ as *const libc::c_void,
            std::mem::size_of_val(&ttl) as libc::socklen_t,
        );
        let loop_off: libc::c_int = 0;
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_LOOP,
            &loop_off as *const _ as *const libc::c_void,
            std::mem::size_of_val(&loop_off) as libc::socklen_t,
        );
    }

    // Non-blocking so poll()/splice never park the thread indefinitely.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }

    info!("Multicast join OK: {}:{} (iface {:?})", multicast_ip, port, interface_name);
    Ok(fd)
}

/// Poll the UDP socket, the intermediate pipe and the TCP socket, and move
/// data kernel-to-kernel with splice(). Zero userspace copies.
///
/// The pipe is polled as well, so when TCP applies backpressure the pipe fills
/// up and we stop pulling from UDP (packets then queue in the kernel socket
/// buffer instead of being dropped by a busy userspace drain loop).
fn splice_stream_loop(udp_fd: libc::c_int, tcp_fd: libc::c_int) -> io::Result<()> {
    // Pipe used by splice between UDP and TCP.
    let mut pipe_fds = [0i32, 0i32];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let pipe_r = pipe_fds[0];
    let pipe_w = pipe_fds[1];
    let _ = set_nonblock(pipe_r);
    let _ = set_nonblock(pipe_w);

    // Enlarge the pipe so high-bitrate bursts (4K/HEVC, ~50+ Mbps) can queue
    // without stalling the UDP socket. Default pipe capacity is 64 KiB, which
    // is small relative to a 100fps 4K burst. 256 KiB is a good middle ground
    // (may fail on unprivileged users with low fs.pipe-max-size; non-fatal).
    unsafe {
        let sz: libc::c_int = 256 * 1024;
        libc::fcntl(pipe_r, libc::F_SETPIPE_SZ, sz);
        libc::fcntl(pipe_w, libc::F_SETPIPE_SZ, sz);
    }

    loop {
        // --- poll: UDP has data, pipe holds data, or TCP closed -------------
        let mut fds = [
            libc::pollfd { fd: udp_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: pipe_r, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: tcp_fd, events: libc::POLLHUP | libc::POLLERR, revents: 0 },
        ];
        let ret = unsafe { libc::poll(fds.as_mut_ptr(), 3, 5000) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ret == 0 {
            // 5 s idle — the source is likely dead; free the thread
            // (matches rtp2httpd's select() timeout behaviour).
            debug!("splice: no data for 5s, ending session");
            break;
        }

        // TCP side closed or errored?
        if fds[2].revents != 0 {
            debug!("splice: client disconnected (revents={:#x})", fds[2].revents);
            break;
        }

        // Drain pipe → TCP first, so any backpressured data goes out before
        // we pull more from UDP (which would otherwise overflow the pipe).
        if fds[1].revents & libc::POLLIN != 0 {
            loop {
                let m = unsafe {
                    libc::splice(
                        pipe_r,
                        ptr::null_mut(),
                        tcp_fd,
                        ptr::null_mut(),
                        65536,
                        libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
                    )
                };
                if m < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::WouldBlock {
                        // Either the pipe is empty (fine → re-poll) or the TCP
                        // send buffer is full (back off briefly and retry).
                        // Disambiguate with a zero-timeout poll on pipe_r.
                        let mut p = libc::pollfd {
                            fd: pipe_r,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let pr = unsafe { libc::poll(&mut p as *mut _, 1, 0) };
                        if pr <= 0 || p.revents & libc::POLLIN == 0 {
                            break; // pipe empty → re-poll
                        }
                        std::thread::sleep(Duration::from_micros(200));
                        continue; // TCP slow → retry drain
                    }
                    unsafe { libc::close(pipe_r); libc::close(pipe_w); }
                    return Ok(());
                }
                if m == 0 {
                    unsafe { libc::close(pipe_r); libc::close(pipe_w); }
                    return Ok(());
                }
            }
        }

        // UDP readable → splice datagrams into the pipe (kernel zero-copy).
        if fds[0].revents & libc::POLLIN != 0 {
            loop {
                let n = unsafe {
                    libc::splice(
                        udp_fd,
                        ptr::null_mut(),
                        pipe_w,
                        ptr::null_mut(),
                        65536,
                        libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
                    )
                };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::WouldBlock {
                        break; // drained for now (pipe full or UDP empty)
                    }
                    // EINVAL: this kernel does not support splice() reads from
                    // a datagram socket. Surface it so the caller can fall
                    // back to the userspace forwarder instead of black screen.
                    if e.raw_os_error() == Some(libc::EINVAL) {
                        unsafe { libc::close(pipe_r); libc::close(pipe_w); }
                        return Err(e);
                    }
                    warn!("splice udp→pipe error: {}", e);
                    unsafe { libc::close(pipe_r); libc::close(pipe_w); }
                    return Ok(());
                }
                if n == 0 {
                    break; // EOF on UDP (multicast source gone)
                }
            }
        }
    }

    unsafe { libc::close(pipe_r); libc::close(pipe_w); }
    Ok(())
}

/// Byte-for-byte tunnel to the backend axum server.
///
/// The client request head (already read for routing) is replayed to the
/// backend, then both directions are copied until either side closes. This
/// preserves keep-alive and lets axum handle all API/stream/:id logic.
fn tunnel_to_backend(mut client: TcpStream, backend: SocketAddr, head: &[u8]) -> io::Result<()> {
    let mut upstream = TcpStream::connect(backend)?;
    let _ = upstream.set_nodelay(true);

    // Replay the part of the request we already consumed for routing.
    upstream.write_all(head)?;
    upstream.flush()?;

    // backend → client on a helper thread. When the backend closes (e.g.
    // "Connection: close"), shut down the client write side so the client
    // sees EOF and drops the connection, which unblocks the copy below.
    let mut client2 = client.try_clone()?;
    let mut upstream2 = upstream.try_clone()?;
    let b2c = thread::spawn(move || {
        let _ = io::copy(&mut upstream2, &mut client2);
        let _ = client2.shutdown(std::net::Shutdown::Write);
    });

    // client → backend on this thread.
    let _ = io::copy(&mut client, &mut upstream);
    // Client side finished; tell the backend the request side is done so it
    // can close its end (unblocks the b2c thread for non-keep-alive clients).
    let _ = upstream.shutdown(std::net::Shutdown::Write);

    // Wait for the reverse direction to finish up.
    let _ = b2c.join();
    Ok(())
}

fn set_nonblock(fd: libc::c_int) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

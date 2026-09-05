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
//!   ├── GET /rtp/<mcast-ip:port>  → join multicast, splice() UDP→pipe→TCP
//!   │                              (kernel zero-copy, raw TS only)
//!   └── everything else            → byte tunnel to the internal axum API
//!                                    server bound on 127.0.0.1:<random port>
//! ```
//!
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

    info!("splice: streaming {}:{} to client", multicast_ip, port);

    // Run the splice/poll forwarding loop (blocking, own thread).
    let res = splice_stream_loop(udp_fd, client.as_raw_fd());

    unsafe { libc::close(udp_fd) };
    info!("splice: {}:{} session ended", multicast_ip, port);
    res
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

/// Poll both the UDP socket and the TCP socket; splice UDP→pipe→TCP.
///
/// The loop is poll()-driven so it consumes ~0 CPU when no multicast data is
/// flowing, and it notices client disconnects promptly.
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

    loop {
        // --- poll: wait for UDP data or TCP close (500ms tick) --------------
        let mut fds = [
            libc::pollfd { fd: udp_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: tcp_fd, events: libc::POLLHUP | libc::POLLERR, revents: 0 },
        ];
        let ret = unsafe { libc::poll(fds.as_mut_ptr(), 2, 500) };
        if ret < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ret == 0 {
            continue; // timeout — just loop again
        }

        // TCP side closed or errored?
        if fds[1].revents != 0 {
            debug!("splice: client disconnected (revents={:#x})", fds[1].revents);
            break;
        }

        // UDP readable → move data kernel-to-kernel.
        if fds[0].revents & libc::POLLIN != 0 {
            // Drain up to what is queued, but never spin forever if the TCP
            // side backs up: stop on WouldBlock and re-poll.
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
                        break; // drained for now
                    }
                    warn!("splice udp→pipe error: {}", e);
                    unsafe { libc::close(pipe_r); libc::close(pipe_w); }
                    return Ok(());
                }
                if n == 0 {
                    break; // EOF on UDP (multicast source gone)
                }

                // pipe → TCP; non-blocking, honor TCP backpressure.
                let mut sent: isize = 0;
                while sent < n {
                    let m = unsafe {
                        libc::splice(
                            pipe_r,
                            ptr::null_mut(),
                            tcp_fd,
                            ptr::null_mut(),
                            (n - sent) as usize,
                            libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
                        )
                    };
                    if m < 0 {
                        let e = io::Error::last_os_error();
                        if e.kind() == io::ErrorKind::WouldBlock {
                            // TCP send buffer full; leave remainder in pipe and
                            // let the next poll iteration drain it. But poll is
                            // watching UDP, so also watch for pipe readability.
                            // We simply yield briefly then retry the drain.
                            std::thread::sleep(Duration::from_micros(200));
                            continue;
                        }
                        unsafe { libc::close(pipe_r); libc::close(pipe_w); }
                        return Ok(());
                    }
                    if m == 0 {
                        unsafe { libc::close(pipe_r); libc::close(pipe_w); }
                        return Ok(());
                    }
                    sent += m;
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

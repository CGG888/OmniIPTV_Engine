//! Standalone HTTP streaming server using Linux splice() zero-copy.
//!
//! This bypasses axum to directly handle HTTP/1.1 streaming with raw std sockets,
//! enabling true kernel-level zero-copy forwarding via splice():
//!
//! ```text
//! UDP socket → splice → pipe → splice → TCP socket
//! ```
//!
//! Both hops stay entirely in kernel space — no userspace memory copies.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd};
use std::ptr;
use std::thread;
use tracing::{info, warn};

/// Start a background thread serving HTTP/TS streaming via splice.
/// Listens on `bind:streaming_port` and handles MPEG-TS requests
/// with zero-copy forwarding.
pub fn start_splice_server(bind_addr: SocketAddr) -> io::Result<thread::JoinHandle<()>> {
    let listener = TcpListener::bind(bind_addr)?;
    info!("Splice streaming server listening on {}", bind_addr);

    let handle = thread::spawn(move || {
        for client in listener.incoming() {
            match client {
                Ok(stream) => {
                    stream.set_nodelay(true).ok();
                    // Spawn a thread per client — splice is blocking, no async needed
                    let _client_thread = thread::spawn(move || {
                        if let Err(e) = handle_client(stream) {
                            if e.kind() != io::ErrorKind::ConnectionReset
                                && e.kind() != io::ErrorKind::BrokenPipe
                            {
                                warn!("Client error: {}", e);
                            }
                        }
                    });
                }
                Err(e) => {
                    warn!("Accept error: {}", e);
                }
            }
        }
    });

    Ok(handle)
}

/// Handle a single HTTP client connection.
/// Parses GET /rtp/IP:PORT, then runs splice forward UDP→pipe→TCP.
fn handle_client(mut client: TcpStream) -> io::Result<()> {
    // Read the HTTP request
    let mut buf = [0u8; 2048];
    let n = client.read(&mut buf)?;
    if n == 0 {
        return Ok(());
    }

    let request = String::from_utf8_lossy(&buf[..n]);
    let request_line = request.lines().next().unwrap_or("");

    // Only support GET /rtp/IP:PORT
    let addr_path = request_line
        .strip_prefix("GET /rtp/")
        .and_then(|s| s.split_whitespace().next())
        .unwrap_or("");

    let (multicast_ip_str, port_str) = match addr_path.split_once(':') {
        Some((ip, port)) => (ip, port),
        None => {
            client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")?;
            return Ok(());
        }
    };

    // Parse IP and port
    let multicast_ip: Ipv4Addr = match multicast_ip_str.parse() {
        Ok(ip) => ip,
        Err(_) => {
            client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")?;
            return Ok(());
        }
    };

    let port: u16 = match port_str.split_whitespace().next().and_then(|s| s.trim_end_matches(" HTTP/1.1").parse().ok()) {
        Some(p) => p,
        None => {
            client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")?;
            return Ok(());
        }
    };

    // Send HTTP 200 response headers
    let headers = b"HTTP/1.1 200 OK\r\n\
                   Content-Type: video/mp2t\r\n\
                   Connection: keep-alive\r\n\
                   Cache-Control: no-cache\r\n\
                   X-Forwarded-By: OmniIPTV-Engine/1.0\r\n\r\n";
    client.write_all(headers)?;

    let client_fd = client.as_raw_fd();

    // Create and join multicast socket
    let udp_fd = create_multicast_socket(multicast_ip, port)?;

    // Run splice forward
    let result = splice_forward(udp_fd, client_fd);

    unsafe { libc::close(udp_fd); }
    result
}

/// Create a UDP socket and join the multicast group.
fn create_multicast_socket(multicast_ip: Ipv4Addr, port: u16) -> io::Result<libc::c_int> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    // Bind to INADDR_ANY:port (not the multicast IP — avoids source addr mismatch issues)
    let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sin.sin_family = libc::AF_INET as libc::sa_family_t;
    sin.sin_port = port.to_be();
    sin.sin_addr.s_addr = libc::INADDR_ANY;

    if unsafe {
        libc::bind(fd, &sin as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t)
    } < 0 {
        let e = io::Error::last_os_error();
        unsafe { libc::close(fd); }
        return Err(e);
    }

    // Join multicast group
    let imr_multiaddr = libc::in_addr { s_addr: u32::from(multicast_ip).to_be() };
    let mreq = libc::ip_mreq {
        imr_multiaddr,
        imr_interface: libc::in_addr { s_addr: libc::INADDR_ANY },
    };
    if unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_ADD_MEMBERSHIP,
            &mreq as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::ip_mreq>() as libc::socklen_t,
        )
    } < 0 {
        let e = io::Error::last_os_error();
        unsafe { libc::close(fd); }
        return Err(e);
    }

    // Set SO_RCVBUF = 16MB
    let rcvbuf: libc::c_int = (16 * 1024 * 1024) as libc::c_int;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &rcvbuf as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };

    // Set non-blocking for the recv loop
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }

    info!("Multicast join: {}:{}", multicast_ip, port);
    Ok(fd)
}

/// Zero-copy splice forward: UDP fd → pipe → TCP fd.
/// All data stays in kernel space — zero memory copies per packet.
fn splice_forward(udp_fd: libc::c_int, tcp_fd: libc::c_int) -> io::Result<()> {
    // Create pipe
    let mut pipe_fds = [0i32, 0i32];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];

    // Set non-blocking on pipe ends
    set_nonblock(read_fd).ok();
    set_nonblock(write_fd).ok();

    loop {
        // splice: UDP → pipe
        let n = unsafe {
            libc::splice(
                udp_fd,
                ptr::null_mut(),
                write_fd,
                ptr::null_mut(),
                65536,
                libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
            )
        };

        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                continue;
            }
            break;
        }
        if n == 0 {
            // EOF: UDP source stopped
            break;
        }

        // splice: pipe → TCP (drain the pipe fully)
        let mut sent: isize = 0;
        while sent < n {
            let m = unsafe {
                libc::splice(
                    read_fd,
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
                    continue;
                }
                // TCP closed — clean up and return
                unsafe { libc::close(read_fd); libc::close(write_fd); }
                return Ok(());
            }
            if m == 0 {
                unsafe { libc::close(read_fd); libc::close(write_fd); }
                return Ok(());
            }
            sent += m;
        }
    }

    unsafe {
        libc::close(read_fd);
        libc::close(write_fd);
    }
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

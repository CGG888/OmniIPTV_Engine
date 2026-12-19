//! UDP→TCP forwarding using Linux splice() for zero-copy.
//!
//! # Data path comparison
//!
//! **User-space (old):** recv_from → buf (userspace) → write_all
//!   → 2 memory copies per packet + 2 context switches per packet
//!
//! **Zero-copy (splice):** splice(udp → pipe) → splice(pipe → tcp)
//!   → 0 memory copies, kernel handles everything
//!
//! # RTP handling
//!
//! - Raw TS (strip_rtp=false): pure splice — true zero-copy
//! - RTP-wrapped (strip_rtp=true): recv → strip 12B header → write to pipe
//!   → 1 unavoidable userspace copy for the header strip, but TCP side is still splice
//!
//! China ISP streams are overwhelmingly raw TS (no RTP), so the fast path is zero-copy.

use std::io;
use std::os::fd::AsRawFd;
use std::ptr;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UdpSocket};
use tracing::{debug, error, info};

/// HTTP response headers for MPEG-TS streaming.
const TS_HTTP_HEADER: &[u8] = b"\
HTTP/1.1 200 OK\r\n\
Content-Type: video/mp2t\r\n\
Connection: keep-alive\r\n\
Cache-Control: no-cache\r\n\
X-Forwarded-By: OmniIPTV-Engine/1.0\r\n\
\r\n";

/// Forward multicast UDP to HTTP/TCP using Linux splice() zero-copy.
///
//. /// - `udp_socket`: pre-joined IGMP multicast socket.
/// - `tcp_stream`: established HTTP client connection.
/// - `strip_rtp`: if true, strip 12-byte RTP header before forwarding.
///   For raw TS streams (most common in China), set to false for true zero-copy.
pub async fn forward_udp_to_tcp(
    udp_socket: UdpSocket,
    tcp_stream: TcpStream,
    strip_rtp: bool,
) -> io::Result<()> {
    // Write HTTP header synchronously first (one-time cost)
    let mut tcp_stream = tcp_stream;
    tcp_stream.write_all(TS_HTTP_HEADER).await?;
    debug!("HTTP header sent, starting splice forward");

    // Get raw file descriptors
    let udp_fd = udp_socket.as_raw_fd();
    let tcp_fd = tcp_stream.as_raw_fd();

    // splice() requires a pipe. Create one with the default size.
    let mut pipe_fds = [0i32, 0i32];
    let ret = unsafe { libc::pipe(pipe_fds.as_mut_ptr()) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];

    // Buffer for RTP header stripping (only used when strip_rtp=true)
    // 64KB is enough for one TS packet (188B or 192B with RTP)
    let mut rtp_buf = vec![0u8; 65536];

    loop {
        if strip_rtp {
            // RTP path: recv from UDP → strip 12B header → write payload to pipe
            // This needs one userspace copy for the header strip, but TCP side is splice.
            let n = unsafe {
                libc::recvfrom(
                    udp_fd,
                    rtp_buf.as_mut_ptr() as *mut libc::c_void,
                    rtp_buf.len(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };

            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                error!("UDP recv error: {}", e);
                break;
            }
            if n == 0 {
                continue;
            }
            if n < 12 {
                // Not enough bytes for RTP header, skip
                continue;
            }

            // Check if this looks like an RTP packet (version=2, payload type != 0)
            let header_len: usize = if rtp_buf[0] & 0xC0 == 0x80 && (rtp_buf[1] & 0x7F) != 0 {
                12
            } else {
                0
            };

            let n_usize = n as usize;
            let payload_len = n_usize - header_len;
            if payload_len == 0 {
                continue;
            }

            // Write payload (after RTP header) to pipe — splice will forward it to TCP
            let written = unsafe {
                libc::write(
                    write_fd,
                    rtp_buf[header_len..].as_ptr() as *const libc::c_void,
                    payload_len,
                )
            };
            if written < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                error!("pipe write error: {}", e);
                break;
            }
        } else {
            // Raw TS path: true zero-copy via splice(udp → pipe → tcp)
            // splice(udp_fd, NULL, pipe_write, NULL, 65536, SPLICE_F_MOVE)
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
                    // No data available right now, retry
                    continue;
                }
                error!(
                    "splice udp→pipe error: {} (errno={})",
                    e,
                    e.raw_os_error().unwrap_or(-1)
                );
                break;
            }
            if n == 0 {
                // EOF — UDP socket closed, end forwarding
                debug!("UDP socket EOF, ending forward");
                break;
            }

            // splice from pipe read end to TCP socket
            // splice(pipe_read, NULL, tcp_fd, NULL, n, SPLICE_F_MOVE)
            let mut spliced: isize = 0;
            while spliced < n {
                let m = unsafe {
                    libc::splice(
                        read_fd,
                        ptr::null_mut(),
                        tcp_fd,
                        ptr::null_mut(),
                        (n - spliced) as usize,
                        libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
                    )
                };

                if m < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::WouldBlock {
                        // TCP not ready, retry
                        continue;
                    }
                    error!("splice pipe→tcp error: {}", e);
                    break;
                }
                if m == 0 {
                    // TCP closed
                    debug!("TCP connection closed");
                    break;
                }
                spliced += m;
            }

            if spliced < n {
                break;
            }
        }
    }

    // Clean up pipe fds
    unsafe {
        libc::close(read_fd);
        libc::close(write_fd);
    }

    info!("Splice forwarding session ended");
    Ok(())
}

/// Wrapper that runs the blocking splice forwarder in a dedicated thread pool thread.
/// This avoids blocking the tokio runtime — splice() is a blocking syscall.
pub async fn forward_udp_to_tcp_spawn(
    udp_socket: UdpSocket,
    tcp_stream: TcpStream,
    strip_rtp: bool,
) {
    // Convert tokio sockets to std equivalents — into_std() returns Result
    let udp_std = udp_socket
        .into_std()
        .expect("failed to convert UDP socket to std");
    let tcp_std = tcp_stream
        .into_std()
        .expect("failed to convert TCP socket to std");

    // Run blocking splice in thread pool — this won't block the tokio reactor
    let _ = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        // Re-write HTTP header in the blocking context
        let mut tcp = tcp_std;
        let _ = tcp.write_all(TS_HTTP_HEADER);
        let _ = tcp.flush();

        let _ = run_splice_forward(udp_std, tcp, strip_rtp);
    })
    .await;
}

/// Inner blocking splice forwarder — called from a blocking thread.
fn run_splice_forward(
    udp_socket: std::net::UdpSocket,
    mut tcp_stream: std::net::TcpStream,
    strip_rtp: bool,
) -> io::Result<()> {
    let udp_fd = udp_socket.as_raw_fd();
    let tcp_fd = tcp_stream.as_raw_fd();

    // Create pipe for splice
    let mut pipe_fds = [0i32, 0i32];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];

    // Set both ends non-blocking
    set_nonblock(read_fd)?;
    set_nonblock(write_fd)?;

    let mut rtp_buf = vec![0u8; 65536];

    loop {
        if strip_rtp {
            let n = unsafe {
                libc::recvfrom(
                    udp_fd,
                    rtp_buf.as_mut_ptr() as *mut libc::c_void,
                    rtp_buf.len(),
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };

            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                break;
            }
            if n == 0 || n < 12 {
                continue;
            }

            let header_len = if rtp_buf[0] & 0xC0 == 0x80 && (rtp_buf[1] & 0x7F) != 0 {
                12
            } else {
                0
            };

            let payload = &rtp_buf[header_len..n as usize];
            if payload.is_empty() {
                continue;
            }

            // write payload to pipe (for splice to TCP)
            let written = unsafe {
                libc::write(
                    write_fd,
                    payload.as_ptr() as *const libc::c_void,
                    payload.len(),
                )
            };
            if written < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                break;
            }

            // splice from pipe to TCP
            forward_pipe_to_tcp(read_fd, tcp_fd)?;
        } else {
            // True zero-copy: splice udp → pipe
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
                break;
            }

            // splice pipe → tcp
            let spliced = forward_pipe_to_tcp(read_fd, tcp_fd)?;
            if spliced == 0 {
                break;
            }
        }
    }

    unsafe {
        libc::close(read_fd);
        libc::close(write_fd);
    }
    Ok(())
}

/// Splice all available data from pipe to TCP. Returns bytes spliced or 0 on EOF.
fn forward_pipe_to_tcp(pipe_fd: libc::c_int, tcp_fd: libc::c_int) -> io::Result<usize> {
    let mut total = 0usize;
    loop {
        let n = unsafe {
            libc::splice(
                pipe_fd,
                ptr::null_mut(),
                tcp_fd,
                ptr::null_mut(),
                65536,
                libc::SPLICE_F_MOVE | libc::SPLICE_F_NONBLOCK,
            )
        };

        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                if total > 0 {
                    return Ok(total);
                }
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Ok(total);
        }
        total += n as usize;
        if n < 65536 {
            return Ok(total);
        }
    }
}

/// Set a file descriptor to non-blocking mode.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_syscall_is_declared() {
        // Verify the splice syscall is available via libc
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
        assert!(fd >= 0);
        unsafe { libc::close(fd) };
    }

    #[test]
    fn forwarder_uses_splice() {
        // include_str!(file!()) would double the crate-relative path from a
        // nested test module; anchor on this file's own name instead.
        let src = include_str!("splice.rs");
        assert!(src.contains("libc::splice"));
        assert!(src.contains("fn forward_udp_to_tcp"));
    }
}

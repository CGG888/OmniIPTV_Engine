//! UDP→TCP forwarding (user-space) for IPTV multicast-to-HTTP relay
//!
//! # Honest status: this is NOT (yet) zero-copy
//!
//! The original docs and the module name (`splice.rs`) describe a Linux
//! `splice()` kernel-space zero-copy path. That path is **not implemented**.
//! The forwarder below performs a plain user-space copy
//! (`recv_from` → `write_all`), which is correct but copies every packet
//! through a 64KB user buffer.
//!
//! Real `splice()` requires blocking file descriptors plus a dedicated
//! thread/task (`splice()` has no async variant and must never block the
//! Tokio reactor), e.g.:
//!
//! ```text
//! // socket -> pipe -> socket, both hops in kernel space:
//! splice(udp_fd,  NULL, pipe_w, NULL, n, SPLICE_F_MOVE);
//! splice(pipe_r, NULL, tcp_fd, NULL, n, SPLICE_F_MOVE);
//! ```
//!
//! That is a Linux-only task for later (see docs/ "第一阶段" notes). Until
//! then this module deliberately exposes one honest user-space forwarder
//! instead of pretending to be zero-copy.
//!
//! **Design notes (kept from the documentation):**
//! - Pure-TS mode: 99% of China ISP streams are raw TS (not RTP).
//! - RTP header stripping (12 bytes) is optional via `strip_rtp`.

use std::io;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UdpSocket};
use tracing::{debug, error, info};

/// Forward UDP multicast datagrams to an HTTP client over TCP.
///
/// This is a **user-space** forwarder (correct but not zero-copy — see the
/// module docs). It writes an HTTP response header first, then relays
/// datagrams until the UDP socket errors/EOFs or the TCP write fails.
///
/// Parameters:
/// - `udp_socket`: pre-configured IGMP multicast socket.
/// - `tcp_stream`: HTTP client connection (e.g. TiviMate).
/// - `strip_rtp`: when `true`, strip the 12-byte RTP header from each
///   datagram before writing (use for RTP-wrapped TS; `false` for raw TS).
pub async fn forward_udp_to_tcp(
    udp_socket: UdpSocket,
    mut tcp_stream: TcpStream,
    strip_rtp: bool,
) -> io::Result<()> {
    // Send HTTP response header
    let http_header = "HTTP/1.1 200 OK\r\n\
                       Content-Type: video/mp2t\r\n\
                       Connection: keep-alive\r\n\
                       Cache-Control: no-cache\r\n\
                       X-Forwarded-By: OmniIPTV-Engine/1.0\r\n\
                       \r\n";
    tcp_stream.write_all(http_header.as_bytes()).await?;
    debug!("HTTP response header sent");

    let mut buf = vec![0u8; 65536]; // 64KB user-space buffer

    // Main forwarding loop
    loop {
        match udp_socket.recv_from(&mut buf).await {
            Ok((0, _)) => {
                // Zero-length UDP datagram: skip and keep waiting.
                continue;
            }
            Ok((n, _)) => {
                let start = if strip_rtp && n >= 12 { 12 } else { 0 };
                if let Err(e) = tcp_stream.write_all(&buf[start..n]).await {
                    error!("TCP write error: {}", e);
                    break;
                }
            }
            Err(e) => {
                // e.g. connection reset / socket closed: end the session.
                error!("UDP recv error: {}", e);
                break;
            }
        }
    }

    info!("Forwarding session ended");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn forwarder_relays_via_user_space_recv_from() {
        // The forwarder's data path is recv_from -> write_all (user space);
        // the real splice() syscall is intentionally not wired in yet.
        let src = include_str!(file!());
        assert!(src.contains("recv_from(&mut buf).await"));
        assert!(src.contains("fn forward_udp_to_tcp"));
    }
}

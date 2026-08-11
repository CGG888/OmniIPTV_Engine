//! Linux splice() zero-copy forwarding module
//!
//! Implements kernel-space zero-copy data transfer using Linux's splice() syscall.
//!
//! **Key Design Decisions (from Documentation):**
//! - Pipe capacity: 64KB → 1MB (handle 4K high-bandwidth)
//! - RAII: Use OwnedFd to prevent FD leaks
//! - Pure TS mode: 99% of China ISP use raw TS (not RTP)

use nix::fcntl::{fcntl, FcntlArg, splice, SpliceFFlags};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::io::{FromRawFd, IntoRawFd};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::io::unix::AsyncFd;
use tokio::net::{TcpStream, UdpSocket};
use tracing::{debug, error, info, warn};

use crate::Error;

/// RAII-protected kernel pipe wrapper
///
/// Automatically closes both file descriptors when dropped,
/// preventing FD leaks from early returns or errors.
struct SafePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl SafePipe {
    /// Creates a new pipe with 1MB buffer capacity
    fn new() -> nix::Result<Self> {
        let (r, w) = nix::unistd::pipe()?;

        // Convert raw fds to OwnedFd for automatic cleanup (RAII)
        let read_fd = unsafe { OwnedFd::from_raw_fd(r) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(w) };

        // Expand pipe capacity to 1MB (default is only 64KB)
        // This prevents EAGAIN errors under high-bandwidth 4K streams
        let _ = fcntl(w.as_raw_fd(), FcntlArg::F_SETPIPE_SZ(1024 * 1024));

        Ok(Self { read_fd, write_fd })
    }

    #[inline]
    fn read_fd(&self) -> std::os::fd::RawFd {
        self.read_fd.as_raw_fd()
    }

    #[inline]
    fn write_fd(&self) -> std::os::fd::RawFd {
        self.write_fd.as_raw_fd()
    }
}

/// Zero-copy forwarder main entry point
///
/// Performs kernel-space data transfer from UDP multicast to TCP client.
/// This function never copies data into user-space memory.
///
/// **Parameters:**
/// - `udp_socket`: Pre-configured IGMP multicast socket
/// - `tcp_stream`: HTTP client connection (e.g., TiviMate)
/// - `is_rtp`: Whether to strip 12-byte RTP header (usually false for China)
///
/// **Note:** For China ISPs, 99% use pure TS streams, so `is_rtp=false` is recommended.
pub async fn zero_copy_forward(
    udp_socket: UdpSocket,
    mut tcp_stream: TcpStream,
    is_rtp: bool,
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

    // Create RAII-protected pipe
    let pipe = SafePipe::new().map_err(|e| {
        error!("Failed to create pipe: {}", e);
        io::Error::new(io::ErrorKind::Other, format!("pipe creation failed: {}", e))
    })?;

    // Wrap file descriptors with Tokio AsyncFd
    let async_udp = AsyncFd::new(udp_socket.as_raw_fd()).map_err(|e| {
        error!("Failed to create AsyncFd for UDP: {}", e);
        io::Error::new(io::ErrorKind::Other, e)
    })?;
    let async_tcp = AsyncFd::new(tcp_stream.as_raw_fd()).map_err(|e| {
        error!("Failed to create AsyncFd for TCP: {}", e);
        io::Error::new(io::ErrorKind::Other, e)
    })?;

    // splice flags: non-blocking + hint to move pages instead of copy
    let flags = SpliceFFlags::SPLICE_F_NONBLOCK | SpliceFFlags::SPLICE_F_MOVE;

    // Main forwarding loop
    loop {
        // Step A: splice from UDP into pipe
        let mut udp_guard = async_udp.readable().await?;
        let spliced_in = match udp_guard.try_io(|inner| {
            splice(inner.as_raw_fd(), None, pipe.write_fd(), None, 65536, flags)
        }) {
            Ok(Ok(0)) => {
                info!("UDP socket EOF, stopping");
                break;
            }
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                error!("Splice in error: {}", e);
                return Err(e);
            }
            Err(_) => continue, // WouldBlock, yield and retry
        };

        // Step B: Handle RTP header stripping if needed
        // WARNING: This is almost never needed in China - 99% are pure TS streams
        let mut data_to_forward = spliced_in;
        if is_rtp && spliced_in > 12 {
            // Drop RTP header via read() to maintain TS alignment
            let mut dropped = 0;
            while dropped < 12 {
                match nix::unistd::read(pipe.read_fd(), &mut [0u8; 12][..]) {
                    Ok(n) => dropped += n,
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(e) => {
                        error!("Failed to drop RTP header: {}", e);
                        return Err(io::Error::new(io::ErrorKind::Other, e));
                    }
                }
            }
            data_to_forward = spliced_in - 12;
            if data_to_forward == 0 {
                continue;
            }
        }

        // Step C: splice from pipe to TCP
        let mut written = 0;
        while written < data_to_forward {
            let mut tcp_guard = async_tcp.writable().await?;
            match tcp_guard.try_io(|inner| {
                splice(pipe.read_fd(), None, inner.as_raw_fd(), None, data_to_forward - written, flags)
            }) {
                Ok(Ok(0)) => {
                    info!("Client disconnected");
                    return Ok(());
                }
                Ok(Ok(n)) => written += n,
                Ok(Err(e)) => {
                    error!("Splice out error: {}", e);
                    return Err(e);
                }
                Err(_) => {
                    tokio::task::yield_now().await;
                    continue;
                }
            }
        }
    }

    info!("Forwarding session ended");
    Ok(())
}

/// RTP mode fallback with user-space header stripping
///
/// Used when is_rtp=true. This is slower than pure splice but ensures
/// correct TS byte alignment when multiple UDP packets are batched.
pub async fn rtp_forward_userland(
    udp_socket: UdpSocket,
    mut tcp_stream: TcpStream,
) -> io::Result<()> {
    let http_header = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\n\r\n";
    tcp_stream.write_all(http_header.as_bytes()).await?;

    let mut buf = vec![0u8; 65536]; // 64KB buffer

    loop {
        let (n, _) = udp_socket.recv_from(&mut buf).await?;
        if n < 12 {
            continue; // Skip malformed packets
        }

        // Strip 12-byte RTP header in user space
        let ts_data = &buf[12..n];
        tcp_stream.write_all(ts_data).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_pipe_creation() {
        let pipe = SafePipe::new();
        assert!(pipe.is_ok());
        let pipe = pipe.unwrap();
        assert!(pipe.read_fd() >= 0);
        assert!(pipe.write_fd() >= 0);
        // SafePipe is dropped here, FD should be auto-closed
    }
}

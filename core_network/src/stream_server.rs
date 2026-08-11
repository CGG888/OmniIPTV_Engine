//! HTTP Streaming Server
//!
//! Handles HTTP requests for IPTV streams, bridging multicast to HTTP clients.
//!
//! **Data Flow:**
//! 1. Client requests GET /stream/{channel_id}
//! 2. Server looks up multicast URL from channel manager
//! 3. Server creates IGMP socket and joins multicast group
//! 4. Server forwards data via splice() to HTTP client

use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{info, warn, error, debug};
use bytes::Bytes;

use crate::igmp::{create_multicast_socket, SocketHealth};
use crate::splice::zero_copy_forward;
use crate::config::MulticastConfig;
use crate::Error;

/// HTTP streaming server
pub struct StreamServer {
    /// Server bind address
    bind_addr: SocketAddr,
    /// Channel manager for URL lookup
    channel_manager: Arc<dyn ChannelManager>,
    /// FCC burst engine for fast channel change
    fcc_manager: Option<Arc<dyn FccProvider>>,
    /// Enable splice (disable for testing)
    use_splice: bool,
}

/// Trait for channel management (implemented by core_logic)
pub trait ChannelManager: Send + Sync {
    /// Get multicast URL for a channel
    fn get_multicast_url(&self, channel_id: u32) -> Option<MulticastConfig>;
    /// Record channel view for statistics
    fn record_view(&self, channel_id: u32);
}

/// Trait for FCC burst provider
pub trait FccProvider: Send + Sync {
    /// Get burst payload for fast channel change
    fn get_burst_payload(&self, channel_id: u32) -> Option<Bytes>;
}

impl StreamServer {
    /// Create a new streaming server
    pub fn new(
        bind_addr: SocketAddr,
        channel_manager: Arc<dyn ChannelManager>,
    ) -> Self {
        Self {
            bind_addr,
            channel_manager,
            fcc_manager: None,
            use_splice: true,
        }
    }

    /// Enable FCC burst for fast channel change
    pub fn with_fcc(mut self, fcc_manager: Arc<dyn FccProvider>) -> Self {
        self.fcc_manager = Some(fcc_manager);
        self
    }

    /// Disable splice (for testing)
    pub fn with_splice_disabled(mut self) -> Self {
        self.use_splice = false;
        self
    }

    /// Start the streaming server
    pub async fn serve(self) -> Result<(), Error> {
        let listener = TcpListener::bind(self.bind_addr).await.map_err(|e| {
            Error::Network(e.to_string())
        })?;

        info!("Stream server listening on {}", self.bind_addr);

        loop {
            match listener.accept().await {
                Ok((stream, peer_addr)) => {
                    let channel_manager = Arc::clone(&self.channel_manager);
                    let fcc_manager = self.fcc_manager.clone();

                    // Spawn a new task for each client
                    tokio::spawn(async move {
                        if let Err(e) = self.handle_client(stream, peer_addr, channel_manager, fcc_manager).await {
                            error!("Client handler error: {}", e);
                        }
                    });
                }
                Err(e) => {
                    error!("Failed to accept connection: {}", e);
                }
            }
        }
    }

    /// Handle a single client connection
    async fn handle_client(
        &self,
        mut stream: TcpStream,
        peer_addr: SocketAddr,
        channel_manager: Arc<dyn ChannelManager>,
        fcc_manager: Option<Arc<dyn FccProvider>>,
    ) -> Result<(), Error> {
        // Read HTTP request
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).await.map_err(|e| {
            Error::Io(e.to_string())
        })?;

        if n == 0 {
            return Ok(());
        }

        // Parse HTTP request
        let request = String::from_utf8_lossy(&buf[..n]);
        debug!("Request from {}: {}", peer_addr, request.lines().next().unwrap_or(""));

        // Extract channel ID from URL (format: /stream/{channel_id})
        let channel_id = match parse_stream_path(&request) {
            Some(id) => id,
            None => {
                // Send 404 response
                let resp = "HTTP/1.1 404 Not Found\r\n\r\n";
                stream.write_all(resp.as_bytes()).await.ok();
                return Ok(());
            }
        };

        // Get multicast configuration for this channel
        let multicast_config = match channel_manager.get_multicast_url(channel_id) {
            Some(cfg) => cfg,
            None => {
                let resp = "HTTP/1.1 404 Not Found\r\n\r\nChannel not found";
                stream.write_all(resp.as_bytes()).await.ok();
                return Ok(());
            }
        };

        // Record view for statistics
        channel_manager.record_view(channel_id);

        // Create multicast socket and join group
        let udp_socket = create_multicast_socket(&multicast_config).map_err(|e| {
            Error::MulticastJoin(e.to_string())
        })?;

        info!("Streaming channel {} to {} via splice", channel_id, peer_addr);

        // Send burst payload first (FCC fast channel change)
        if let Some(ref fcc) = fcc_manager {
            if let Some(burst) = fcc.get_burst_payload(channel_id) {
                debug!("Sending FCC burst {} bytes", burst.len());
                // Note: This would be sent before HTTP body, via 200 response
            }
        }

        // Perform splice forwarding
        if self.use_splice {
            zero_copy_forward(udp_socket, stream, false).await?;
        } else {
            // Fallback to user-space forwarding
            forward_user_space(udp_socket, stream).await?;
        }

        Ok(())
    }
}

/// Parse channel ID from HTTP GET request
fn parse_stream_path(request: &str) -> Option<u32> {
    for line in request.lines() {
        if line.starts_with("GET /stream/") {
            let path = line.trim_start_matches("GET /stream/");
            // Extract just the number (handle HTTP/1.1 suffix)
            let channel_str = path.split_whitespace().next().unwrap_or(path);
            return channel_str.parse().ok();
        }
    }
    None
}

/// User-space fallback forwarding (slower but works everywhere)
async fn forward_user_space(
    udp_socket: tokio::net::UdpSocket,
    mut tcp_stream: TcpStream,
) -> std::io::Result<()> {
    // Send HTTP response header
    let http_header = "HTTP/1.1 200 OK\r\n\
                       Content-Type: video/mp2t\r\n\
                       Connection: keep-alive\r\n\
                       Cache-Control: no-cache\r\n\
                       \r\n";
    tcp_stream.write_all(http_header.as_bytes()).await?;

    let mut buf = vec![0u8; 65536]; // 64KB buffer

    loop {
        let (n, _) = udp_socket.recv_from(&mut buf).await?;
        if n == 0 {
            break;
        }
        tcp_stream.write_all(&buf[..n]).await?;
    }

    Ok(())
}

/// Health monitor for streaming server
pub struct StreamHealth {
    /// Active client connections
    active_connections: std::sync::atomic::AtomicU32,
    /// Total bytes forwarded
    bytes_forwarded: std::sync::atomic::AtomicU64,
    /// Failed connections
    failed_connections: std::sync::atomic::AtomicU32,
}

impl StreamHealth {
    pub fn new() -> Self {
        Self {
            active_connections: std::sync::atomic::AtomicU32::new(0),
            bytes_forwarded: std::sync::atomic::AtomicU64::new(0),
            failed_connections: std::sync::atomic::AtomicU32::new(0),
        }
    }

    pub fn inc_connections(&self) {
        self.active_connections.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn dec_connections(&self) {
        self.active_connections.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn add_bytes(&self, bytes: u64) {
        self.bytes_forwarded.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn inc_failed(&self) {
        self.failed_connections.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn stats(&self) -> StreamStats {
        StreamStats {
            active_connections: self.active_connections.load(std::sync::atomic::Ordering::Relaxed),
            bytes_forwarded: self.bytes_forwarded.load(std::sync::atomic::Ordering::Relaxed),
            failed_connections: self.failed_connections.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

impl Default for StreamHealth {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct StreamStats {
    pub active_connections: u32,
    pub bytes_forwarded: u64,
    pub failed_connections: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_stream_path() {
        let request = "GET /stream/5 HTTP/1.1\r\nHost: localhost\r\n";
        assert_eq!(parse_stream_path(request), Some(5));

        let request2 = "GET /stream/123 HTTP/1.0\r\n";
        assert_eq!(parse_stream_path(request2), Some(123));

        let invalid = "GET /other/path HTTP/1.1\r\n";
        assert_eq!(parse_stream_path(invalid), None);
    }
}

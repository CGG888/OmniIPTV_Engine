//! Multicast probe for source discovery
//!
//! Uses Raw Socket to scan and discover available multicast sources.

use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::net::UdpSocket;
use tracing::{info, warn};

use crate::config::MulticastConfig;

/// Discovered multicast source information
#[derive(Debug, Clone)]
pub struct DiscoveredSource {
    /// Multicast IP address
    pub multicast_ip: Ipv4Addr,
    /// UDP port
    pub port: u16,
    /// Detected bitrate (if measurable)
    pub bitrate_mbps: Option<u32>,
    /// Channel name (if detectable from stream)
    pub channel_name: Option<String>,
}

/// Multicast probe for scanning available sources
pub struct MulticastProbe {
    /// Timeout for each probe attempt
    timeout: Duration,
}

impl MulticastProbe {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    /// Probe a single multicast address to check if it's active
    pub async fn probe_single(
        &self,
        multicast_ip: Ipv4Addr,
        port: u16,
        bind_interface: Ipv4Addr,
    ) -> crate::Result<Option<DiscoveredSource>> {
        let config = MulticastConfig {
            multicast_ip,
            port,
            interface_ip: bind_interface,
            interface_name: None,
            recv_buffer_size: 1024 * 1024, // 1MB for probing
            multicast_ttl: 64,
        };

        let socket = match crate::igmp::create_multicast_socket(&config) {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    "Failed to create socket for {}:{}: {}",
                    multicast_ip, port, e
                );
                return Ok(None);
            }
        };

        // Set a receive timeout
        let std_socket = socket.into_std()?;
        std_socket.set_read_timeout(Some(self.timeout))?;
        let udp_socket = UdpSocket::from_std(std_socket)?;

        // Try to receive a packet within the timeout
        let mut buf = [0u8; 188]; // Standard TS packet size
        match tokio::time::timeout(self.timeout, udp_socket.recv_from(&mut buf)).await {
            Ok(Ok((_size, _addr))) => {
                info!("Discovered active source: {}:{}", multicast_ip, port);
                Ok(Some(DiscoveredSource {
                    multicast_ip,
                    port,
                    bitrate_mbps: None, // TODO: measure actual bitrate
                    channel_name: None, // TODO: parse PAT/PMT for channel name
                }))
            }
            Ok(Err(e)) => {
                // No data received (expected for inactive sources)
                Ok(None)
            }
            Err(_) => {
                // Timeout - no source at this address
                Ok(None)
            }
        }
    }

    /// Scan a range of multicast addresses
    pub async fn scan_range(
        &self,
        start_ip: Ipv4Addr,
        end_ip: Ipv4Addr,
        port: u16,
        bind_interface: Ipv4Addr,
    ) -> Vec<DiscoveredSource> {
        let mut results = Vec::new();

        let start_u32 = u32::from(start_ip);
        let end_u32 = u32::from(end_ip);

        for ip_u32 in start_u32..=end_u32 {
            let ip = Ipv4Addr::from(ip_u32);
            if let Ok(Some(source)) = self.probe_single(ip, port, bind_interface).await {
                results.push(source);
            }
        }

        results
    }
}

impl Default for MulticastProbe {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(500),
        }
    }
}

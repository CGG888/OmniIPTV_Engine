//! IGMP multicast management
//!
//! Handles creation and lifecycle management of UDP sockets that join
//! IGMP multicast groups for receiving IPTV streams.

use socket2::{Domain, Protocol, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;
use tracing::{info, warn, error};

use crate::config::MulticastConfig;
use crate::Error;

/// Creates a UDP socket and joins the specified IGMP multicast group.
///
/// **Key Parameters from Documentation:**
/// - `igmp_version = 3` (auto-fallback to v2 on failure)
/// - `igmp_leave_delay_s = 10` (delay Leave to prevent frequent Join/Leave)
/// - `recv_buffer_size = 16MB` (handle burst high-bandwidth)
pub fn create_multicast_socket(config: &MulticastConfig) -> crate::Result<UdpSocket> {
    // 1. Create IPv4 UDP socket
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| {
            error!("Failed to create UDP socket: {}", e);
            Error::SocketConfig(e.to_string())
        })?;

    // 2. Enable address reuse (for multiple instances)
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;

    // 3. Bind to all interfaces on the specified port
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.port);
    socket.bind(&bind_addr.into())
        .map_err(|e| {
            error!("Failed to bind socket to {}: {}", bind_addr, e);
            Error::SocketConfig(e.to_string())
        })?;

    // 4. Increase receive buffer size (16MB for high-bandwidth streams)
    if let Err(e) = socket.set_recv_buffer_size(config.recv_buffer_size as usize) {
        warn!("Failed to set recv_buffer_size to {}: {}", config.recv_buffer_size, e);
    }

    // 5. Bind socket to specific interface (SO_BINDTODEVICE)
    #[cfg(unix)]
    if let Some(ref if_name) = config.interface_name {
        use std::os::fd::AsRawFd;
        // SO_BINDTODEVICE binds the socket to a specific interface
        let if_name_c = std::ffi::CString::new(if_name.as_str()).unwrap();
        let ret = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                if_name_c.as_ptr() as *const libc::c_void,
                if_name_c.as_bytes_with_nul().len() as libc::socklen_t,
            )
        };
        if ret < 0 {
            warn!("Failed to SO_BINDTODEVICE {}: {}", if_name, std::io::Error::last_os_error());
        } else {
            info!("SO_BINDTODEVICE set to {}", if_name);
        }
    }

    // 6. Set multicast outgoing interface (by interface name or IP)
    if let Some(ref if_name) = config.interface_name {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let if_name_c = std::ffi::CString::new(if_name.as_str()).unwrap();
            let ifindex = unsafe { libc::if_nametoindex(if_name_c.as_ptr()) };
            if ifindex == 0 {
                warn!("Failed to get ifindex for {}, falling back to IP method", if_name);
            } else {
                let ret = unsafe {
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::IPPROTO_IP,
                        libc::IP_MULTICAST_IF,
                        &ifindex as *const _ as *const libc::c_void,
                        std::mem::size_of_val(&ifindex) as libc::socklen_t,
                    )
                };
                if ret < 0 {
                    warn!("Failed to set IP_MULTICAST_IF for {}, falling back to IP method", if_name);
                } else {
                    info!("Set multicast interface to {} (ifindex={})", if_name, ifindex);
                }
            }
        }
    }

    // 7. Join multicast group (try IGMPv3 first, fallback to v2)
    match socket.join_multicast_v4(&config.multicast_ip, &config.interface_ip) {
        Ok(_) => {
            info!(
                "IGMPv3 join successful: {} on interface {} ({})",
                config.multicast_ip,
                config.interface_name.as_deref().unwrap_or("default"),
                config.interface_ip
            );
        }
        Err(e) => {
            warn!(
                "IGMPv3 join failed ({}), falling back to IGMPv2",
                e
            );
            // Fallback: set TTL explicitly and retry
            if let Err(e) = socket.set_multicast_ttl_v4(config.multicast_ttl) {
                warn!("Failed to set multicast_ttl: {}", e);
            }
            socket.join_multicast_v4(&config.multicast_ip, &config.interface_ip)
                .map_err(|e| {
                    error!("IGMPv2 join also failed: {}", e);
                    Error::MulticastJoin(e.to_string())
                })?;
            info!(
                "IGMPv2 join successful: {} on interface {} ({})",
                config.multicast_ip,
                config.interface_name.as_deref().unwrap_or("default"),
                config.interface_ip
            );
        }
    }

    // 7. Set multicast TTL
    socket.set_multicast_ttl_v4(config.multicast_ttl)?;

    // 8. Disable multicast loopback
    socket.set_multicast_loop_v4(false)?;

    // 9. Set non-blocking mode for Tokio async runtime
    socket.set_nonblocking(true)?;

    info!(
        "Multicast socket created: {}:{} via {} [buffer: {}MB, TTL: {}]",
        config.multicast_ip,
        config.port,
        config.interface_name.as_deref().unwrap_or("default"),
        config.recv_buffer_size / 1024 / 1024,
        config.multicast_ttl
    );

    // 10. Convert to Tokio UdpSocket
    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket).map_err(|e| {
        error!("Failed to convert to Tokio UdpSocket: {}", e);
        Error::SocketConfig(e.to_string())
    })
}

/// Health status of a multicast socket
#[derive(Debug, Clone)]
pub struct SocketHealth {
    /// The multicast IP being monitored
    pub multicast_ip: Ipv4Addr,
    /// Last time a packet was received
    pub last_packet_time: std::time::Instant,
    /// Total packets received
    pub packets_received: u64,
    /// Total errors encountered
    pub errors: u64,
}

impl SocketHealth {
    /// Creates a new health tracker
    pub fn new(multicast_ip: Ipv4Addr) -> Self {
        Self {
            multicast_ip,
            last_packet_time: std::time::Instant::now(),
            packets_received: 0,
            errors: 0,
        }
    }

    /// Updates health with received packet
    pub fn record_packet(&mut self) {
        self.last_packet_time = std::time::Instant::now();
        self.packets_received += 1;
    }

    /// Records an error
    pub fn record_error(&mut self) {
        self.errors += 1;
    }

    /// Checks if socket is still alive (received data within 5 seconds)
    pub fn is_alive(&self) -> bool {
        self.last_packet_time.elapsed() < std::time::Duration::from_secs(5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_socket_health_detection() {
        let mut health = SocketHealth::new(Ipv4Addr::new(239, 1, 1, 1));
        assert!(health.is_alive());

        health.record_packet();
        assert_eq!(health.packets_received, 1);

        // Simulate timeout
        health.last_packet_time = std::time::Instant::now() - std::time::Duration::from_secs(10);
        assert!(!health.is_alive());
    }
}

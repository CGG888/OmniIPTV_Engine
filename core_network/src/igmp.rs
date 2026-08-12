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

// group_req structure for MCAST_JOIN_GROUP (RFC 3678)
#[repr(C)]
struct group_req {
    gr_interface: libc::c_uint,
    gr_group: libc::sockaddr_storage,
}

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

    // 2. Enable address reuse
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;

    // 3. Bind to INADDR_ANY
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.port);
    socket.bind(&bind_addr.into())
        .map_err(|e| {
            error!("Failed to bind socket to {}: {}", bind_addr, e);
            Error::SocketConfig(e.to_string())
        })?;

    // 5. Increase receive buffer size
    if let Err(e) = socket.set_recv_buffer_size(config.recv_buffer_size as usize) {
        warn!("Failed to set recv_buffer_size to {}: {}", config.recv_buffer_size, e);
    }

    // 6. Skip IP_MULTICAST_IF - SO_BINDTODEVICE already binds to eth2 (rtp2httpd approach)
    // IP_MULTICAST_IF can interfere with SO_BINDTODEVICE on some kernels

    // 7. Join multicast group using MCAST_JOIN_GROUP (Linux RFC 3678 modern API)
    // This works on interfaces without IP (like eth2) because it uses ifindex directly
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        let ifindex: libc::c_uint = if let Some(ref if_name) = config.interface_name {
            let if_name_c = std::ffi::CString::new(if_name.as_str()).unwrap();
            unsafe { libc::if_nametoindex(if_name_c.as_ptr()) }
        } else {
            0
        };

        // struct group_req { unsigned int gr_interface; sockaddr_storage gr_group; }
        let mut gr: group_req = unsafe { std::mem::zeroed() };
        gr.gr_interface = ifindex;

        // Set gr_group to sockaddr_in with multicast IP and port
        let sin = unsafe { &mut *(std::ptr::addr_of_mut!(gr.gr_group) as *mut libc::sockaddr_in) };
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = u16::to_be(config.port);
        sin.sin_addr.s_addr = std::net::Ipv4Addr::from(config.multicast_ip).into();

        let ret = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_IP,
                libc::MCAST_JOIN_GROUP,
                &gr as *const _ as *const libc::c_void,
                std::mem::size_of::<group_req>() as libc::socklen_t,
            )
        };

        if ret < 0 {
            let err = std::io::Error::last_os_error();
            error!("MCAST_JOIN_GROUP failed: {} (ifindex={})", err, ifindex);
            return Err(Error::MulticastJoin(err.to_string()));
        }

        info!(
            "Multicast join successful: {} on {} (ifindex={})",
            config.multicast_ip,
            config.interface_name.as_deref().unwrap_or("default"),
            ifindex
        );
    }

    #[cfg(not(unix))]
    {
        match socket.join_multicast_v4(&config.multicast_ip, &config.interface_ip) {
            Ok(_) => info!("Multicast join successful: {}", config.multicast_ip),
            Err(e) => {
                error!("Multicast join failed: {}", e);
                return Err(Error::MulticastJoin(e.to_string()));
            }
        }
    }

    // 8. Set multicast TTL
    socket.set_multicast_ttl_v4(config.multicast_ttl)?;

    // 9. Disable multicast loopback
    socket.set_multicast_loop_v4(false)?;

    // 10. Set non-blocking for Tokio
    socket.set_nonblocking(true)?;

    info!(
        "Multicast socket created: {}:{} via {} [buffer: {}MB, TTL: {}]",
        config.multicast_ip,
        config.port,
        config.interface_name.as_deref().unwrap_or("default"),
        config.recv_buffer_size / 1024 / 1024,
        config.multicast_ttl
    );

    // 11. Convert to Tokio UdpSocket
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

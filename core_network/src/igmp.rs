//! IGMP multicast management
//!
//! Handles creation and lifecycle management of UDP sockets that join
//! IGMP multicast groups for receiving IPTV streams.

use std::net::Ipv4Addr;
use tokio::net::UdpSocket;
use tracing::{info, warn, error};

use crate::config::MulticastConfig;
use crate::Error;

/// Resolve a network interface name (e.g. "eth2") to its IPv4 address.
/// Falls back to `INADDR_ANY` if the interface has no IPv4 address or an error occurs.
fn get_interface_ip(iface_name: &str) -> libc::in_addr_t {
    // # Safety: ifreq is POD (plain old data), zeroed-init is valid.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };

    // Copy interface name into ifr.ifr_name (up to IFNAMSIZ-1 bytes)
    let name_bytes = iface_name.as_bytes();
    let copy_len = name_bytes.len().min(libc::IFNAMSIZ as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(
            name_bytes.as_ptr(),
            ifr.ifr_name.as_mut_ptr() as *mut u8,
            copy_len,
        );
    }

    // Open a temporary datagram socket just for the ioctl
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if sock < 0 {
        return libc::INADDR_ANY;
    }

    // SIOCGIFADDR returns the address of the interface in ifr.ifr_addr
    let ret = unsafe {
        libc::ioctl(sock, libc::SIOCGIFADDR as libc::c_int, &mut ifr as *mut _ as *mut libc::c_void)
    };

    // # Safety: close() is always safe even on invalid fd
    unsafe { libc::close(sock) };

    if ret < 0 {
        warn!("SIOCGIFADDR failed for interface '{}': {}", iface_name, std::io::Error::last_os_error());
        return libc::INADDR_ANY;
    }

    // ifr.ifr_addr is stored in ifr_ifru union; cast to sockaddr_in to get sin_addr
    // # Safety: SIOCGIFADDR filled a sockaddr_in into ifr_ifru, this cast is valid
    let sin_addr = unsafe {
        &(*(&ifr.ifr_ifru as *const _ as *const libc::sockaddr_in)).sin_addr
    };
    sin_addr.s_addr
}

/// Creates a UDP socket and joins the specified IGMP multicast group.
///
/// Uses raw libc socket to avoid any interference from socket2 library
/// that could cause IP_ADD_MEMBERSHIP to fail with EINVAL.
pub fn create_multicast_socket(config: &MulticastConfig) -> crate::Result<UdpSocket> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;

        // 1. Create raw libc UDP socket (bypass socket2 entirely)
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            error!("Failed to create UDP socket: {}", err);
            return Err(Error::SocketConfig(err.to_string()));
        }

        // 2. Set SO_REUSEADDR
        let on: libc::c_int = 1;
        let ret = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                &on as *const _ as *const libc::c_void,
                std::mem::size_of_val(&on) as libc::socklen_t,
            )
        };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            error!("SO_REUSEADDR failed: {}", err);
            return Err(Error::SocketConfig(err.to_string()));
        }

        // 3. Set SO_RCVBUF (receive buffer size)
        let rcvbuf: libc::c_int = config.recv_buffer_size as libc::c_int;
        let ret = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                &rcvbuf as *const _ as *const libc::c_void,
                std::mem::size_of_val(&rcvbuf) as libc::socklen_t,
            )
        };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            warn!("SO_RCVBUF failed: {}", err);
            // Non-fatal, continue
        }

        // 4. Bind to multicast address:port
        let mut bind_sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        bind_sin.sin_family = libc::AF_INET as libc::sa_family_t;
        bind_sin.sin_port = config.port.to_be();
        bind_sin.sin_addr.s_addr = u32::from(config.multicast_ip).to_be();

        let ret = unsafe {
            libc::bind(
                fd,
                &bind_sin as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            error!("bind to {}:{} failed: {}", config.multicast_ip, config.port, err);
            return Err(Error::SocketConfig(err.to_string()));
        }

        // 5. Join multicast group using IP_ADD_MEMBERSHIP with ip_mreq (8 bytes)
        let mut mreq: libc::ip_mreq = unsafe { std::mem::zeroed() };
        mreq.imr_multiaddr.s_addr = u32::from(config.multicast_ip).to_be();

        // Resolve interface name to IP if specified; otherwise fall back to INADDR_ANY.
        // Using the correct unicast IP here is critical — INADDR_ANY lets the OS pick
        // the default interface, which may not be the one receiving the multicast stream.
        let iface_ip = config.interface_name
            .as_ref()
            .map(|n| get_interface_ip(n))
            .unwrap_or(libc::INADDR_ANY);
        mreq.imr_interface.s_addr = iface_ip;

        let ret = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_ADD_MEMBERSHIP,
                &mreq as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::ip_mreq>() as libc::socklen_t,
            )
        };

        if ret < 0 {
            let err = std::io::Error::last_os_error();
            error!(
                "IP_ADD_MEMBERSHIP failed for {}: {} (errno={})",
                config.multicast_ip,
                err,
                err.raw_os_error().unwrap_or(-1)
            );
            return Err(Error::MulticastJoin(err.to_string()));
        }

        info!(
            "Multicast join successful: {} on {}",
            config.multicast_ip,
            config.interface_name.as_deref().unwrap_or("default")
        );

        // 6. Set multicast TTL
        let ttl: libc::c_int = config.multicast_ttl as libc::c_int;
        let ret = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_MULTICAST_TTL,
                &ttl as *const _ as *const libc::c_void,
                std::mem::size_of_val(&ttl) as libc::socklen_t,
            )
        };
        if ret < 0 {
            warn!("IP_MULTICAST_TTL failed: {}", std::io::Error::last_os_error());
        }

        // 7. Disable multicast loopback
        let loop_: libc::c_int = 0;
        let ret = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_MULTICAST_LOOP,
                &loop_ as *const _ as *const libc::c_void,
                std::mem::size_of_val(&loop_) as libc::socklen_t,
            )
        };
        if ret < 0 {
            warn!("IP_MULTICAST_LOOP failed: {}", std::io::Error::last_os_error());
        }

        // 8. Set non-blocking
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        if flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }

        info!(
            "Multicast socket created: {}:{} via {} [buffer: {}MB, TTL: {}]",
            config.multicast_ip,
            config.port,
            config.interface_name.as_deref().unwrap_or("default"),
            config.recv_buffer_size / 1024 / 1024,
            config.multicast_ttl
        );

        // 9. Transfer ownership to std UdpSocket, then tokio
        let std_socket = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
        let tokio_socket = UdpSocket::from_std(std_socket)
            .map_err(|e| Error::SocketConfig(e.to_string()))?;

        Ok(tokio_socket)
    }

    #[cfg(not(unix))]
    {
        // Fallback for non-unix platforms using socket2
        use socket2::{Domain, Protocol, Socket, Type};
        use std::net::{IpAddr, SocketAddr};

        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
            .map_err(|e| Error::SocketConfig(e.to_string()))?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.port).into())
            .map_err(|e| Error::SocketConfig(e.to_string()))?;
        socket.join_multicast_v4(&config.multicast_ip, &config.interface_ip)
            .map_err(|e| Error::MulticastJoin(e.to_string()))?;
        socket.set_multicast_ttl_v4(config.multicast_ttl)?;
        socket.set_nonblocking(true)?;
        let std_socket: std::net::UdpSocket = socket.into();
        UdpSocket::from_std(std_socket)
            .map_err(|e| Error::SocketConfig(e.to_string()))
    }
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

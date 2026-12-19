//! IGMP multicast management
//!
//! Handles creation and lifecycle management of UDP sockets that join
//! IGMP multicast groups for receiving IPTV streams.

use std::net::Ipv4Addr;
use tokio::net::UdpSocket;
use tracing::{error, info, warn};

use crate::config::MulticastConfig;
use crate::Error;

/// IGMPv2 Membership Report (RFC 2236 §2.1).
const IGMP_V2_MEMBERSHIP_REPORT: u8 = 0x16;
/// Router Alert option (RFC 2113) — switches only hand an IGMP message to their
/// snooping path when it carries this option.
const IPOPT_ROUTER_ALERT: [u8; 4] = [148, 4, 0, 0];

/// Internet checksum (RFC 1071) over the 8-byte IGMP message.
fn igmp_checksum(pkt: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < pkt.len() {
        sum += u16::from_be_bytes([pkt[i], pkt[i + 1]]) as u32;
        i += 2;
    }
    if i < pkt.len() {
        sum += (pkt[i] as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Send an IGMPv2 Membership Report for `group` out through `iface`.
///
/// The kernel already reports the memberships *it* holds, but a switch that
/// prunes a group quickly only sees the reports that reach it — and the field
/// shows exactly that: one environment plays a group fine for hours, another
/// breaks after ~9-10 s (the same channel is fine there through rtp2httpd, which
/// sends its own reports: `--mcast-rejoin-interval`, raw socket + Router Alert).
/// Mirrored here: send a report right after joining and every
/// [`IGMP_REPORT_INTERVAL`] while the group is being served.
///
/// Needs `CAP_NET_RAW` (root, as the engine runs on OpenWrt); a failure is
/// reported once by the caller and is not fatal — the kernel's own IGMP still
/// covers environments that do not need this.
#[cfg(target_os = "linux")]
pub fn send_membership_report(group: Ipv4Addr, iface: Option<&str>) -> std::io::Result<()> {
    use std::os::fd::RawFd;

    /// `struct ip_mreqn` — lets the egress be pinned by interface *index* even
    /// when the interface has no usable address (PPPoE links report one, but the
    /// index is what the kernel actually uses).
    #[repr(C)]
    struct IpMreqn {
        imr_multiaddr: libc::in_addr,
        imr_address: libc::in_addr,
        imr_ifindex: libc::c_int,
    }

    let fd: RawFd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_IGMP) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let result = (|| -> std::io::Result<()> {
        unsafe {
            if libc::setsockopt(
                fd,
                libc::IPPROTO_IP,
                libc::IP_OPTIONS,
                IPOPT_ROUTER_ALERT.as_ptr() as *const libc::c_void,
                IPOPT_ROUTER_ALERT.len() as libc::socklen_t,
            ) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        if let Some(name) = iface.filter(|n| !n.trim().is_empty()) {
            if let Ok(cname) = std::ffi::CString::new(name) {
                let idx = unsafe { libc::if_nametoindex(cname.as_ptr()) };
                if idx != 0 {
                    let mreq = IpMreqn {
                        imr_multiaddr: libc::in_addr { s_addr: 0 },
                        imr_address: libc::in_addr { s_addr: 0 },
                        imr_ifindex: idx as libc::c_int,
                    };
                    unsafe {
                        libc::setsockopt(
                            fd,
                            libc::IPPROTO_IP,
                            libc::IP_MULTICAST_IF,
                            &mreq as *const _ as *const libc::c_void,
                            std::mem::size_of::<IpMreqn>() as libc::socklen_t,
                        );
                    }
                }
            }
        }
        let mut pkt = [0u8; 8];
        pkt[0] = IGMP_V2_MEMBERSHIP_REPORT;
        pkt[4..8].copy_from_slice(&u32::from(group).to_be_bytes());
        let csum = igmp_checksum(&pkt);
        pkt[2..4].copy_from_slice(&csum.to_be_bytes());

        let mut dest: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        dest.sin_family = libc::AF_INET as libc::sa_family_t;
        // RFC 2236 §3.7: reports go **to the group**, not to 224.0.0.2.
        dest.sin_addr.s_addr = u32::from(group).to_be();
        let sent = unsafe {
            libc::sendto(
                fd,
                pkt.as_ptr() as *const libc::c_void,
                pkt.len(),
                0,
                &dest as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if sent < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    unsafe { libc::close(fd) };
    result
}

/// Non-Linux stub (the engine only serves on Linux).
#[cfg(not(target_os = "linux"))]
pub fn send_membership_report(_group: Ipv4Addr, _iface: Option<&str>) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "IGMP requires Linux",
    ))
}

/// Creates a UDP socket and joins the specified IGMP multicast group.
///
/// Mirrors what rtp2httpd and other IPTV tools do:
/// - No SO_REUSEADDR (not needed for multicast)
/// - Bind to the multicast IP address (not INADDR_ANY)
/// - Use ip_mreqn with correct interface index
/// - No socket2, pure libc
pub fn create_multicast_socket(config: &MulticastConfig) -> crate::Result<UdpSocket> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;

        // 1. Create raw libc UDP socket
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, libc::IPPROTO_UDP) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            error!("Failed to create UDP socket: {}", err);
            return Err(Error::SocketConfig(err.to_string()));
        }

        // 2. Size SO_RCVBUF (uncapped where possible) and read back what the
        //    kernel actually granted — a plain request is clamped by
        //    `net.core.rmem_max` (~208 KB) and the shortfall is invisible
        //    otherwise.
        match crate::iface::set_socket_buffer(
            fd,
            crate::iface::BufferKind::Recv,
            config.recv_buffer_size,
        ) {
            Ok((got, forced)) => crate::iface::log_socket_buffer(
                &format!("multicast {}:{}", config.multicast_ip, config.port),
                crate::iface::BufferKind::Recv,
                config.recv_buffer_size,
                got,
                forced,
            ),
            Err(e) => warn!("SO_RCVBUF failed: {}", e),
        }

        // 3. Bind to the multicast IP address (NOT INADDR_ANY).
        // This is what allows the socket to receive multicast packets for this group.
        // rtp2httpd binds to the multicast IP.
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
            error!(
                "bind to {}:{} failed: {}",
                config.multicast_ip, config.port, err
            );
            return Err(Error::SocketConfig(err.to_string()));
        }

        // 4. Join multicast group using IP_ADD_MEMBERSHIP with ip_mreqn.
        // if_nametoindex lets us specify the interface by name even if it has no IP.
        let iface_index = config
            .interface_name
            .as_ref()
            .and_then(|n| {
                let idx = unsafe { libc::if_nametoindex(n.as_ptr() as *const libc::c_char) };
                if idx == 0 {
                    warn!(
                        "if_nametoindex failed for '{}': {}",
                        n,
                        std::io::Error::last_os_error()
                    );
                    None
                } else {
                    info!("Using interface '{}' (index {})", n, idx);
                    Some(idx)
                }
            })
            .unwrap_or(0);

        #[repr(C)]
        struct ip_mreqn {
            imr_multiaddr: libc::in_addr,
            imr_address: libc::in_addr,
            imr_ifindex: libc::c_int,
        }

        let mut mreqn = ip_mreqn {
            imr_multiaddr: libc::in_addr {
                s_addr: u32::from(config.multicast_ip).to_be(),
            },
            imr_address: libc::in_addr {
                s_addr: libc::INADDR_ANY,
            },
            imr_ifindex: iface_index as libc::c_int,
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
            let err = std::io::Error::last_os_error();
            error!(
                "IP_ADD_MEMBERSHIP failed for {} on iface '{}': {} (errno={})",
                config.multicast_ip,
                config.interface_name.as_deref().unwrap_or("(any)"),
                err,
                err.raw_os_error().unwrap_or(-1)
            );
            return Err(Error::MulticastJoin(err.to_string()));
        }

        info!(
            "Multicast join successful: {}:{} on {}",
            config.multicast_ip,
            config.port,
            config.interface_name.as_deref().unwrap_or("default")
        );

        // 5. Set multicast TTL (for outgoing, not strictly needed for receive)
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
            warn!(
                "IP_MULTICAST_TTL failed: {}",
                std::io::Error::last_os_error()
            );
        }

        // 6. Disable multicast loopback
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
            warn!(
                "IP_MULTICAST_LOOP failed: {}",
                std::io::Error::last_os_error()
            );
        }

        // 7. Set non-blocking for tokio compatibility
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

        // 8. Transfer to tokio
        let std_socket = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
        let tokio_socket =
            UdpSocket::from_std(std_socket).map_err(|e| Error::SocketConfig(e.to_string()))?;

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
        socket
            .bind(&SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.port).into())
            .map_err(|e| Error::SocketConfig(e.to_string()))?;
        socket
            .join_multicast_v4(&config.multicast_ip, &config.interface_ip)
            .map_err(|e| Error::MulticastJoin(e.to_string()))?;
        socket.set_multicast_ttl_v4(config.multicast_ttl)?;
        socket.set_nonblocking(true)?;
        let std_socket: std::net::UdpSocket = socket.into();
        UdpSocket::from_std(std_socket).map_err(|e| Error::SocketConfig(e.to_string()))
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

    /// The report must carry a checksum that verifies to 0xFFFF — a wrong one is
    /// silently ignored by every switch, which would look exactly like "our
    /// reports do nothing".
    #[test]
    fn membership_report_checksum_verifies() {
        let mut pkt = [0u8; 8];
        pkt[0] = IGMP_V2_MEMBERSHIP_REPORT;
        pkt[4..8].copy_from_slice(&u32::from(Ipv4Addr::new(239, 255, 42, 99)).to_be_bytes());
        let csum = igmp_checksum(&pkt);
        pkt[2..4].copy_from_slice(&csum.to_be_bytes());

        let mut sum: u32 = 0;
        for w in pkt.chunks_exact(2) {
            sum += u16::from_be_bytes([w[0], w[1]]) as u32;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        assert_eq!(sum, 0xFFFF, "IGMP checksum must verify");
        // 239.255.42.99 = 0xEFFF2A63 — checked by hand against RFC 2236 §4.
        assert_eq!(csum, 0xCF9C);
    }
}

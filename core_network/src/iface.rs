//! Linux network-interface helpers shared by the sockets that must leave
//! through a **named** interface instead of the routing table.
//!
//! Two callers depend on this:
//! * `web_api::upstream` — unicast HTTP/RTSP upstream sockets
//!   (`[network] unicast_interface`);
//! * [`crate::fcc`] — the FCC signaling/media UDP socket
//!   (`[network] fcc_interface`).
//!
//! Pinning order: `SO_BINDTODEVICE` first (exact, needs root or
//! `CAP_NET_RAW` — how the engine runs on OpenWrt), then a bind to the
//! interface's own IPv4 address for unprivileged deployments.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

/// How a socket ended up pinned to its interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pin {
    /// `SO_BINDTODEVICE` accepted (root / `CAP_NET_RAW`).
    Device,
    /// Fell back to binding the interface's own IPv4 address.
    Address,
}

/// First IPv4 address assigned to `name`, if any.
///
/// `None` on non-Linux or when the interface has no IPv4 address.
#[cfg(target_os = "linux")]
pub fn ipv4_of(name: &str) -> Option<Ipv4Addr> {
    if name.is_empty() {
        return None;
    }
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return None;
        }
        let mut found = None;
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
                let ifname = std::ffi::CStr::from_ptr(ifa.ifa_name);
                if ifname.to_bytes() == name.as_bytes()
                    && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET
                {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                    break;
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
        found
    }
}

/// Non-Linux stub (the engine only serves on Linux).
#[cfg(not(target_os = "linux"))]
pub fn ipv4_of(_name: &str) -> Option<Ipv4Addr> {
    None
}

/// Pin `socket` to `iface`, returning which mechanism was used.
///
/// The socket must not be connected/bound yet: the IPv4 fallback binds
/// `<iface-ip>:0` (ephemeral port), so callers read the port back with
/// `local_addr()` when they need it (the FCC request carries it).
#[cfg(target_os = "linux")]
pub fn pin_socket(socket: &socket2::Socket, iface: &str) -> io::Result<Pin> {
    match socket.bind_device(Some(iface.as_bytes())) {
        Ok(()) => Ok(Pin::Device),
        Err(e) => {
            let ip = ipv4_of(iface).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("cannot bind to interface '{iface}' ({e}) and it has no IPv4 address"),
                )
            })?;
            socket.bind(&SocketAddr::from(SocketAddrV4::new(ip, 0)).into())?;
            Ok(Pin::Address)
        }
    }
}

/// Non-Linux stub: interface pinning is Linux-only, and silently ignoring the
/// request would send traffic out the wrong interface on a multi-homed host.
#[cfg(not(target_os = "linux"))]
pub fn pin_socket(_socket: &socket2::Socket, iface: &str) -> io::Result<Pin> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("binding to interface '{iface}' requires Linux"),
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn loopback_has_an_ipv4_address() {
        assert_eq!(ipv4_of("lo"), Some(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn unknown_interface_has_no_address() {
        assert_eq!(ipv4_of("omniiptv-no-such-iface"), None);
        assert_eq!(ipv4_of(""), None);
    }

    #[test]
    fn pinning_the_loopback_interface_succeeds() {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .expect("udp socket");
        // Either mechanism is acceptable; both must leave the socket usable.
        let pin = pin_socket(&socket, "lo").expect("pin to lo");
        assert!(matches!(pin, Pin::Device | Pin::Address));
    }
}

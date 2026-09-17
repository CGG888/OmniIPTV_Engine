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

/// Which kernel buffer of a socket to size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    /// `SO_RCVBUF` — the multicast receive socket's queue.
    Recv,
    /// `SO_SNDBUF` — the client-facing TCP socket's queue.
    Send,
}

impl BufferKind {
    fn name(self) -> &'static str {
        match self {
            BufferKind::Recv => "SO_RCVBUF",
            BufferKind::Send => "SO_SNDBUF",
        }
    }

    fn plain(self) -> libc::c_int {
        match self {
            BufferKind::Recv => libc::SO_RCVBUF,
            BufferKind::Send => libc::SO_SNDBUF,
        }
    }

    /// The `*FORCE` variant, which bypasses `net.core.{r,w}mem_max` — the
    /// sysctl that otherwise caps every request at ~208 KB (measured on the
    /// WSL1 harness: a 16 MB request became 0.31 MB). Needs `CAP_NET_ADMIN`,
    /// which the engine has on OpenWrt (it runs as root).
    fn force(self) -> libc::c_int {
        match self {
            BufferKind::Recv => libc::SO_RCVBUFFORCE,
            BufferKind::Send => libc::SO_SNDBUFFORCE,
        }
    }
}

/// Size a socket buffer, trying `SO_*BUFFORCE` (uncapped) **instead of** the
/// plain option, and return what the kernel actually granted.
///
/// Returns `(effective_bytes, forced)`. Callers log the effective value: a
/// request for 16 MB that silently becomes 0.3 MB is the difference between
/// "a 300 ms stall costs nothing" and "it drops live packets", and it is
/// invisible unless it is read back.
///
/// The two options are mutually exclusive on purpose: the plain option caps the
/// request at `net.core.{r,w}mem_max`, so calling it after a successful FORCE
/// silently throws the uncapped value away.
#[cfg(target_os = "linux")]
pub fn set_socket_buffer(
    fd: std::os::fd::RawFd,
    kind: BufferKind,
    bytes: u32,
) -> io::Result<(u64, bool)> {
    let want = bytes as libc::c_int;
    let mut forced = false;
    unsafe {
        if libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            kind.force(),
            &want as *const _ as *const libc::c_void,
            std::mem::size_of_val(&want) as libc::socklen_t,
        ) == 0
        {
            forced = true;
        } else {
            // FORCE was refused (no CAP_NET_ADMIN, or a kernel without
            // `*BUFFORCE`): the plain option is the only mechanism, and the
            // kernel clamps it to `net.core.{r,w}mem_max`.
            //
            // It must NOT be called after a successful FORCE. Doing so
            // re-applies the sysctl cap and silently undoes the uncapped
            // value — which is exactly how the field log came to read
            // "asked 16 MB … only 0.34 MB (uncapped)", a self-contradicting
            // line that cost a 0.34 MB receive buffer (≈320 ms at 9.4 Mbps),
            // i.e. kernel-level loss on every FCC micro-burst.
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                kind.plain(),
                &want as *const _ as *const libc::c_void,
                std::mem::size_of_val(&want) as libc::socklen_t,
            );
        }
        let mut got: libc::c_int = 0;
        let mut len = std::mem::size_of_val(&got) as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            kind.plain(),
            &mut got as *mut _ as *mut libc::c_void,
            &mut len,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok((got.max(0) as u64, forced))
    }
}

/// Shared log line for [`set_socket_buffer`]: one place that says what was
/// asked for, what the kernel granted, and whether it was capped.
pub fn log_socket_buffer(what: &str, kind: BufferKind, asked: u32, got: u64, forced: bool) {
    let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
    if got >= (asked as u64) / 2 {
        tracing::info!(
            "{}: {} asked {} MB, effective {:.2} MB{}",
            what,
            kind.name(),
            asked / (1024 * 1024),
            mb(got),
            if forced { " (uncapped)" } else { "" }
        );
    } else {
        // This is the field-relevant case: a small buffer means any stall longer
        // than `buffer / bitrate` throws live packets away.
        let stall_ms = (got as f64 * 8.0 / 9_000_000.0 * 1000.0).round() as u64;
        // Two distinct failures, two distinct fixes: FORCE accepted means the
        // sysctl is irrelevant and only a privileged/older kernel (or a
        // userspace TCP stack such as lxcore) is holding the value down.
        let (cause, fix) = if forced {
            (
                "SO_*BUFFORCE accepted but the kernel still reports this",
                format!(
                    "raise net.core.{}_max anyway and check that the process is root \
                     (a userspace network stack may cap it regardless)",
                    if kind == BufferKind::Recv { "rmem" } else { "wmem" }
                ),
            )
        } else {
            (
                "capped by sysctl",
                format!(
                    "raise net.core.{}_max / run as root so SO_*BUFFORCE is permitted",
                    if kind == BufferKind::Recv { "rmem" } else { "wmem" }
                ),
            )
        };
        tracing::warn!(
            "{}: {} asked {} MB but the kernel granted only {:.2} MB ({}); a stall \
             longer than ~{} ms at 9 Mbps will drop live packets — {}",
            what,
            kind.name(),
            asked / (1024 * 1024),
            mb(got),
            cause,
            stall_ms.max(1),
            fix
        );
    }
}

/// Non-Linux stub: this engine only serves on Linux.
#[cfg(not(target_os = "linux"))]
pub fn set_socket_buffer(
    _fd: std::os::fd::RawFd,
    _kind: BufferKind,
    _bytes: u32,
) -> io::Result<(u64, bool)> {
    Ok((0, false))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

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
    fn socket_buffers_are_sized_and_read_back() {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .expect("udp socket");
        let (got, _forced) =
            set_socket_buffer(socket.as_raw_fd(), BufferKind::Recv, 4 * 1024 * 1024)
                .expect("size SO_RCVBUF");
        // Whatever the kernel granted (FORCE, sysctl cap, or lxcore's own idea of
        // a good answer), the readback must be a real, positive buffer size —
        // silently believing the request is what made small buffers invisible.
        assert!(got > 0, "effective receive buffer must be readable");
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

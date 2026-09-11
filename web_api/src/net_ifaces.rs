//! Host network-interface enumeration (Linux sysfs).
//!
//! Provides the interface list shown in the console's server/network editor
//! so `[network] multicast_interface` / `unicast_interface` can be picked from
//! the interfaces that actually exist on the device running the engine (the
//! engine, the IGMP join and the unicast upstream sockets all share the same
//! network namespace, so what sysfs reports is exactly what `if_nametoindex`
//! will resolve at join time).
//!
//! Data source: `/sys/class/net/<name>/` — directory per interface with
//! `operstate` (up/down/unknown), `flags` (hex, cf. `struct ifreq` bitmask in
//! `<linux/if.h>`), `type` (ARPHRD_*). The picker itself chooses by name, so
//! addresses are not part of the listing; [`ipv4_of`] reads them on demand
//! (getifaddrs) for the unprivileged egress fallback in `upstream`.
//!
//! Non-Linux targets (e.g. local Windows dev) compile fine and report an
//! empty list with `platform: "unsupported"` — the console then keeps the
//! plain-text fallback input.

/// A single network interface as reported by the host.
#[derive(Debug, Clone, serde::Serialize)]
pub struct NetIface {
    pub name: String,
    /// `operstate` == "up" (best-effort; false when unreadable).
    pub up: bool,
    /// Interface is the loopback device (`lo` / IFF_LOOPBACK).
    pub loopback: bool,
    /// Interface advertises IFF_MULTICAST.
    pub multicast: bool,
    /// Coarse device kind when derivable ("ethernet" / "ppp" / "other").
    pub kind: &'static str,
}

/// Whether this binary was built for Linux (only meaningful enumeration).
pub fn platform() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unsupported"
    }
}

/// Enumerate host interfaces from sysfs. Returns an empty vec on non-Linux or
/// when `/sys/class/net` is unreadable (never errors).
pub fn list() -> Vec<NetIface> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut out: Vec<NetIface> = Vec::new();
    for e in entries.flatten() {
        let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        out.push(read_iface(&name));
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// True when the named interface currently exists in this netns. On non-Linux
/// returns `true` (no sysfs to check against), so callers that gate on this
/// must combine it with the platform marker when they want hard validation.
pub fn exists(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if !cfg!(target_os = "linux") {
        return true;
    }
    std::path::Path::new("/sys/class/net").join(name).is_dir()
}

/// First IPv4 address assigned to `name`, if any.
///
/// Used as the fallback egress pin for unicast upstream sockets when
/// `SO_BINDTODEVICE` is not permitted (it needs root / `CAP_NET_RAW`): binding
/// the interface's own address gives the same egress choice unprivileged.
/// `None` on non-Linux or when the interface has no IPv4 address.
#[cfg(target_os = "linux")]
pub fn ipv4_of(name: &str) -> Option<std::net::Ipv4Addr> {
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
                    found = Some(std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                    break;
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
        found
    }
}

/// Non-Linux stub (the engine only serves on Linux; this keeps `cargo check`
/// on a dev host honest).
#[cfg(not(target_os = "linux"))]
pub fn ipv4_of(_name: &str) -> Option<std::net::Ipv4Addr> {
    None
}

fn read_iface(name: &str) -> NetIface {
    let base = std::path::Path::new("/sys/class/net").join(name);

    let up = std::fs::read_to_string(base.join("operstate"))
        .map(|s| s.trim() == "up")
        .unwrap_or(false);

    // flags is a bitmask; modern kernels print it as "0x..." hex, older ones
    // as bare decimal (e.g. 4099 == 0x1003). Distinguish by the prefix.
    let flags = std::fs::read_to_string(base.join("flags"))
        .ok()
        .and_then(|s| {
            let t = s.trim();
            if let Some(hex) = t.strip_prefix("0x") {
                u64::from_str_radix(hex, 16).ok()
            } else {
                t.parse::<u64>().ok()
            }
        })
        .unwrap_or(0);

    const IFF_UP: u64 = 1 << 0; // 0x1
    const IFF_LOOPBACK: u64 = 1 << 3; // 0x8
    const IFF_MULTICAST: u64 = 1 << 12; // 0x1000

    let loopback = name == "lo" || flags & IFF_LOOPBACK != 0;
    // An interface may be admin-up without operstate "up" (no carrier); prefer
    // the kernel flag when operstate was unreadable or says unknown.
    let up = up || (flags & IFF_UP != 0 && name != "lo");

    // Device kind from ARPHRD_ type (linux/if_arp.h): 1 = ether,
    // 512 = ppp, 772 = loopback, 65534 = none (tun).
    let kind = match std::fs::read_to_string(base.join("type"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        Some(1) => "ethernet",
        Some(512) => "ppp",
        Some(772) => "loopback",
        Some(65534) => "tunnel",
        _ => "other",
    };

    NetIface {
        name: name.to_string(),
        up,
        loopback,
        multicast: flags & IFF_MULTICAST != 0,
        kind,
    }
}

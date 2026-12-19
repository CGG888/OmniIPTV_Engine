//! Interface-scoped DNS for the operator portal capture.
//!
//! The engine runs **on the router**, so it resolves through whatever
//! `/etc/resolv.conf` says at that moment — a file other daemons own (dnsmasq
//! rewrites, Tailscale MagicDNS points it at `100.100.100.100`, a VPN client
//! installs its own resolver …). When that resolver is unreachable from the
//! router itself, `getaddrinfo` fails for **the engine only** (LAN clients keep
//! working because they talk to dnsmasq), and the operator handshake dies with
//! `error sending request for url (…)` — which says nothing about DNS.
//!
//! An interface row can therefore name its own resolver (`dns_server`, e.g. the
//! province's `202.96.128.166`), and every hostname of that capture is resolved
//! through it over the **same egress interface** as the HTTP traffic.
//!
//! A minimal UDP A/AAAA client is implemented in-tree instead of pulling a DNS
//! crate: it is one query per capture, and the musl cross build (WSL1 gate) is
//! noticeably sensitive to dependency growth.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Conventional DNS port used when the setting carries a bare address.
const DNS_PORT: u16 = 53;
/// How long one query waits for the answer before giving up.
const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const CLASS_IN: u16 = 1;
/// Largest UDP answer we accept (a plain A/AAAA answer never needs more).
const MAX_RESPONSE: usize = 1500;

/// A resolver pinned to one server (and optionally one egress interface).
pub struct PortalDns {
    server: SocketAddr,
    iface: Option<String>,
}

impl PortalDns {
    /// `raw` = `ip` | `ip:port`; `iface` (`pppoe-IPTV`, …) pins the query to the
    /// egress interface the portal is reachable over. Empty `iface` = routing
    /// table decides, which is what the plain mode has always done.
    pub fn new(raw: &str, iface: &str) -> Result<Self, String> {
        let server = parse_server(raw)?;
        let iface = iface.trim();
        Ok(Self {
            server,
            iface: (!iface.is_empty()).then(|| iface.to_string()),
        })
    }

    pub fn server(&self) -> SocketAddr {
        self.server
    }
}

impl Resolve for PortalDns {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let server = self.server;
        let iface = self.iface.clone();
        Box::pin(async move {
            // A literal address never needs a resolver; keep it on the fast path.
            if let Ok(ip) = host.parse::<IpAddr>() {
                return Ok(Box::new(std::iter::once(SocketAddr::new(ip, 0))) as Addrs);
            }
            let addrs = query_addresses(&host, server, iface.as_deref())
                .await
                .map_err(|e| -> BoxError {
                    Box::new(io::Error::new(
                        e.kind(),
                        format!("dns {server} 解析 {host} 失败：{e}"),
                    ))
                })?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// `ip` or `ip:port`. Hostnames are rejected: a resolver address that itself
/// needs resolving would put us back where we started.
pub fn parse_server(raw: &str) -> Result<SocketAddr, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("dns_server 为空".to_string());
    }
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = raw.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DNS_PORT));
    }
    Err(format!(
        "dns_server 格式错误（应为 IP 或 IP:端口，例如 202.96.128.166）：{raw}"
    ))
}

/// A then AAAA: the portal nodes are IPv4-only today, but a dual-stack ISP
/// answer must not fail the capture.
async fn query_addresses(
    host: &str,
    server: SocketAddr,
    iface: Option<&str>,
) -> io::Result<Vec<SocketAddr>> {
    let v4 = query_once(host, server, iface, TYPE_A).await?;
    if !v4.is_empty() {
        return Ok(v4);
    }
    query_once(host, server, iface, TYPE_AAAA).await
}

async fn query_once(
    host: &str,
    server: SocketAddr,
    iface: Option<&str>,
    qtype: u16,
) -> io::Result<Vec<SocketAddr>> {
    let id = next_query_id();
    let query = build_query(id, host, qtype)?;
    let socket = bind_udp(server, iface)?;
    socket.send_to(&query, server).await?;
    let mut buf = vec![0u8; MAX_RESPONSE];
    let deadline = tokio::time::Instant::now() + QUERY_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) => {
                // Anything not from the configured server (or not our query id)
                // is not an answer to this question: keep waiting.
                if from.ip() != server.ip() || response_id(&buf[..n]) != Some(id) {
                    continue;
                }
                return parse_response(&buf[..n], id);
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => break,
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{server} 在 {QUERY_TIMEOUT:?} 内无应答（检查 dns_server 与该网卡的连通性）"),
    ))
}

fn next_query_id() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static COUNTER: AtomicU16 = AtomicU16::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u16)
        .unwrap_or(0);
    nanos ^ seq.rotate_left(5) ^ 0x5A5A
}

/// UDP socket to `server`, pinned to `iface` when one is configured (this is
/// what makes the IPTV-egress resolver address reachable at all).
fn bind_udp(server: SocketAddr, iface: Option<&str>) -> io::Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Type};

    let domain = if server.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = socket2::Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    // `Pin::Device` keeps the socket unbound (SO_BINDTODEVICE), `Pin::Address`
    // already bound it to the interface's own IPv4 — binding again would fail
    // or, worse, silently move the query off the IPTV PVC.
    let pinned = pin_to_interface(&socket, iface)?;
    if !matches!(pinned, Some(omni_core_network::iface::Pin::Address)) {
        let local: SocketAddr = if server.is_ipv4() {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        };
        socket.bind(&local.into())?;
    }
    socket.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(socket.into())
}

#[cfg(target_os = "linux")]
fn pin_to_interface(
    socket: &socket2::Socket,
    iface: Option<&str>,
) -> io::Result<Option<omni_core_network::iface::Pin>> {
    match iface {
        Some(iface) => omni_core_network::iface::pin_socket(socket, iface).map(Some),
        None => Ok(None),
    }
}

/// Non-Linux stub: the interface pin is Linux-only. Development builds (Windows)
/// fall back to the routing table instead of failing the query.
#[cfg(not(target_os = "linux"))]
fn pin_to_interface(
    _socket: &socket2::Socket,
    iface: Option<&str>,
) -> io::Result<Option<omni_core_network::iface::Pin>> {
    let _ = iface;
    Ok(None)
}

/// DNS query for one name/record type (recursion desired, one question).
fn build_query(id: u16, host: &str, qtype: u16) -> io::Result<Vec<u8>> {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "空主机名"));
    }
    let mut out = Vec::with_capacity(32 + host.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // AN / NS / AR
    for label in host.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("非法 DNS 标签 `{label}`（主机名 {host}）"),
            ));
        }
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    if out.len() > 512 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("主机名过长：{host}"),
        ));
    }
    Ok(out)
}

fn u16_at(buf: &[u8], pos: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*buf.get(pos)?, *buf.get(pos + 1)?]))
}

fn response_id(buf: &[u8]) -> Option<u16> {
    u16_at(buf, 0)
}

/// Parse one answer message: `A`/`AAAA` records become socket addresses.
fn parse_response(buf: &[u8], id: u16) -> io::Result<Vec<SocketAddr>> {
    if buf.len() < 12 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "DNS 应答过短"));
    }
    if response_id(buf) != Some(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DNS 应答 ID 不匹配",
        ));
    }
    let flags = u16_at(buf, 2).unwrap_or(0);
    if flags & 0x8000 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DNS 应答未置 QR 位",
        ));
    }
    if flags & 0x0200 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DNS 应答被截断（TC），请改用支持 TCP 的解析器或缩小查询",
        ));
    }
    let rcode = flags & 0x000F;
    if rcode != 0 {
        let reason = match rcode {
            1 => "格式错误".to_string(),
            2 => "服务器失败".to_string(),
            3 => "域名不存在（NXDOMAIN）".to_string(),
            4 => "查询类型不支持".to_string(),
            5 => "服务器拒绝".to_string(),
            other => format!("错误码 {other}"),
        };
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("DNS 应答 {reason}"),
        ));
    }
    let qdcount = u16_at(buf, 4).unwrap_or(0) as usize;
    let ancount = u16_at(buf, 6).unwrap_or(0) as usize;
    let mut pos = 12usize;
    for _ in 0..qdcount {
        skip_name(buf, &mut pos)?;
        pos += 4; // QTYPE + QCLASS
        if pos > buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "DNS 问题段越界"));
        }
    }
    let mut addrs = Vec::new();
    for _ in 0..ancount {
        skip_name(buf, &mut pos)?;
        let rtype = u16_at(buf, pos)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "DNS 应答缺少类型"))?;
        let class = u16_at(buf, pos + 2)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "DNS 应答缺少类别"))?;
        let rdlen = u16_at(buf, pos + 8)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "DNS 应答缺少长度"))?
            as usize;
        pos += 10;
        let end = pos
            .checked_add(rdlen)
            .filter(|end| *end <= buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "DNS 应答记录越界"))?;
        if class == CLASS_IN && rtype == TYPE_A && rdlen == 4 {
            addrs.push(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(
                    buf[pos],
                    buf[pos + 1],
                    buf[pos + 2],
                    buf[pos + 3],
                )),
                0,
            ));
        } else if class == CLASS_IN && rtype == TYPE_AAAA && rdlen == 16 {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[pos..end]);
            addrs.push(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), 0));
        }
        // CNAME (and anything else) is skipped: the address records follow it in
        // the same answer section, so there is nothing to chase.
        pos = end;
    }
    Ok(addrs)
}

/// Skip one (possibly compressed) domain name.
fn skip_name(buf: &[u8], pos: &mut usize) -> io::Result<()> {
    loop {
        let len = *buf
            .get(*pos)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "DNS 域名越界"))?
            as usize;
        match len & 0xC0 {
            0x00 if len == 0 => {
                *pos += 1;
                return Ok(());
            }
            0x00 => *pos += 1 + len,
            // Compression pointer: two bytes and the name ends here.
            0xC0 => {
                *pos += 2;
                return Ok(());
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "DNS 域名标签类型非法",
                ))
            }
        }
        if *pos > buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "DNS 域名越界"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer_header(id: u16, qd: u16, an: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&0x8180u16.to_be_bytes()); // QR, RD, RA, NOERROR
        out.extend_from_slice(&qd.to_be_bytes());
        out.extend_from_slice(&an.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    fn question(name: &str) -> Vec<u8> {
        let mut q = build_query(0, name, TYPE_A).unwrap();
        q.drain(..12); // keep the encoded QNAME + QTYPE + QCLASS only
        q
    }

    fn a_record(owner: &str, ip: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        for label in owner.split('.').filter(|l| !l.is_empty()) {
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
        out.extend_from_slice(&[0, 1, 0, 1]); // A / IN
        out.extend_from_slice(&[0, 0, 0, 60]); // TTL
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&ip);
        out
    }

    #[test]
    fn parse_server_accepts_ip_and_ip_port() {
        assert_eq!(
            parse_server("202.96.128.166").unwrap().to_string(),
            "202.96.128.166:53"
        );
        assert_eq!(parse_server("202.96.128.166:5353").unwrap().port(), 5353);
        assert!(parse_server("dns.example.com").is_err());
        assert!(parse_server("  ").is_err());
    }

    #[test]
    fn build_query_encodes_labels_and_type() {
        let q = build_query(0x1234, "eds.iptv.gd.cn", TYPE_A).unwrap();
        assert_eq!(&q[..2], &[0x12, 0x34]);
        assert_eq!(&q[2..4], &[0x01, 0x00]);
        assert_eq!(&q[4..6], &[0x00, 0x01]);
        assert_eq!(q[12], 3); // "eds"
        assert_eq!(&q[13..16], b"eds");
        assert_eq!(q[16], 4); // "iptv"
        assert_eq!(&q[q.len() - 4..], &[0, 1, 0, 1]); // QTYPE A, QCLASS IN
    }

    #[test]
    fn parse_response_reads_a_record() {
        let mut msg = answer_header(7, 1, 1);
        msg.extend_from_slice(&question("eds.iptv.gd.cn"));
        msg.extend_from_slice(&a_record("eds.iptv.gd.cn", [125, 88, 46, 200]));
        let addrs = parse_response(&msg, 7).unwrap();
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].ip().to_string(), "125.88.46.200");
    }

    #[test]
    fn parse_response_skips_cname_before_address() {
        let mut msg = answer_header(9, 1, 2);
        msg.extend_from_slice(&question("portal.example"));
        // CNAME answer whose owner is a compression pointer to offset 12.
        msg.extend_from_slice(&[0xC0, 0x0C]);
        msg.extend_from_slice(&5u16.to_be_bytes()); // CNAME
        msg.extend_from_slice(&CLASS_IN.to_be_bytes());
        msg.extend_from_slice(&[0, 0, 0, 60]);
        let target = part_name("cdn.example");
        msg.extend_from_slice(&(target.len() as u16).to_be_bytes());
        msg.extend_from_slice(&target);
        msg.extend_from_slice(&a_record("cdn.example", [10, 0, 0, 1]));
        let addrs = parse_response(&msg, 9).unwrap();
        assert_eq!(addrs.len(), 1);
        assert_eq!(addrs[0].ip().to_string(), "10.0.0.1");
    }

    fn part_name(name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for label in name.split('.') {
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
        out
    }

    #[test]
    fn parse_response_reports_nxdomain_and_truncation() {
        let mut nx = answer_header(3, 1, 0);
        nx[3] = 0x83; // QR + RA + RCODE 3
        nx.extend_from_slice(&question("nope.example"));
        assert!(parse_response(&nx, 3).is_err());

        let mut tc = answer_header(4, 1, 0);
        tc[2] = 0x83;
        tc[3] = 0x80 | 0x02; // TC set
        tc.extend_from_slice(&question("big.example"));
        let err = parse_response(&tc, 4).unwrap_err();
        assert!(err.to_string().contains("截断"), "{err}");
    }

    #[test]
    fn mismatched_id_is_not_a_response() {
        let mut msg = answer_header(1, 0, 0);
        msg.extend_from_slice(&question("a.example"));
        assert_eq!(response_id(&msg), Some(1));
        assert!(parse_response(&msg, 2).is_err());
    }
}

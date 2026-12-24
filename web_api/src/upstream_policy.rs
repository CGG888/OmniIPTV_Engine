//! Destination policy for the anonymous unicast proxy.
//!
//! The proxy accepts a destination in its URL, so the socket address — not the
//! spelling of the hostname — is the security boundary. We resolve once, check
//! every candidate, and connect only to an address that passed the check.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

/// Validated destination policy built once from `[network]`.
#[derive(Debug, Clone, Default)]
pub struct UpstreamPolicy {
    allowlist: Vec<IpCidr>,
}

impl UpstreamPolicy {
    pub fn from_allowlist(entries: &[String]) -> Self {
        let allowlist = entries
            .iter()
            .filter_map(|entry| match IpCidr::parse(entry) {
                Ok(cidr) => Some(cidr),
                Err(error) => {
                    tracing::warn!(entry = %entry, %error, "ignoring invalid [network] upstream_private_allowlist entry");
                    None
                }
            })
            .collect();
        Self { allowlist }
    }

    /// Public unicast is allowed by default; non-public destinations require an
    /// explicit CIDR match. The allowlist is checked first, including for
    /// IPv4-mapped/compatible IPv6 forms.
    pub fn allows_ip(&self, ip: IpAddr) -> bool {
        if self.allowlist.iter().any(|cidr| cidr.contains(ip)) {
            return true;
        }
        match ip {
            IpAddr::V4(ip) => is_public_v4(ip),
            IpAddr::V6(ip) => is_public_v6(ip),
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (b & 0xc0) == 64)
        || (a == 169 && b == 254)
        || (a == 172 && (b & 0xf0) == 16)
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b & 0xfe) == 18)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // IPv4-mapped and IPv4-compatible addresses must be judged as IPv4; this
    // also prevents using them to bypass an IPv4 private-range rule.
    if let Some(v4) = ip.to_ipv4() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    if !(0x2000..=0x3fff).contains(&s[0]) {
        return false;
    }
    // Documentation, benchmarking, Teredo, ORCHID, and 6to4 can encode or
    // designate non-public endpoints and are not acceptable proxy targets.
    !((s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x2001 && s[1] == 0x0002)
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0010)
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0020)
        || s[0] == 0x2002)
}

#[derive(Debug, Clone, Copy)]
struct IpCidr {
    network: IpAddr,
    prefix: u8,
}

impl IpCidr {
    fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("empty CIDR".to_string());
        }
        let (addr, prefix) = match raw.split_once('/') {
            Some((addr, prefix)) => {
                let prefix = prefix
                    .parse::<u8>()
                    .map_err(|_| "prefix length is not a number".to_string())?;
                (addr, Some(prefix))
            }
            None => (raw, None),
        };
        let network =
            IpAddr::from_str(addr).map_err(|_| "expected an IP address or CIDR".to_string())?;
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        if prefix > max {
            return Err(format!("prefix length exceeds /{max}"));
        }
        Ok(Self { network, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        let candidate = ip.to_canonical();
        match (self.network, candidate) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                prefix_match(&net.octets(), &ip.octets(), self.prefix as usize)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                prefix_match(&net.octets(), &ip.octets(), self.prefix as usize)
            }
            _ => false,
        }
    }
}

trait CanonicalIp {
    fn to_canonical(self) -> IpAddr;
}

impl CanonicalIp for IpAddr {
    fn to_canonical(self) -> IpAddr {
        match self {
            IpAddr::V6(ip) => ip.to_ipv4().map(IpAddr::V4).unwrap_or(IpAddr::V6(ip)),
            other => other,
        }
    }
}

fn prefix_match(network: &[u8], candidate: &[u8], prefix: usize) -> bool {
    let full = prefix / 8;
    if network[..full] != candidate[..full] {
        return false;
    }
    let rem = prefix % 8;
    if rem == 0 {
        return true;
    }
    let mask = u8::MAX << (8 - rem);
    (network[full] & mask) == (candidate[full] & mask)
}

impl FromStr for IpCidr {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_non_public_ipv4_and_keeps_global_unicast() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "172.16.8.8",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "0.0.0.0",
            "255.255.255.255",
        ] {
            assert!(!is_public_v4(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "8.8.8.8", "203.119.1.1"] {
            assert!(is_public_v4(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["2606:4700:4700::1111", "2404:6800:4008::200e"] {
            assert!(is_public_v6(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn mapped_ipv6_cannot_bypass_ipv4_rules() {
        for ip in ["::ffff:127.0.0.1", "::ffff:10.0.0.1", "::127.0.0.1"] {
            assert!(!is_public_v6(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn private_destinations_require_an_explicit_cidr() {
        let blocked = UpstreamPolicy::default();
        assert!(blocked.allows_ip("8.8.8.8".parse().unwrap()));
        assert!(!blocked.allows_ip("127.0.0.1".parse().unwrap()));
        assert!(!blocked.allows_ip("::1".parse().unwrap()));

        let allowed =
            UpstreamPolicy::from_allowlist(&["127.0.0.0/8".into(), "192.168.8.32".into()]);
        assert!(allowed.allows_ip("127.1.2.3".parse().unwrap()));
        assert!(allowed.allows_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(allowed.allows_ip("192.168.8.32".parse().unwrap()));
        assert!(!allowed.allows_ip("192.168.8.33".parse().unwrap()));
        assert!(!allowed.allows_ip("10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn rejects_malformed_or_overlong_cidrs() {
        assert!(IpCidr::parse("127.0.0.0/33").is_err());
        assert!(IpCidr::parse("127.0.0.1/not-a-prefix").is_err());
        assert!(IpCidr::parse("localhost/8").is_err());
        let policy = UpstreamPolicy::from_allowlist(&["not-a-cidr".into()]);
        assert!(!policy.allows_ip("127.0.0.1".parse().unwrap()));
    }
}

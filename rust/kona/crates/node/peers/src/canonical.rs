//! IP addresses and subnets in the form kona matches them, with IPv4-mapped IPv6 addresses as the
//! IPv4 addresses in them.

use ipnet::IpNet;
use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

/// An IP address in the form kona matches it: an IPv4-mapped IPv6 address, such as
/// `::ffff:10.0.0.1`, as the IPv4 address in it, and any other address as it is.
///
/// IPv4 gossip peers always arrive as IPv4 addresses, since libp2p-tcp makes its IPv6 sockets
/// IPv6-only, so a mapped address would otherwise never match them. The gossip gate stores, lists
/// and reports addresses in this form, so what it lists is what it matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CanonicalIp(IpAddr);

impl CanonicalIp {
    /// Returns whether the address can name a host on the public internet: it isn't unspecified,
    /// "this network", loopback, private, link-local, shared (carrier-grade NAT, RFC 6598), an
    /// IETF protocol assignment, benchmarking, reserved, multicast, broadcast or documentation.
    pub const fn is_public(&self) -> bool {
        match self.0 {
            IpAddr::V4(ip) => is_public_v4(ip),
            IpAddr::V6(ip) => is_public_v6(ip),
        }
    }
}

impl From<IpAddr> for CanonicalIp {
    fn from(ip: IpAddr) -> Self {
        Self(ip.to_canonical())
    }
}

impl From<CanonicalIp> for IpAddr {
    fn from(ip: CanonicalIp) -> Self {
        ip.0
    }
}

impl FromStr for CanonicalIp {
    type Err = <IpAddr as FromStr>::Err;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<IpAddr>().map(Self::from)
    }
}

impl fmt::Display for CanonicalIp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A subnet in the form kona matches addresses with: an IPv4-mapped IPv6 subnet, within
/// `::ffff:0:0/96`, as the IPv4 subnet in it, and any other subnet as it is. See [`CanonicalIp`].
///
/// An IPv6 subnet that contains the whole mapped range, rather than lying inside it, such as
/// `::/0`, stays IPv6, so it contains no IPv4 address, as in op-node. Host bits are kept as given,
/// as op-node does, so `::ffff:10.0.0.1/104` is `10.0.0.1/8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CanonicalNet(IpNet);

impl CanonicalNet {
    /// Returns whether the subnet contains `ip`.
    pub fn contains(&self, ip: &CanonicalIp) -> bool {
        self.0.contains(&ip.0)
    }
}

impl From<IpNet> for CanonicalNet {
    fn from(subnet: IpNet) -> Self {
        if let IpNet::V6(v6) = subnet &&
            v6.prefix_len() >= 96 &&
            let Some(addr) = v6.addr().to_ipv4_mapped() &&
            let Ok(v4) = ipnet::Ipv4Net::new(addr, v6.prefix_len() - 96)
        {
            return Self(IpNet::V4(v4));
        }
        Self(subnet)
    }
}

impl From<CanonicalNet> for IpNet {
    fn from(subnet: CanonicalNet) -> Self {
        subnet.0
    }
}

impl FromStr for CanonicalNet {
    type Err = <IpNet as FromStr>::Err;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<IpNet>().map(Self::from)
    }
}

impl fmt::Display for CanonicalNet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The subnets that a node connects in, as `--p2p.netrestrict` lists them. With no subnets, it
/// connects with every address.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowedSubnets(Vec<CanonicalNet>);

impl AllowedSubnets {
    /// Returns whether `ip` is in one of the subnets, or there are none.
    pub fn allows(&self, ip: &CanonicalIp) -> bool {
        self.is_unrestricted() || self.0.iter().any(|subnet| subnet.contains(ip))
    }

    /// Returns whether there are no subnets, so that every address is allowed, even none.
    pub const fn is_unrestricted(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<CanonicalNet>> for AllowedSubnets {
    fn from(subnets: Vec<CanonicalNet>) -> Self {
        Self(subnets)
    }
}

impl FromIterator<CanonicalNet> for AllowedSubnets {
    fn from_iter<I: IntoIterator<Item = CanonicalNet>>(subnets: I) -> Self {
        Self(subnets.into_iter().collect())
    }
}

const fn is_public_v4(ip: Ipv4Addr) -> bool {
    // `Ipv4Addr::is_shared`, `is_benchmarking` and `is_reserved` aren't stable yet.
    let [first, second, third, _] = ip.octets();
    // 0.0.0.0/8, "this network", which only a host that doesn't know its address sends from.
    let is_this_network = first == 0;
    // 100.64.0.0/10.
    let is_shared = first == 100 && second & 0b1100_0000 == 0b0100_0000;
    // 192.0.0.0/24, IETF protocol assignments, such as DS-Lite's and NAT64's well-known addresses.
    let is_protocol_assignment = first == 192 && second == 0 && third == 0;
    // 198.18.0.0/15, which labs and proxy tools use internally.
    let is_benchmarking = first == 198 && second & 0b1111_1110 == 18;
    // 240.0.0.0/4, which some clouds use for internal ranges, such as GKE's Class E pod ranges.
    let is_reserved = first & 0b1111_0000 == 0b1111_0000;
    !(is_this_network ||
        ip.is_loopback() ||
        ip.is_private() ||
        ip.is_link_local() ||
        is_shared ||
        is_protocol_assignment ||
        is_benchmarking ||
        is_reserved ||
        ip.is_multicast() ||
        ip.is_broadcast() ||
        ip.is_documentation())
}

const fn is_public_v6(ip: Ipv6Addr) -> bool {
    // `Ipv6Addr::is_documentation` isn't stable yet: `2001:db8::/32` and `3fff::/20`.
    let [first, second, ..] = ip.segments();
    let is_documentation =
        (first == 0x2001 && second == 0x0db8) || (first == 0x3fff && second < 0x1000);
    !(ip.is_unspecified() ||
        ip.is_loopback() ||
        ip.is_unique_local() ||
        ip.is_unicast_link_local() ||
        ip.is_multicast() ||
        is_documentation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::no_subnets(&[], "192.168.0.1", true)]
    #[case::v4_inside(&["10.0.0.0/8", "172.16.0.0/12"], "172.16.0.1", true)]
    #[case::v4_outside(&["10.0.0.0/8", "172.16.0.0/12"], "192.168.0.1", false)]
    #[case::mapped_ip_inside(&["10.0.0.0/8"], "::ffff:10.0.0.1", true)]
    #[case::mapped_subnet(&["::ffff:10.0.0.0/104"], "10.0.0.1", true)]
    #[case::v6_inside(&["2001:db8::/32"], "2001:db8::1", true)]
    #[case::v6_outside(&["2001:db8::/32"], "10.0.0.1", false)]
    #[case::v6_everything_without_v4(&["::/0"], "10.0.0.1", false)]
    fn test_allowed_subnets_allows(
        #[case] subnets: &[&str],
        #[case] ip: &str,
        #[case] expected: bool,
    ) {
        let allowed: AllowedSubnets =
            subnets.iter().map(|subnet| subnet.parse().unwrap()).collect();
        assert_eq!(allowed.allows(&ip.parse().unwrap()), expected);
    }

    #[rstest]
    #[case::public_v4("1.1.1.1", true)]
    #[case::past_private_172("172.32.0.1", true)]
    #[case::past_shared("100.128.0.0", true)]
    #[case::public_v6("2a00:1450:4001::1", true)]
    #[case::mapped_public("::ffff:88.99.100.2", true)]
    #[case::unspecified_v4("0.0.0.0", false)]
    #[case::loopback_v4("127.0.2.19", false)]
    #[case::private_10("10.0.1.1", false)]
    #[case::private_172("172.31.252.251", false)]
    #[case::private_192("192.168.1.4", false)]
    #[case::link_local_v4("169.254.1.1", false)]
    #[case::shared_first("100.64.0.0", false)]
    #[case::shared_last("100.127.255.255", false)]
    #[case::multicast_v4("224.0.0.22", false)]
    #[case::broadcast("255.255.255.255", false)]
    #[case::documentation_v4("192.0.2.1", false)]
    #[case::unspecified_v6("::", false)]
    #[case::loopback_v6("::1", false)]
    #[case::unique_local_v6("fc00::4", false)]
    #[case::link_local_v6("fe80::f4a1:8eff:fec5:9d9d", false)]
    #[case::multicast_v6("ff05::1:3", false)]
    #[case::documentation_v6("2001:db8:85a3:8d3:1319:8a2e:370:7348", false)]
    #[case::documentation_v6_new("3fff:fff::1", false)]
    #[case::past_documentation_v6_new("3fff:1000::1", true)]
    #[case::mapped_loopback("::ffff:127.0.0.1", false)]
    #[case::mapped_private("::ffff:10.10.0.2", false)]
    // Reserved, which some clouds use for internal ranges, such as GKE's Class E pod ranges.
    #[case::reserved_first("240.0.0.0", false)]
    #[case::reserved("250.1.2.3", false)]
    #[case::reserved_last("255.255.255.254", false)]
    #[case::mapped_reserved("::ffff:240.0.0.1", false)]
    // Benchmarking, which labs and proxy tools use internally.
    #[case::benchmarking_first("198.18.0.0", false)]
    #[case::benchmarking_last("198.19.255.255", false)]
    #[case::before_benchmarking("198.17.255.255", true)]
    #[case::past_benchmarking("198.20.0.0", true)]
    // "This network", which only a host that doesn't know its address sends from.
    #[case::this_network("0.1.2.3", false)]
    #[case::this_network_last("0.255.255.255", false)]
    #[case::past_this_network("1.0.0.0", true)]
    #[case::mapped_this_network("::ffff:0.0.0.1", false)]
    // IETF protocol assignments.
    #[case::protocol_assignment_first("192.0.0.0", false)]
    #[case::protocol_assignment_last("192.0.0.255", false)]
    #[case::before_protocol_assignment("191.255.255.255", true)]
    #[case::past_protocol_assignment("192.0.1.0", true)]
    fn test_is_public(#[case] ip: CanonicalIp, #[case] expected: bool) {
        assert_eq!(ip.is_public(), expected);
    }
}

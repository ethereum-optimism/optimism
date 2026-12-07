//! IP addresses and subnets in the form kona matches them, with IPv4-mapped IPv6 addresses as the
//! IPv4 addresses in them.

use ipnet::IpNet;
use std::{fmt, net::IpAddr, str::FromStr};

/// An IP address in the form kona matches it: an IPv4-mapped IPv6 address, such as
/// `::ffff:10.0.0.1`, as the IPv4 address in it, and any other address as it is.
///
/// IPv4 gossip peers always arrive as IPv4 addresses, since libp2p-tcp makes its IPv6 sockets
/// IPv6-only, so a mapped address would otherwise never match them. The gossip gate stores, lists
/// and reports addresses in this form, so what it lists is what it matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CanonicalIp(IpAddr);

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
}

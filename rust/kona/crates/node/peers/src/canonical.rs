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
/// An IPv6 subnet that only contains the mapped range, such as `::/0`, stays IPv6, so it contains
/// no IPv4 address, as in op-node. Host bits are kept as given, as op-node does, so
/// `::ffff:10.0.0.1/104` is `10.0.0.1/8`.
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

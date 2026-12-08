//! How many peers a node keeps from one subnet, so that one host's keys can't fill its slots.

use crate::{CanonicalIp, CanonicalNet};
use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use libp2p::PeerId;
use std::{collections::HashMap, net::IpAddr};

/// The prefix length of an IPv4 subnet: a /24, about one hosting block.
const IPV4_PREFIX: u8 = 24;

/// The prefix length of an IPv6 subnet: a /56, about one customer's allocation, as a /24 is one
/// hosting block in IPv4. A /64 is one LAN, which an attacker gets many of for free; a /48 would
/// lump different customers of one provider together.
const IPV6_PREFIX: u8 = 56;

/// The peers a node counts per subnet, never more than [`Self::limit`] in one.
///
/// An IPv4 address's subnet is its /24 and an IPv6 address's its /56. An IPv4-mapped IPv6 address
/// counts as the IPv4 address in it, see [`CanonicalIp`]. Each peer counts once, in the subnet it
/// was added in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeersPerSubnet {
    /// The most peers from one subnet.
    limit: usize,
    /// Each peer counted, and the subnet it counts in.
    peers: HashMap<PeerId, CanonicalNet>,
    /// The peers in each subnet that has any.
    counts: HashMap<CanonicalNet, usize>,
}

impl PeersPerSubnet {
    /// The most peers from one subnet by default, as geth allows per /24 in its discovery table.
    pub const DEFAULT_LIMIT: usize = 10;

    /// Returns no peers yet, with room for `limit` in each subnet.
    pub fn new(limit: usize) -> Self {
        Self { limit, peers: HashMap::new(), counts: HashMap::new() }
    }

    /// Returns the most peers from one subnet.
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// Returns the subnet that `ip` counts toward.
    pub fn subnet(ip: &CanonicalIp) -> CanonicalNet {
        let subnet = match IpAddr::from(*ip) {
            IpAddr::V4(ip) => IpNet::V4(Ipv4Net::new_assert(ip, IPV4_PREFIX).trunc()),
            IpAddr::V6(ip) => IpNet::V6(Ipv6Net::new_assert(ip, IPV6_PREFIX).trunc()),
        };
        CanonicalNet::from(subnet)
    }

    /// Returns whether a new peer at `ip` could be added: whether its subnet has fewer than
    /// [`Self::limit`] peers.
    pub fn has_room(&self, ip: &CanonicalIp) -> bool {
        self.count(ip) < self.limit
    }

    /// Returns how many peers the subnet of `ip` has.
    pub fn count(&self, ip: &CanonicalIp) -> usize {
        self.counts.get(&Self::subnet(ip)).copied().unwrap_or_default()
    }

    /// Counts `peer` at `ip` if its subnet has room, and returns whether `peer` is counted: true
    /// too if it already was, in whichever subnet it was added in.
    pub fn try_add(&mut self, peer: PeerId, ip: CanonicalIp) -> bool {
        if self.peers.contains_key(&peer) {
            return true;
        }
        let subnet = Self::subnet(&ip);
        let count = self.counts.entry(subnet).or_default();
        if *count >= self.limit {
            return false;
        }
        *count += 1;
        self.peers.insert(peer, subnet);
        true
    }

    /// Stops counting `peer`, if it was counted. A subnet left without peers is forgotten.
    pub fn remove(&mut self, peer: &PeerId) {
        let Some(subnet) = self.peers.remove(peer) else { return };
        if let Some(count) = self.counts.get_mut(&subnet) {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&subnet);
            }
        }
    }
}

impl Default for PeersPerSubnet {
    fn default() -> Self {
        Self::new(Self::DEFAULT_LIMIT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn ip(ip: &str) -> CanonicalIp {
        ip.parse().unwrap()
    }

    #[rstest]
    #[case::v4("10.1.2.3", "10.1.2.0/24")]
    #[case::v4_first("10.1.2.0", "10.1.2.0/24")]
    #[case::v4_last("10.1.2.255", "10.1.2.0/24")]
    #[case::v4_mapped("::ffff:10.1.2.3", "10.1.2.0/24")]
    #[case::v6("2001:db8:1:2345::1", "2001:db8:1:2300::/56")]
    #[case::v6_first("2001:db8:1:2300::", "2001:db8:1:2300::/56")]
    #[case::v6_last("2001:db8:1:23ff:ffff:ffff:ffff:ffff", "2001:db8:1:2300::/56")]
    fn test_subnet(#[case] address: &str, #[case] subnet: &str) {
        assert_eq!(PeersPerSubnet::subnet(&ip(address)), subnet.parse().unwrap());
    }

    /// Addresses just across a subnet's boundary, in the same /16 or /48, count apart.
    #[rstest]
    #[case::v4("10.1.2.255", "10.1.3.0")]
    #[case::v6("2001:db8:1:23ff::1", "2001:db8:1:2400::1")]
    fn test_neighbouring_subnets_count_apart(#[case] full: &str, #[case] neighbour: &str) {
        let mut peers = PeersPerSubnet::new(1);
        assert!(peers.try_add(PeerId::random(), ip(full)));
        assert!(!peers.has_room(&ip(full)));
        assert!(peers.try_add(PeerId::random(), ip(neighbour)));
    }

    /// A subnet takes the limit of peers, 10 by default, a mapped address counting as the IPv4
    /// one, and peers sharing an address each count. A peer beyond it isn't counted, and a peer
    /// removed frees its place.
    #[test]
    fn test_a_subnet_takes_peers_up_to_the_limit() {
        let mut peers = PeersPerSubnet::default();
        assert_eq!(peers.limit(), 10);
        let first = PeerId::random();
        assert!(peers.try_add(first, ip("10.1.2.3")));
        for _ in 0..8 {
            assert!(peers.try_add(PeerId::random(), ip("10.1.2.4")));
        }
        assert!(peers.has_room(&ip("10.1.2.100")));
        assert!(peers.try_add(PeerId::random(), ip("::ffff:10.1.2.100")));

        assert!(!peers.has_room(&ip("10.1.2.200")));
        assert!(!peers.try_add(PeerId::random(), ip("10.1.2.200")));
        assert_eq!(peers.count(&ip("10.1.2.200")), 10);

        peers.remove(&first);
        assert!(peers.try_add(PeerId::random(), ip("10.1.2.200")));
    }

    /// A peer counts once, in the subnet it was first added in, even when added again from another
    /// subnet or once its subnet is full.
    #[test]
    fn test_a_peer_counts_once() {
        let mut peers = PeersPerSubnet::new(1);
        let peer = PeerId::random();
        assert!(peers.try_add(peer, ip("10.1.2.3")));
        assert!(peers.try_add(peer, ip("10.1.2.3")));
        assert!(peers.try_add(peer, ip("10.9.9.9")));
        assert_eq!(peers.count(&ip("10.1.2.3")), 1);
        assert_eq!(peers.count(&ip("10.9.9.9")), 0);

        peers.remove(&peer);
        assert_eq!(peers, PeersPerSubnet::new(1));
    }

    /// Removing a peer that isn't counted changes nothing, even one at a counted peer's address,
    /// or one refused for a full subnet.
    #[test]
    fn test_removing_an_uncounted_peer_changes_nothing() {
        let mut peers = PeersPerSubnet::new(1);
        assert!(peers.try_add(PeerId::random(), ip("10.1.2.3")));
        let refused = PeerId::random();
        assert!(!peers.try_add(refused, ip("10.1.2.3")));
        let before = peers.clone();

        peers.remove(&refused);
        peers.remove(&PeerId::random());

        assert_eq!(peers, before);
    }
}

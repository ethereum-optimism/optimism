//! Which addresses discovery uses in other nodes' records.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use discv5::{Enr, IpMode};
use kona_peers::AllowedSubnets;

/// A [`discv5::Config::table_filter`] that accepts a record only if it has an IP address, and all
/// its IP addresses are public: none is unspecified, "this network", loopback, private,
/// link-local, shared (carrier-grade NAT, RFC 6598), an IETF protocol assignment, benchmarking,
/// reserved, multicast, broadcast or documentation.
///
/// discv5 applies it to the records in other nodes' answers to our lookups, and to those added with
/// `add_enr`, such as bootnodes. It keeps a record it rejects out of the table, so that it isn't
/// relayed to others, and out of lookups, so that discovery doesn't contact it. Leave it out on a
/// devnet, where nodes use loopback or LAN addresses.
pub fn public_only(enr: &Enr) -> bool {
    let ips = [enr.ip4().map(IpAddr::V4), enr.ip6().map(IpAddr::V6)];
    ips.iter().any(Option::is_some) && ips.into_iter().flatten().all(is_public)
}

/// Which records the discovery driver uses: the bootnodes it keeps, the records of the sessions it
/// dials, and the saved records it keeps. It accepts those discv5's table filter accepts, so that
/// the driver doesn't use records that discv5 keeps out of its table, and only at an address in
/// the allowed subnets, as op-node's `--p2p.netrestrict`.
///
/// discv5 can't check the allowed subnets itself: its table filter is a plain function, which
/// can't hold a list known only at runtime. So a lookup still contacts a record outside them that
/// another node's answer holds, and a node outside them that starts a session with us is in
/// discv5's table, but the driver neither dials nor saves them. A record discovery can't contact,
/// such as an IPv6-only one on a node listening on IPv4, counts as outside them.
#[derive(Debug, Clone)]
pub(crate) struct RecordFilter {
    /// discv5's table filter, which must be the one discv5 was built with.
    table_filter: fn(&Enr) -> bool,
    /// The subnets the driver uses records in.
    allowed_subnets: AllowedSubnets,
    /// discv5's IP mode, which decides the address of a record that discovery contacts.
    ip_mode: IpMode,
}

impl RecordFilter {
    /// Returns a filter for a driver whose discv5 was built with `table_filter` and runs in
    /// `ip_mode`, that uses records only where `allowed_subnets` allows.
    pub(crate) const fn new(
        table_filter: fn(&Enr) -> bool,
        allowed_subnets: AllowedSubnets,
        ip_mode: IpMode,
    ) -> Self {
        Self { table_filter, allowed_subnets, ip_mode }
    }

    /// Returns whether the driver may use `enr`.
    pub(crate) fn accepts(&self, enr: &Enr) -> bool {
        self.check(enr).is_ok()
    }

    /// Returns why the driver may not use `enr`, if it may not. The table filter is asked first,
    /// so a record both reject counts as the table filter's.
    pub(crate) fn check(&self, enr: &Enr) -> Result<(), Rejection> {
        if !(self.table_filter)(enr) {
            return Err(Rejection::TableFilter);
        }
        if !self.is_in_allowed_subnets(enr) {
            return Err(Rejection::OutsideAllowedSubnets);
        }
        Ok(())
    }

    /// Returns whether the allowed subnets contain the address discovery would contact `enr` at.
    /// discv5's IP mode picks that address: IPv4 in `Ip4` mode, IPv6 in `Ip6` mode, and IPv6
    /// before IPv4 in `DualStack` mode.
    ///
    /// Only that address counts, so a dual-stack record whose other address is outside the
    /// subnets still passes. geth also checks one address only, but picks the most global one,
    /// preferring IPv4, so the two can pick differently.
    ///
    /// A record without such an address passes only if no subnets are listed.
    fn is_in_allowed_subnets(&self, enr: &Enr) -> bool {
        self.ip_mode.get_contactable_addr(enr).map_or_else(
            || self.allowed_subnets.is_unrestricted(),
            |socket| self.allowed_subnets.allows(&socket.ip().into()),
        )
    }
}

/// Why a [`RecordFilter`] rejects a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejection {
    /// discv5's table filter rejects it.
    TableFilter,
    /// The address discovery would contact it at is outside the allowed subnets, or it has none.
    OutsideAllowedSubnets,
}

/// Returns whether `ip` can name a host on the public internet, see [`public_only`]. An
/// IPv4-mapped IPv6 address is judged by the IPv4 address in it.
const fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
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
    use crate::test_utils::{TEST_CHAIN_ID, accept_all, enr_with, subnets};
    use rstest::rstest;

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
    fn test_is_public(#[case] ip: IpAddr, #[case] expected: bool) {
        assert_eq!(is_public(ip), expected);
    }

    /// A record with the given addresses.
    fn enr_at_ips(ip4: Option<&str>, ip6: Option<&str>) -> Enr {
        enr_with(TEST_CHAIN_ID, |record| {
            if let Some(ip4) = ip4 {
                record.ip4(ip4.parse().expect("a valid IPv4 address"));
            }
            if let Some(ip6) = ip6 {
                record.ip6(ip6.parse().expect("a valid IPv6 address"));
            }
        })
    }

    /// Every address in a record must be public, and a record without one fails.
    #[rstest]
    #[case::ip4_only(Some("23.55.1.242"), None, true)]
    #[case::ip6_only(None, Some("2a00:1450:4001::1"), true)]
    #[case::both(Some("23.55.1.242"), Some("2a00:1450:4001::1"), true)]
    #[case::private_ip4(Some("192.168.0.1"), Some("2a00:1450:4001::1"), false)]
    #[case::private_ip6(Some("23.55.1.242"), Some("fe80::1"), false)]
    #[case::none(None, None, false)]
    fn test_public_only(
        #[case] ip4: Option<&str>,
        #[case] ip6: Option<&str>,
        #[case] expected: bool,
    ) {
        assert_eq!(public_only(&enr_at_ips(ip4, ip6)), expected);
    }

    /// A record with the given addresses, each with a UDP port, so that discovery can contact it.
    fn contactable_at(ip4: Option<&str>, ip6: Option<&str>) -> Enr {
        enr_with(TEST_CHAIN_ID, |record| {
            if let Some(ip4) = ip4 {
                record.ip4(ip4.parse().expect("a valid IPv4 address")).udp4(9223);
            }
            if let Some(ip6) = ip6 {
                record.ip6(ip6.parse().expect("a valid IPv6 address")).udp6(9223);
            }
        })
    }

    /// A record passes the allowed subnets if the address discovery contacts it at, which its IP
    /// mode picks, is in one of them. Its other address doesn't count. No subnets allow every
    /// record, even one discovery can't contact.
    #[rstest]
    #[case::no_subnets(&[], IpMode::Ip4, Some("192.168.0.1"), None, true)]
    #[case::no_subnets_not_contactable(&[], IpMode::Ip4, None, Some("2001:db8::1"), true)]
    #[case::v4_inside(&["10.0.0.0/8"], IpMode::Ip4, Some("10.0.0.1"), None, true)]
    #[case::v4_outside(&["10.0.0.0/8"], IpMode::Ip4, Some("192.168.0.1"), None, false)]
    #[case::v6_inside(&["2001:db8::/32"], IpMode::Ip6, None, Some("2001:db8::1"), true)]
    #[case::v6_outside(&["2001:db8::/32"], IpMode::Ip6, None, Some("2001:db9::1"), false)]
    #[case::mapped_subnet(&["::ffff:10.0.0.0/104"], IpMode::Ip4, Some("10.0.0.1"), None, true)]
    #[case::dual_stack_contacted_inside(
        &["10.0.0.0/8"],
        IpMode::Ip4,
        Some("10.0.0.1"),
        Some("2001:db8::1"),
        true
    )]
    #[case::dual_stack_contacted_outside(
        &["10.0.0.0/8"],
        IpMode::Ip6,
        Some("10.0.0.1"),
        Some("2001:db8::1"),
        false
    )]
    #[case::not_contactable(&["2001:db8::/32"], IpMode::Ip4, None, Some("2001:db8::1"), false)]
    fn test_record_filter_allowed_subnets(
        #[case] allowed_subnets: &[&str],
        #[case] ip_mode: IpMode,
        #[case] ip4: Option<&str>,
        #[case] ip6: Option<&str>,
        #[case] accepted: bool,
    ) {
        let filter = RecordFilter::new(accept_all, subnets(allowed_subnets), ip_mode);
        // The table filter accepts every record, so only the subnets can reject one.
        let expected = if accepted { Ok(()) } else { Err(Rejection::OutsideAllowedSubnets) };
        assert_eq!(filter.check(&contactable_at(ip4, ip6)), expected);
    }

    /// The table filter still applies inside the allowed subnets, and is asked first, so that a
    /// record both reject counts as its rejection.
    #[rstest]
    #[case::inside_private("10.0.0.1", Err(Rejection::TableFilter))]
    #[case::outside_private("192.168.0.1", Err(Rejection::TableFilter))]
    #[case::outside_public("1.1.1.1", Err(Rejection::OutsideAllowedSubnets))]
    fn test_record_filter_asks_the_table_filter_first(
        #[case] ip4: &str,
        #[case] expected: Result<(), Rejection>,
    ) {
        let filter = RecordFilter::new(public_only, subnets(&["10.0.0.0/8"]), IpMode::Ip4);
        assert_eq!(filter.check(&contactable_at(Some(ip4), None)), expected);
    }
}

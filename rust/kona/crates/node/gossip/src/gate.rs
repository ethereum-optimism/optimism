//! Connection gating for the libp2p gossip swarm.
//!
//! Two parts decide which connections the swarm makes and keeps:
//!
//! - The gate [`Behaviour`] holds the peers, IP addresses and subnets the operator blocked, and the
//!   subnets it allows. It is a [`NetworkBehaviour`], a field of the gossip [`crate::Behaviour`],
//!   and its docs say why.
//! - A [`ConnectionGate`] keeps the driver's dial bookkeeping: which peers are being dialed, how
//!   often each address was dialed, and which peers are protected. Before each dial, it checks the
//!   peer, and then each of its addresses, against the gate [`Behaviour`].

use crate::DialError;
use ipnet::IpNet;
use libp2p::{
    Multiaddr, PeerId,
    core::{Endpoint, transport::PortUse},
    swarm::{
        ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, THandler, THandlerInEvent,
        THandlerOutEvent, ToSwarm, dummy,
    },
};
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    fmt,
    net::IpAddr,
    str::FromStr,
    task::{Context, Poll},
};
use tokio::time::Instant;

/// Connection Gate
///
/// The connection gate is used to isolate and abstract the
/// logic for which peers are allowed to connect to the
/// gossip swarm.
pub trait ConnectionGate {
    /// Checks whether the gossip swarm may dial `peer_id`: `gate` doesn't refuse it, and it isn't
    /// being dialed already. Returns the reason in a [`DialError`] if not.
    fn can_dial_peer(&self, peer_id: &PeerId, gate: &Behaviour) -> Result<(), DialError>;

    /// Checks whether the gossip swarm may dial `peer_id` at `addr`, once
    /// [`Self::can_dial_peer`] allows the peer: the address hasn't been dialed too often, and
    /// `gate` doesn't refuse its IP. Returns the reason in a [`DialError`] if not.
    ///
    /// A DNS name must be resolved first: an address with a name counts as one without an IP.
    fn can_dial_addr(
        &self,
        peer_id: &PeerId,
        addr: &Multiaddr,
        gate: &Behaviour,
    ) -> Result<(), DialError>;

    /// Marks a peer as being dialed, at one or more addresses, until [`Self::remove_dial`].
    fn dialing(&mut self, peer_id: &PeerId);

    /// Marks an address as dialed.
    fn dialed(&mut self, addr: &Multiaddr);

    /// Removes a peer id from the current dials set.
    fn remove_dial(&mut self, peer: &PeerId);

    /// Checks if a peer can be removed from the gossip swarm.
    ///
    /// Since peers can be protected from disconnection, this method
    /// checks if the peer is protected or not.
    fn can_disconnect(&self, addr: &Multiaddr) -> bool;

    /// Protects a peer from being disconnected.
    fn protect_peer(&mut self, peer_id: PeerId);

    /// Unprotects a peer, allowing it to be disconnected.
    fn unprotect_peer(&mut self, peer_id: PeerId);

    /// Lists all protected peers.
    fn list_protected_peers(&self) -> Vec<PeerId>;
}

/// The peers, IP addresses and subnets the operator blocked, the peers banned for their score, and
/// the subnets the operator allows.
///
/// # Why it is a behaviour
///
/// The swarm asks its behaviours about a connection while it polls, before it reports one:
/// [`NetworkBehaviour::handle_pending_inbound_connection`] before the handshake, with only the
/// remote address, and [`NetworkBehaviour::handle_established_inbound_connection`] once the peer
/// ID is known. A behaviour that returns an error there refuses the connection. These are the
/// only points where that is possible, as op-node's `InterceptAccept` and `InterceptSecured` are
/// in go-libp2p.
///
/// The driver only sees a [`libp2p::swarm::SwarmEvent`] afterwards. By
/// [`libp2p::swarm::SwarmEvent::ConnectionEstablished`], gossipsub has queued our subscriptions
/// to the peer, identify has started, and the peer counts as connected, so the driver could only
/// close the connection again. The peer would finish the Noise handshake every time, and could
/// keep redialing.
///
/// So the gate is a field of the gossip [`crate::Behaviour`], owned by the swarm, and the driver
/// reaches it through the swarm.
#[derive(Debug, Default, Clone)]
pub struct Behaviour {
    /// The blocked peers.
    blocked_peers: HashSet<PeerId>,
    /// The blocked IP addresses.
    blocked_addrs: HashSet<CanonicalIp>,
    /// The blocked subnets.
    blocked_subnets: HashSet<CanonicalNet>,
    /// The peers banned for their score, and when each ban expires. An expired ban no longer
    /// counts, and is removed when the next ban is added.
    banned_peers: HashMap<PeerId, Instant>,
    /// The subnets connections are allowed with, in either direction, as op-node's
    /// `--p2p.netrestrict`. Empty allows every address. Fixed when the gate is made.
    allowed_subnets: Vec<CanonicalNet>,
}

impl Behaviour {
    /// Returns a gate that refuses every IP address outside `allowed_subnets`. An empty list
    /// refuses none.
    pub fn restricted_to(allowed_subnets: Vec<CanonicalNet>) -> Self {
        Self { allowed_subnets, ..Self::default() }
    }

    /// Blocks a peer.
    pub fn block_peer(&mut self, peer_id: PeerId) {
        self.blocked_peers.insert(peer_id);
        debug!(target: "gossip", peer=?peer_id, "Blocked peer");
    }

    /// Unblocks a peer, and lifts its ban if it has one, as op-node does.
    pub fn unblock_peer(&mut self, peer_id: &PeerId) {
        self.blocked_peers.remove(peer_id);
        self.banned_peers.remove(peer_id);
        debug!(target: "gossip", peer=?peer_id, "Unblocked peer");
    }

    /// Bans a peer for its score until `until`.
    pub fn ban_peer(&mut self, peer_id: PeerId, until: Instant) {
        let now = Instant::now();
        self.banned_peers.retain(|_, expiry| *expiry > now);
        self.banned_peers.insert(peer_id, until);
        debug!(target: "gossip", peer=?peer_id, ?until, "Banned peer");
    }

    /// Returns whether a peer is banned for its score, and its ban hasn't expired yet.
    pub fn is_banned_peer(&self, peer_id: &PeerId) -> bool {
        self.banned_peers.get(peer_id).is_some_and(|expiry| *expiry > Instant::now())
    }

    /// Lists the blocked peers. Banned peers aren't listed, as in op-node.
    pub fn list_blocked_peers(&self) -> Vec<PeerId> {
        self.blocked_peers.iter().copied().collect()
    }

    /// Returns whether a peer is blocked.
    pub fn is_blocked_peer(&self, peer_id: &PeerId) -> bool {
        self.blocked_peers.contains(peer_id)
    }

    /// Blocks an IP address.
    pub fn block_addr(&mut self, ip: CanonicalIp) {
        self.blocked_addrs.insert(ip);
        debug!(target: "gossip", ?ip, "Blocked ip address");
    }

    /// Unblocks an IP address.
    pub fn unblock_addr(&mut self, ip: &CanonicalIp) {
        self.blocked_addrs.remove(ip);
        debug!(target: "gossip", ?ip, "Unblocked ip address");
    }

    /// Lists the blocked IP addresses.
    pub fn list_blocked_addrs(&self) -> Vec<CanonicalIp> {
        self.blocked_addrs.iter().copied().collect()
    }

    /// Returns whether an IP address is blocked by itself. A blocked subnet that contains it
    /// doesn't count, see [`Self::is_in_blocked_subnet`].
    pub fn is_blocked_addr(&self, ip: &CanonicalIp) -> bool {
        self.blocked_addrs.contains(ip)
    }

    /// Blocks a subnet.
    pub fn block_subnet(&mut self, subnet: CanonicalNet) {
        self.blocked_subnets.insert(subnet);
        debug!(target: "gossip", ?subnet, "Blocked subnet");
    }

    /// Unblocks a subnet.
    pub fn unblock_subnet(&mut self, subnet: &CanonicalNet) {
        self.blocked_subnets.remove(subnet);
        debug!(target: "gossip", ?subnet, "Unblocked subnet");
    }

    /// Lists the blocked subnets.
    pub fn list_blocked_subnets(&self) -> Vec<CanonicalNet> {
        self.blocked_subnets.iter().copied().collect()
    }

    /// Returns why the gate refuses a peer: it is blocked, or banned for its score.
    pub fn check_peer(&self, peer_id: &PeerId) -> Result<(), DialError> {
        if self.is_blocked_peer(peer_id) {
            return Err(DialError::PeerBlocked { peer_id: *peer_id });
        }
        if self.is_banned_peer(peer_id) {
            return Err(DialError::PeerBanned { peer_id: *peer_id });
        }
        Ok(())
    }

    /// Returns why the gate refuses an IP address: it is blocked by itself, lies in a blocked
    /// subnet, or lies outside the allowed subnets.
    pub fn check_ip(&self, ip: CanonicalIp) -> Result<(), DialError> {
        if self.is_blocked_addr(&ip) {
            return Err(DialError::AddressBlocked { ip });
        }
        if self.is_in_blocked_subnet(&ip) {
            return Err(DialError::SubnetBlocked { ip });
        }
        if !self.is_in_allowed_subnets(&ip) {
            return Err(DialError::OutsideAllowedSubnets { ip });
        }
        Ok(())
    }

    /// Returns whether an IP address lies in a blocked subnet.
    pub fn is_in_blocked_subnet(&self, ip: &CanonicalIp) -> bool {
        self.blocked_subnets.iter().any(|subnet| subnet.contains(ip))
    }

    /// Returns whether an IP address lies in an allowed subnet, or no subnets are listed.
    pub fn is_in_allowed_subnets(&self, ip: &CanonicalIp) -> bool {
        self.allowed_subnets.is_empty() ||
            self.allowed_subnets.iter().any(|subnet| subnet.contains(ip))
    }

    /// Counts an inbound connection the gate refuses, by its reason, and wraps the refusal for
    /// the swarm.
    fn refuse_inbound(refusal: DialError) -> ConnectionDenied {
        metrics::counter!(crate::Metrics::INBOUND_CONNECTIONS_REFUSED, "reason" => refusal.reason())
            .increment(1);
        ConnectionDenied::new(refusal)
    }
}

/// An IP address in the form the gate matches: an IPv4-mapped IPv6 address, such as
/// `::ffff:10.0.0.1`, as the IPv4 address in it, and any other address as it is.
///
/// IPv4 peers always arrive as IPv4 addresses, since libp2p-tcp makes its IPv6 sockets IPv6-only,
/// so a mapped address would otherwise never match them. The gate stores, lists and reports
/// addresses in this form, so what it lists is what it matches.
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

/// A subnet in the form the gate matches: an IPv4-mapped IPv6 subnet, within `::ffff:0:0/96`, as
/// the IPv4 subnet in it, and any other subnet as it is. See [`CanonicalIp`].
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

/// Refuses inbound connections from blocked or banned peers, from blocked IP addresses and subnets,
/// and from outside the allowed subnets, and our own connections to addresses blocked while we
/// dialed them. Has no protocol or events of its own.
///
/// A refusal is a [`DialError`], as a dial the gate refuses gets, in the
/// [`ListenError::Denied`](libp2p::swarm::ListenError::Denied) the swarm reports.
impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = dummy::ConnectionHandler;
    type ToSwarm = Infallible;

    /// Refuses a connection from a blocked IP address or subnet before the handshake, from the
    /// remote address alone, as op-node's `InterceptAccept` does, and one from outside the allowed
    /// networks, as geth's `checkInboundConn` does: op-node applies `--p2p.netrestrict` only to
    /// discovery. An address without an IP, such as a `/memory` one, is allowed, as in go-libp2p's
    /// basic gater.
    fn handle_pending_inbound_connection(
        &mut self,
        _connection_id: ConnectionId,
        _local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        let Some(ip) = crate::ConnectionGater::ip_from_addr(remote_addr) else {
            return Ok(());
        };
        self.check_ip(ip).map_err(|refusal| {
            debug!(target: "gossip", %remote_addr, %refusal, "Refusing a connection by its address");
            Self::refuse_inbound(refusal)
        })
    }

    /// Refuses a connection from a blocked or banned peer, the first point where its peer ID is
    /// known: once the handshake is done, and before any other behaviour sees the connection.
    ///
    /// Also checks the remote IP address again: the pending check ran before the handshake, and
    /// the address or its subnet may have been blocked while the handshake ran.
    fn handle_established_inbound_connection(
        &mut self,
        _connection_id: ConnectionId,
        peer: PeerId,
        _local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        if let Err(refusal) = self.check_peer(&peer) {
            debug!(target: "gossip", %peer, %remote_addr, %refusal, "Refusing a connection from a blocked or banned peer");
            return Err(Self::refuse_inbound(refusal));
        }
        if let Some(ip) = crate::ConnectionGater::ip_from_addr(remote_addr) &&
            let Err(refusal) = self.check_ip(ip)
        {
            debug!(target: "gossip", %peer, %remote_addr, %refusal, "Refusing a connection from an address blocked during its handshake");
            return Err(Self::refuse_inbound(refusal));
        }
        Ok(dummy::ConnectionHandler)
    }

    /// Refuses a connection we dialed to an address blocked while the dial was in flight.
    ///
    /// The peer isn't checked again here. Every dial names its peer, and the gate checks it before
    /// dialing. Blocking or banning a peer later calls `Swarm::disconnect_peer_id`, which also
    /// aborts the dials still pending to it, so they never get this far. Nothing aborts the dials
    /// to an address, so a block on an address or subnet is checked again. The allowed subnets
    /// are checked with it, though they don't change, so a dial outside them never gets here.
    fn handle_established_outbound_connection(
        &mut self,
        _connection_id: ConnectionId,
        _peer: PeerId,
        addr: &Multiaddr,
        _role_override: Endpoint,
        _port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        if let Some(ip) = crate::ConnectionGater::ip_from_addr(addr) &&
            let Err(refusal) = self.check_ip(ip)
        {
            debug!(target: "gossip", %addr, %refusal, "Refusing our connection to a blocked address");
            return Err(ConnectionDenied::new(refusal));
        }
        Ok(dummy::ConnectionHandler)
    }

    fn on_swarm_event(&mut self, _event: FromSwarm<'_>) {}

    fn on_connection_handler_event(
        &mut self,
        _peer_id: PeerId,
        _connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        match event {}
    }

    fn poll(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::multiaddr::Protocol;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use rstest::rstest;
    use std::time::Duration;

    /// A point where the swarm asks the gate about a connection.
    #[derive(Debug, Clone, Copy)]
    enum Hook {
        PendingInbound,
        EstablishedInbound,
        EstablishedOutbound,
    }

    impl Hook {
        /// Asks `gate` about a connection with `remote` at this point, and returns its refusal, if
        /// any.
        fn ask(self, gate: &mut Behaviour, remote: &Multiaddr) -> Option<DialError> {
            let local: Multiaddr = "/ip4/127.0.0.1/tcp/9222".parse().unwrap();
            let id = ConnectionId::new_unchecked(0);
            let peer = PeerId::random();
            let denied = match self {
                Self::PendingInbound => {
                    gate.handle_pending_inbound_connection(id, &local, remote).err()
                }
                Self::EstablishedInbound => {
                    gate.handle_established_inbound_connection(id, peer, &local, remote).err()
                }
                Self::EstablishedOutbound => gate
                    .handle_established_outbound_connection(
                        id,
                        peer,
                        remote,
                        Endpoint::Dialer,
                        PortUse::New,
                    )
                    .err(),
            };
            denied.map(|denied| denied.downcast::<DialError>().expect("a DialError"))
        }
    }

    /// With allowed subnets, every connection with an IP address outside them is refused, in
    /// either direction, and those inside are allowed. An IPv4-mapped IPv6 address counts as the
    /// IPv4 address in it.
    #[rstest]
    fn test_allowed_subnets_apply_to_every_connection(
        #[values(Hook::PendingInbound, Hook::EstablishedInbound, Hook::EstablishedOutbound)]
        hook: Hook,
        #[values(
            ("10.0.0.1", true),
            ("::ffff:10.0.0.1", true),
            ("2001:db8::1", true),
            ("192.168.0.1", false),
            ("2001:db9::1", false)
        )]
        remote: (&str, bool),
    ) {
        let (ip, allowed) = remote;
        let mut gate = Behaviour::restricted_to(vec![
            "10.0.0.0/8".parse().unwrap(),
            "2001:db8::/32".parse().unwrap(),
        ]);
        let remote = Multiaddr::empty()
            .with(Protocol::from(ip.parse::<IpAddr>().unwrap()))
            .with(Protocol::Tcp(40000));

        let refusal = hook.ask(&mut gate, &remote);
        if allowed {
            assert!(refusal.is_none(), "{refusal:?}");
        } else {
            assert!(
                matches!(refusal, Some(DialError::OutsideAllowedSubnets { .. })),
                "{refusal:?}"
            );
        }
    }

    /// An empty list of allowed subnets restricts nothing, unlike op-node, where setting
    /// `--p2p.netrestrict` to an empty value allows no address.
    #[test]
    fn test_no_allowed_subnets_allow_every_address() {
        let gate = Behaviour::restricted_to(Vec::new());
        for ip in ["10.0.0.1", "8.8.8.8", "::1", "2001:db8::1"] {
            assert!(gate.check_ip(ip.parse().unwrap()).is_ok(), "{ip}");
        }
    }

    /// A block applies inside the allowed subnets: an address in them that is blocked, by itself
    /// or by a subnet, is refused.
    #[rstest]
    #[case::address(|gate: &mut Behaviour| gate.block_addr("10.0.0.1".parse().unwrap()))]
    #[case::subnet(|gate: &mut Behaviour| gate.block_subnet("10.0.0.0/24".parse().unwrap()))]
    fn test_blocks_apply_inside_the_allowed_subnets(#[case] block: fn(&mut Behaviour)) {
        let mut gate = Behaviour::restricted_to(vec!["10.0.0.0/8".parse().unwrap()]);
        block(&mut gate);

        let refusal = gate.check_ip("10.0.0.1".parse().unwrap());
        assert!(
            matches!(
                refusal,
                Err(DialError::AddressBlocked { .. } | DialError::SubnetBlocked { .. })
            ),
            "{refusal:?}"
        );
        // Another address in the allowed subnets is still allowed.
        assert!(gate.check_ip("10.1.0.1".parse().unwrap()).is_ok());
    }

    /// The allowed subnets can't apply to an address without an IP, such as a `/memory` one,
    /// which is allowed, as by blocks.
    #[test]
    fn test_allowed_subnets_allow_addresses_without_ip() {
        let mut gate = Behaviour::restricted_to(vec!["10.0.0.0/8".parse().unwrap()]);
        let remote = Multiaddr::empty().with(Protocol::Memory(1));
        let refusal = Hook::PendingInbound.ask(&mut gate, &remote);
        assert!(refusal.is_none(), "{refusal:?}");
    }

    /// A connection that passed the check before its handshake, and then had its IP address or
    /// subnet blocked while the handshake ran, is refused once the handshake completes.
    #[rstest]
    #[case::address(|gate: &mut Behaviour| gate.block_addr("10.0.0.1".parse().unwrap()))]
    #[case::subnet(|gate: &mut Behaviour| gate.block_subnet("10.0.0.0/8".parse().unwrap()))]
    fn test_address_blocked_during_the_handshake_is_refused(#[case] block: fn(&mut Behaviour)) {
        let local: Multiaddr = "/ip4/127.0.0.1/tcp/9222".parse().unwrap();
        let remote: Multiaddr = "/ip4/10.0.0.1/tcp/40000".parse().unwrap();
        let mut gate = Behaviour::default();
        let id = ConnectionId::new_unchecked(0);
        assert!(gate.handle_pending_inbound_connection(id, &local, &remote).is_ok());

        block(&mut gate);
        let refused =
            gate.handle_established_inbound_connection(id, PeerId::random(), &local, &remote);
        let refusal = refused.err().and_then(|denied| denied.downcast::<DialError>().ok());
        assert!(
            matches!(
                refusal,
                Some(DialError::AddressBlocked { .. } | DialError::SubnetBlocked { .. })
            ),
            "{refusal:?}"
        );
    }

    /// Each inbound connection the gate refuses is counted under its reason.
    #[rstest]
    #[case::blocked_peer("blocked_peer", |gate: &mut Behaviour, peer: PeerId| gate.block_peer(peer))]
    #[case::banned_peer("banned_peer", |gate: &mut Behaviour, peer: PeerId| {
        gate.ban_peer(peer, Instant::now() + Duration::from_secs(60))
    })]
    #[case::blocked_address("blocked_address", |gate: &mut Behaviour, _: PeerId| gate.block_addr("10.0.0.1".parse().unwrap()))]
    #[case::blocked_subnet("blocked_subnet", |gate: &mut Behaviour, _: PeerId| gate.block_subnet("10.0.0.0/8".parse().unwrap()))]
    #[case::outside_allowed_subnets("outside_allowed_subnets", |gate: &mut Behaviour, _: PeerId| {
        *gate = Behaviour::restricted_to(vec!["192.168.0.0/16".parse().unwrap()])
    })]
    fn test_refused_inbound_connections_are_counted_by_reason(
        #[case] reason: &str,
        #[case] block: fn(&mut Behaviour, PeerId),
    ) {
        let peer = PeerId::random();
        let local: Multiaddr = "/ip4/127.0.0.1/tcp/9222".parse().unwrap();
        let remote: Multiaddr = "/ip4/10.0.0.1/tcp/40000".parse().unwrap();
        let mut gate = Behaviour::default();
        block(&mut gate, peer);

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            // The swarm asks before the handshake, then once the peer ID is known.
            let id = ConnectionId::new_unchecked(0);
            let refused = gate.handle_pending_inbound_connection(id, &local, &remote).is_err() ||
                gate.handle_established_inbound_connection(id, peer, &local, &remote).is_err();
            assert!(refused, "the gate let the connection in");
        });

        let counted: Vec<_> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == crate::Metrics::INBOUND_CONNECTIONS_REFUSED)
            .map(|(key, _, _, value)| {
                let label =
                    key.key().labels().find(|l| l.key() == "reason").map(|l| l.value().to_owned());
                (label, value)
            })
            .collect();
        assert_eq!(counted, vec![(Some(reason.to_owned()), DebugValue::Counter(1))]);
    }

    #[test]
    fn test_is_in_blocked_subnet_ipv4() {
        let mut gate = Behaviour::default();
        gate.block_subnet("192.168.1.0/24".parse().unwrap());
        gate.block_subnet("10.0.0.0/8".parse().unwrap());
        gate.block_subnet("172.16.0.0/16".parse().unwrap());
        let in_blocked_subnet = |ip: &str| gate.is_in_blocked_subnet(&ip.parse().unwrap());

        // IP in blocked subnet
        assert!(in_blocked_subnet("192.168.1.100"));
        assert!(in_blocked_subnet("10.0.0.5"));
        assert!(in_blocked_subnet("172.16.255.255"));

        // IP not in any blocked subnet
        assert!(!in_blocked_subnet("192.168.2.1"));
        assert!(!in_blocked_subnet("172.17.0.1"));
        assert!(!in_blocked_subnet("8.8.8.8"));
    }

    #[test]
    fn test_is_in_blocked_subnet_ipv6() {
        let mut gate = Behaviour::default();
        // The first 32 bits are the network: the documentation prefix, 2001:db8::/32.
        gate.block_subnet("2001:db8::/32".parse().unwrap());
        let in_blocked_subnet = |ip: &str| gate.is_in_blocked_subnet(&ip.parse().unwrap());

        assert!(in_blocked_subnet("2001:db8::1"));
        assert!(in_blocked_subnet("2001:db8:ffff:ffff::1"));
        assert!(!in_blocked_subnet("2001:db9::1"));
        assert!(!in_blocked_subnet("::1"));
    }

    /// A subnet only contains addresses of its own family.
    #[test]
    fn test_blocked_subnet_does_not_cross_ip_families() {
        let mut gate = Behaviour::default();
        gate.block_subnet("10.0.0.0/8".parse().unwrap());
        gate.block_subnet("2001:db8::/32".parse().unwrap());
        let in_blocked_subnet = |ip: &str| gate.is_in_blocked_subnet(&ip.parse().unwrap());

        // The IPv4 address 32.1.13.184 has the same first 32 bits as 2001:db8::.
        assert!(!in_blocked_subnet("32.1.13.184"));
        assert!(!in_blocked_subnet("2001:db9::1"));
    }

    /// An IPv4-mapped IPv6 address, such as `::ffff:10.0.0.1`, means the IPv4 address in it, in a
    /// block and in a check. Without that, blocking one would never match: libp2p-tcp makes its
    /// IPv6 sockets IPv6-only, so IPv4 peers always arrive as `/ip4/...`.
    #[test]
    fn test_ipv4_mapped_addresses_mean_their_ipv4_address() {
        let mut gate = Behaviour::default();
        gate.block_addr("::ffff:10.0.0.1".parse().unwrap());
        gate.block_subnet("::ffff:192.168.0.0/112".parse().unwrap());
        gate.block_subnet("172.16.0.0/12".parse().unwrap());
        let check = |ip: &str| gate.check_ip(ip.parse().unwrap());

        assert!(matches!(check("10.0.0.1"), Err(DialError::AddressBlocked { .. })));
        assert!(matches!(check("192.168.3.4"), Err(DialError::SubnetBlocked { .. })));
        assert!(matches!(check("::ffff:172.16.0.1"), Err(DialError::SubnetBlocked { .. })));
        assert!(check("10.0.0.2").is_ok());
        // Listed as the IPv4 address and subnet they block.
        assert_eq!(gate.list_blocked_addrs(), vec!["10.0.0.1".parse().unwrap()]);
        assert!(gate.list_blocked_subnets().contains(&"192.168.0.0/16".parse().unwrap()));

        gate.unblock_addr(&"::ffff:10.0.0.1".parse().unwrap());
        assert!(gate.check_ip("10.0.0.1".parse().unwrap()).is_ok());
    }

    /// A subnet keeps the host bits it was given, as op-node's does, whether it was given as an
    /// IPv4 subnet or as the IPv4-mapped IPv6 one. So both forms list the same, and either form
    /// unblocks it.
    #[rstest]
    #[case::ipv4("10.0.0.1/8")]
    #[case::ipv4_mapped("::ffff:10.0.0.1/104")]
    fn test_subnet_keeps_its_host_bits(#[case] subnet: &str) {
        let mut gate = Behaviour::default();
        gate.block_subnet(subnet.parse().unwrap());
        assert_eq!(gate.list_blocked_subnets(), vec!["10.0.0.1/8".parse().unwrap()]);

        gate.unblock_subnet(&"10.0.0.1/8".parse().unwrap());
        assert!(gate.list_blocked_subnets().is_empty());
    }

    #[test]
    fn test_is_blocked() {
        let mut gate = Behaviour::default();
        let peer_id = PeerId::random();
        let ip: CanonicalIp = "10.0.0.1".parse().unwrap();
        assert!(!gate.is_blocked_peer(&peer_id));
        assert!(!gate.is_blocked_addr(&ip));

        gate.block_peer(peer_id);
        gate.block_addr(ip);
        assert!(gate.is_blocked_peer(&peer_id));
        assert!(gate.is_blocked_addr(&ip));

        gate.unblock_peer(&peer_id);
        gate.unblock_addr(&ip);
        assert!(!gate.is_blocked_peer(&peer_id));
        assert!(!gate.is_blocked_addr(&ip));

        // Only an address blocked by itself counts, not one in a blocked subnet.
        gate.block_subnet("10.0.0.0/8".parse().unwrap());
        assert!(!gate.is_blocked_addr(&ip));
    }
}

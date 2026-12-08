//! Connection gating for the libp2p gossip swarm.
//!
//! Two parts decide which connections the swarm makes and keeps:
//!
//! - The gate [`Behaviour`] holds the peers, IP addresses and subnets the operator blocked, the
//!   subnets it allows, the protected peers, the inbound handshakes running, the connected peers,
//!   and the unprotected peers per subnet. It is a [`NetworkBehaviour`], a field of the gossip
//!   [`crate::Behaviour`], and its docs say why.
//! - A [`ConnectionGate`] keeps the driver's dial bookkeeping: which peers are being dialed, and
//!   how often each address was dialed. Before each dial, it checks the peer, and then each of its
//!   addresses, against the gate [`Behaviour`].

use crate::{ConnectionGater, DialError, PeerLimits};
use kona_peers::{AllowedSubnets, CanonicalIp, CanonicalNet, PeersPerSubnet};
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
    task::{Context, Poll},
};
use tokio::time::Instant;

/// The most inbound connections one peer may have open, protected or not. Two, so that a peer that
/// restarts can dial again while its old connection lingers until it is noticed dead; a connection
/// we dialed doesn't count. Duplicate closing leaves the connections one peer dialed open, so
/// without a limit a connected peer could open them without end. go-libp2p allows 8 by default.
const MAX_INBOUND_CONNECTIONS_PER_PEER: usize = 2;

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
    /// `gate` refuses neither its IP nor a new peer in its subnet. Returns the reason in a
    /// [`DialError`] if not.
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

    /// Returns the peers being dialed, from [`Self::dialing`] until [`Self::remove_dial`].
    fn current_dials(&self) -> impl Iterator<Item = &PeerId>;
}

/// The peers, IP addresses and subnets the operator blocked, the peers banned for their score, the
/// subnets the operator allows, the protected peers, the inbound handshakes running, the connected
/// peers, and the unprotected peers per subnet.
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
    /// `--p2p.netrestrict`. Fixed when the gate is made.
    allowed_subnets: AllowedSubnets,
    /// The protected peers: the static peers, and those protected through `opp2p_protectPeer`.
    /// Protection keeps a peer out of the peer limits, so it isn't counted or trimmed, and
    /// exempts it from the redial limit.
    protected_peers: HashSet<PeerId>,
    /// The inbound handshakes running, and the connected peers.
    inbound: Inbound,
    /// The peers counted per subnet, see [`Subnets`].
    subnets: Subnets,
}

impl Behaviour {
    /// Returns a gate that refuses every IP address that `allowed_subnets` doesn't allow.
    pub fn restricted_to(allowed_subnets: AllowedSubnets) -> Self {
        Self { allowed_subnets, ..Self::default() }
    }

    /// Sets the most inbound handshakes running at once, and the most unprotected peers with an
    /// inbound connection, `hi` by default, see [`PeerLimits`].
    pub const fn with_max_inbound(mut self, max_inbound: usize) -> Self {
        self.inbound.max = max_inbound;
        self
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

    /// Protects a peer. It no longer counts toward its subnet's limit.
    pub fn protect_peer(&mut self, peer_id: PeerId) {
        self.protected_peers.insert(peer_id);
        self.subnets.remove(&peer_id);
        debug!(target: "gossip", peer=?peer_id, "Protected peer");
    }

    /// Removes the protection of a peer. It counts toward its subnet's limit from its next
    /// connection or dial on, not by the ones open now, so if its subnet is full by then, that
    /// connection or dial is refused.
    pub fn unprotect_peer(&mut self, peer_id: &PeerId) {
        self.protected_peers.remove(peer_id);
        debug!(target: "gossip", peer=?peer_id, "Unprotected peer");
    }

    /// Lists the protected peers.
    pub fn list_protected_peers(&self) -> Vec<PeerId> {
        self.protected_peers.iter().copied().collect()
    }

    /// Returns whether a peer is protected.
    pub fn is_protected_peer(&self, peer_id: &PeerId) -> bool {
        self.protected_peers.contains(peer_id)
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
    pub(crate) fn check_ip(&self, ip: CanonicalIp) -> Result<(), DialError> {
        if self.is_blocked_addr(&ip) {
            return Err(DialError::AddressBlocked { ip });
        }
        if self.is_in_blocked_subnet(&ip) {
            return Err(DialError::SubnetBlocked { ip });
        }
        if !self.allowed_subnets.allows(&ip) {
            return Err(DialError::OutsideAllowedSubnets { ip });
        }
        Ok(())
    }

    /// Returns why the gate refuses to dial `peer_id` at `ip`, once [`Self::check_peer`] allows the
    /// peer: `ip` is blocked by itself, lies in a blocked subnet, or lies outside the allowed
    /// subnets, or `peer_id` is unprotected and the subnet of `ip` has as many unprotected peers as
    /// [`PeersPerSubnet`] allows. A dial is only ever made to a peer that is neither connected nor
    /// being dialed, so it would count as a new peer.
    pub fn check_addr(&self, peer_id: &PeerId, ip: CanonicalIp) -> Result<(), DialError> {
        self.check_ip(ip)?;
        if self.is_protected_peer(peer_id) {
            return Ok(());
        }
        self.subnets.check(ip)
    }

    /// Returns [`Self::check_peer`] and [`Self::check_addr`] as a check of new peers at their IPs,
    /// for discovery to leave out the records gossip would refuse, see
    /// [`GossipDriver::discovered_dial_filter`](crate::GossipDriver::discovered_dial_filter).
    ///
    /// It checks a copy of the gate, which counts each unprotected peer it accepts, so that the
    /// records it accepts together don't overfill a subnet either. The gate doesn't change. The
    /// copy leaves out the inbound connections and the dials in flight, which only the swarm's
    /// hooks check.
    pub(crate) fn dial_filter(&self) -> impl FnMut(PeerId, CanonicalIp) -> bool + Send + 'static {
        let Self {
            blocked_peers,
            blocked_addrs,
            blocked_subnets,
            banned_peers,
            allowed_subnets,
            protected_peers,
            inbound: _,
            subnets: Subnets { peers, dials: _ },
        } = self;
        let mut gate = Self {
            blocked_peers: blocked_peers.clone(),
            blocked_addrs: blocked_addrs.clone(),
            blocked_subnets: blocked_subnets.clone(),
            banned_peers: banned_peers.clone(),
            allowed_subnets: allowed_subnets.clone(),
            protected_peers: protected_peers.clone(),
            inbound: Inbound::default(),
            subnets: Subnets { peers: peers.clone(), dials: HashMap::new() },
        };
        move |peer_id, ip| {
            gate.check_peer(&peer_id).is_ok() &&
                gate.check_ip(ip).is_ok() &&
                (gate.is_protected_peer(&peer_id) || gate.subnets.peers.try_add(peer_id, ip))
        }
    }

    /// Returns whether an IP address lies in a blocked subnet.
    pub fn is_in_blocked_subnet(&self, ip: &CanonicalIp) -> bool {
        self.blocked_subnets.iter().any(|subnet| subnet.contains(ip))
    }

    /// Counts an inbound connection the gate refuses, by its reason, and wraps the refusal for
    /// the swarm.
    fn refuse_inbound(refusal: DialError) -> ConnectionDenied {
        metrics::counter!(crate::Metrics::INBOUND_CONNECTIONS_REFUSED, "reason" => refusal.reason())
            .increment(1);
        ConnectionDenied::new(refusal)
    }
}

/// Refuses inbound connections from blocked or banned peers, from blocked IP addresses and subnets,
/// from outside the allowed subnets, beyond the inbound handshakes it allows at once, from new
/// unprotected peers beyond the inbound peers it allows, from any peer beyond the inbound
/// connections it allows one peer, and from new unprotected peers in a subnet that has as many as
/// it allows. Refuses our own dials to new unprotected peers in such a subnet, and our own
/// connections to addresses blocked while we dialed them. Has no protocol or events of its own.
///
/// A refusal is a [`DialError`], as a dial the gate refuses gets, in the
/// [`ListenError::Denied`](libp2p::swarm::ListenError::Denied) the swarm reports.
impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = dummy::ConnectionHandler;
    type ToSwarm = Infallible;

    /// Refuses a connection from a blocked IP address or subnet before the handshake, from the
    /// remote address alone, as op-node's `InterceptAccept` does, and one from outside the allowed
    /// networks, as geth's `checkInboundConn` does: op-node applies `--p2p.netrestrict` only to
    /// discovery. An address without an IP, such as a `/memory` one, passes these, as in
    /// go-libp2p's basic gater.
    ///
    /// Then refuses it if the most inbound handshakes the gate allows are running already, `hi`,
    /// see [`PeerLimits`]. The peer isn't known yet, so every handshake counts, a protected
    /// peer's too. libp2p's connection timeout, 10 s for the transports the builder makes, ends a
    /// handshake that stalls.
    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        _local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        if let Some(ip) = ConnectionGater::ip_from_addr(remote_addr) &&
            let Err(refusal) = self.check_ip(ip)
        {
            debug!(target: "gossip", %remote_addr, %refusal, "Refusing a connection by its address");
            return Err(Self::refuse_inbound(refusal));
        }
        self.inbound.start_handshake(connection_id).map_err(|refusal| {
            debug!(target: "gossip", %remote_addr, %refusal, "Refusing a connection while the inbound handshakes are full");
            Self::refuse_inbound(refusal)
        })
    }

    /// Refuses a connection from a blocked or banned peer, the first point where its peer ID is
    /// known: once the handshake is done, and before any other behaviour sees the connection.
    ///
    /// Also checks the remote IP address again: the pending check ran before the handshake, and
    /// the address or its subnet may have been blocked while the handshake ran.
    ///
    /// Then refuses an unprotected peer without an inbound connection open if the most
    /// unprotected peers with one the gate allows have one already, `hi`, see [`PeerLimits`]. A
    /// peer counts once, however many inbound connections it has, so its next one is let in. A
    /// peer connected only through our dial counts as new: at the limit its connection is
    /// refused, and ours, which a duplicate would have competed with, stays open. Any peer,
    /// protected or not, is refused an inbound connection beyond its second.
    ///
    /// Last, refuses a new unprotected peer from a subnet that has as many counted peers as
    /// [`PeersPerSubnet`] allows, and counts it otherwise. A peer counted already, by a connection
    /// or dial the gate let in while it was unprotected, is let in.
    ///
    /// Either way, its handshake no longer counts.
    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        _local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inbound.end_handshake(&connection_id);
        if let Err(refusal) = self.check_peer(&peer) {
            debug!(target: "gossip", %peer, %remote_addr, %refusal, "Refusing a connection from a blocked or banned peer");
            return Err(Self::refuse_inbound(refusal));
        }
        if let Some(ip) = ConnectionGater::ip_from_addr(remote_addr) &&
            let Err(refusal) = self.check_ip(ip)
        {
            debug!(target: "gossip", %peer, %remote_addr, %refusal, "Refusing a connection from an address blocked during its handshake");
            return Err(Self::refuse_inbound(refusal));
        }
        if let Err(refusal) = self.inbound.check_peer(&peer, &self.protected_peers) {
            debug!(target: "gossip", %peer, %remote_addr, %refusal, "Refusing a connection while the inbound peers are full");
            return Err(Self::refuse_inbound(refusal));
        }
        if !self.is_protected_peer(&peer) &&
            let Some(ip) = ConnectionGater::ip_from_addr(remote_addr) &&
            let Err(refusal) = self.subnets.try_add(peer, ip)
        {
            debug!(target: "gossip", %peer, %remote_addr, %refusal, "Refusing a connection while its subnet is full");
            return Err(Self::refuse_inbound(refusal));
        }
        Ok(dummy::ConnectionHandler)
    }

    /// Counts the peer of a dial toward the subnet of its first address with an IP, until the dial
    /// fails, or the peer's last connection closes, unless the peer is protected. Refuses the dial
    /// if that subnet has as many unprotected peers as [`PeersPerSubnet`] allows, though the
    /// driver checks with [`Behaviour::check_addr`] before it dials.
    ///
    /// The first address stands for the peer: a dial to a discovered peer carries one address.
    /// Only `opp2p_connectPeer` with a DNS name can carry more, one per IP it resolves to, and
    /// libp2p keeps whichever connects first, so such a peer may count in another subnet than the
    /// one it connected from. Static peers can have several addresses too, but are protected.
    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        addresses: &[Multiaddr],
        _effective_role: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        if let Some(peer) = maybe_peer &&
            !self.is_protected_peer(&peer) &&
            let Some(ip) = addresses.iter().find_map(ConnectionGater::ip_from_addr)
        {
            self.subnets.try_add_dial(connection_id, peer, ip).map_err(|refusal| {
                debug!(target: "gossip", %peer, ?addresses, %refusal, "Refusing our dial while its subnet is full");
                ConnectionDenied::new(refusal)
            })?;
        }
        Ok(Vec::new())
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
        if let Some(ip) = ConnectionGater::ip_from_addr(addr) &&
            let Err(refusal) = self.check_ip(ip)
        {
            debug!(target: "gossip", %addr, %refusal, "Refusing our connection to a blocked address");
            return Err(ConnectionDenied::new(refusal));
        }
        Ok(dummy::ConnectionHandler)
    }

    /// Keeps the connected peers and their inbound connections: the swarm reports a connection
    /// once every behaviour has let it in, in the same step, so the count is up to date by the next
    /// connection the gate is asked about.
    ///
    /// Also stops counting the handshake of an inbound connection that failed: the swarm reports
    /// one that fails or times out, and one another behaviour refuses, whose handshake the gate may
    /// have let in.
    ///
    /// Then stops counting a peer toward its subnet once it has neither a connection open nor a
    /// dial of ours in flight: after a connection closes, a dial fails, or an inbound connection
    /// fails, which the swarm also reports when another behaviour refuses one the gate let in.
    fn on_swarm_event(&mut self, event: FromSwarm<'_>) {
        self.inbound.on_swarm_event(&event);
        self.subnets.on_swarm_event(&event, &self.inbound);
    }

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

/// The inbound connections the gate counts toward [`PeerLimits::max_inbound`]: the handshakes
/// running, and the connected peers with how many inbound connections each has open.
#[derive(Debug, Clone)]
struct Inbound {
    /// The most inbound handshakes running at once, and the most unprotected peers with an
    /// inbound connection.
    max: usize,
    /// The inbound connections let in before their handshake, until it completes or fails.
    pending: HashSet<ConnectionId>,
    /// The connected peers, and how many inbound connections each has open, kept from the
    /// swarm's connection events.
    connected_peers: HashMap<PeerId, usize>,
}

impl Default for Inbound {
    fn default() -> Self {
        Self {
            max: PeerLimits::DEFAULT.max_inbound(),
            pending: HashSet::new(),
            connected_peers: HashMap::new(),
        }
    }
}

impl Inbound {
    /// Counts the handshake of `connection_id`, unless `max` handshakes are running already.
    fn start_handshake(&mut self, connection_id: ConnectionId) -> Result<(), DialError> {
        if self.pending.len() >= self.max {
            return Err(DialError::InboundHandshakeLimit { limit: self.max });
        }
        self.pending.insert(connection_id);
        Ok(())
    }

    /// Stops counting the handshake of `connection_id`.
    fn end_handshake(&mut self, connection_id: &ConnectionId) {
        self.pending.remove(connection_id);
    }

    /// Returns whether `peer` has a connection open, in either direction.
    fn is_connected(&self, peer: &PeerId) -> bool {
        self.connected_peers.contains_key(peer)
    }

    /// Returns why a new inbound connection from `peer` is refused: it has
    /// [`MAX_INBOUND_CONNECTIONS_PER_PEER`] open already, or it is unprotected, has no inbound
    /// connection open yet, and `max` unprotected peers have one already.
    fn check_peer(&self, peer: &PeerId, protected: &HashSet<PeerId>) -> Result<(), DialError> {
        let open = self.connected_peers.get(peer).copied().unwrap_or_default();
        if open >= MAX_INBOUND_CONNECTIONS_PER_PEER {
            return Err(DialError::InboundConnectionsPerPeerLimit {
                peer_id: *peer,
                limit: MAX_INBOUND_CONNECTIONS_PER_PEER,
            });
        }
        if protected.contains(peer) || open > 0 {
            return Ok(());
        }
        let inbound_peers = self
            .connected_peers
            .iter()
            .filter(|(peer_id, inbound)| **inbound > 0 && !protected.contains(peer_id))
            .count();
        if inbound_peers >= self.max {
            return Err(DialError::InboundPeerLimit { limit: self.max });
        }
        Ok(())
    }

    /// Keeps the connected peers from the swarm's connection events, and stops counting the
    /// handshake of an inbound connection that failed.
    fn on_swarm_event(&mut self, event: &FromSwarm<'_>) {
        match event {
            FromSwarm::ConnectionEstablished(established) => {
                let inbound = self.connected_peers.entry(established.peer_id).or_default();
                *inbound += usize::from(established.endpoint.is_listener());
            }
            FromSwarm::ConnectionClosed(closed) => {
                if closed.remaining_established == 0 {
                    self.connected_peers.remove(&closed.peer_id);
                } else if closed.endpoint.is_listener() &&
                    let Some(inbound) = self.connected_peers.get_mut(&closed.peer_id)
                {
                    *inbound = inbound.saturating_sub(1);
                }
            }
            FromSwarm::ListenFailure(failure) => self.end_handshake(&failure.connection_id),
            _ => {}
        }
    }
}

/// The peers the gate counts per subnet, see [`PeersPerSubnet`]: each peer it let in unprotected,
/// by an inbound connection or a dial, until the peer has neither a connection open nor a dial in
/// flight, or is protected. A connected peer isn't counted if it was unprotected since, or if the
/// gate counted none of its connections: those at non-public addresses, or dials without a peer
/// ID.
#[derive(Debug, Clone, Default)]
struct Subnets {
    /// The unprotected peers per subnet.
    peers: PeersPerSubnet,
    /// Our dials in flight that counted their peer, until they connect or fail.
    dials: HashMap<ConnectionId, PeerId>,
}

impl Subnets {
    /// Returns why a new peer at `ip` is refused: its subnet is full.
    fn check(&self, ip: CanonicalIp) -> Result<(), DialError> {
        if self.peers.has_room(&ip) { Ok(()) } else { Err(self.refusal(ip)) }
    }

    /// Counts `peer` at `ip`, unless it is new and its subnet is full.
    fn try_add(&mut self, peer: PeerId, ip: CanonicalIp) -> Result<(), DialError> {
        if self.peers.try_add(peer, ip) { Ok(()) } else { Err(self.refusal(ip)) }
    }

    /// Counts the peer of our dial `connection_id` at `ip`, unless it is new and its subnet is
    /// full, and keeps the dial in flight until it connects or fails.
    fn try_add_dial(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        ip: CanonicalIp,
    ) -> Result<(), DialError> {
        self.try_add(peer, ip)?;
        self.dials.insert(connection_id, peer);
        Ok(())
    }

    /// Stops counting `peer`, whatever its connections and dials, as when it is protected.
    fn remove(&mut self, peer: &PeerId) {
        self.peers.remove(peer);
    }

    /// Returns the refusal of a new peer at `ip`.
    fn refusal(&self, ip: CanonicalIp) -> DialError {
        let subnet = PeersPerSubnet::subnet(&ip);
        DialError::PeersPerSubnetLimit { ip, subnet, limit: self.peers.limit().get() }
    }

    /// Forgets the dials that connected or failed, and stops counting a peer that has neither a
    /// connection open, as `inbound` keeps them, nor a dial in flight. `inbound` must have seen
    /// the event already.
    fn on_swarm_event(&mut self, event: &FromSwarm<'_>, inbound: &Inbound) {
        let peer = match event {
            FromSwarm::ConnectionEstablished(established) => {
                self.dials.remove(&established.connection_id);
                None
            }
            FromSwarm::DialFailure(failure) => {
                self.dials.remove(&failure.connection_id);
                failure.peer_id
            }
            FromSwarm::ListenFailure(failure) => failure.peer_id,
            FromSwarm::ConnectionClosed(closed) => Some(closed.peer_id),
            _ => None,
        };
        if let Some(peer) = peer &&
            !inbound.is_connected(&peer) &&
            !self.dials.values().any(|dialed| *dialed == peer)
        {
            self.peers.remove(&peer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::{
        core::ConnectedPoint,
        multiaddr::Protocol,
        swarm::{
            ListenError,
            behaviour::{ConnectionClosed, ConnectionEstablished, DialFailure, ListenFailure},
        },
    };
    use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
    use rstest::rstest;
    use std::{net::IpAddr, time::Duration};

    /// A public address. Only peers at public addresses count toward their subnet's limit: at a
    /// private one, such as `10.0.0.1`, they never would.
    const PUBLIC_IP: &str = "1.2.3.1";
    /// Another public address in the /24 of [`PUBLIC_IP`].
    const SAME_SUBNET_IP: &str = "1.2.3.2";
    /// The /24 of [`PUBLIC_IP`] and [`SAME_SUBNET_IP`].
    const PUBLIC_SUBNET: &str = "1.2.3.0/24";
    /// A public address in the next /24.
    const OTHER_SUBNET_IP: &str = "1.2.4.1";
    /// An address that isn't public, so peers at it never count toward a subnet's limit.
    const LOOPBACK_IP: &str = "127.0.0.1";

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
    #[case::v4_inside("10.0.0.1", None)]
    #[case::mapped_v4_inside("::ffff:10.0.0.1", None)]
    #[case::v6_inside("2001:db8::1", None)]
    #[case::v4_outside("192.168.0.1", Some("outside_allowed_subnets"))]
    #[case::v6_outside("2001:db9::1", Some("outside_allowed_subnets"))]
    fn test_allowed_subnets_apply_to_every_connection(
        #[case] ip: &str,
        #[case] refusal: Option<&str>,
        #[values(Hook::PendingInbound, Hook::EstablishedInbound, Hook::EstablishedOutbound)]
        hook: Hook,
    ) {
        let mut gate = Behaviour::restricted_to(
            vec!["10.0.0.0/8".parse().unwrap(), "2001:db8::/32".parse().unwrap()].into(),
        );
        let remote = Multiaddr::empty()
            .with(Protocol::from(ip.parse::<IpAddr>().unwrap()))
            .with(Protocol::Tcp(40000));

        assert_eq!(hook.ask(&mut gate, &remote).as_ref().map(DialError::reason), refusal);
    }

    /// An empty list of allowed subnets restricts nothing, unlike op-node, where setting
    /// `--p2p.netrestrict` to an empty value allows no address.
    #[rstest]
    #[case::private_v4("10.0.0.1")]
    #[case::public_v4("8.8.8.8")]
    #[case::loopback_v6("::1")]
    #[case::documentation_v6("2001:db8::1")]
    fn test_no_allowed_subnets_allow_every_address(#[case] ip: &str) {
        let gate = Behaviour::restricted_to(AllowedSubnets::default());
        assert!(gate.check_ip(ip.parse().unwrap()).is_ok());
    }

    /// A block applies inside the allowed subnets: an address in them that is blocked, by itself
    /// or by a subnet, is refused.
    #[rstest]
    #[case::address(|gate: &mut Behaviour| gate.block_addr("10.0.0.1".parse().unwrap()))]
    #[case::subnet(|gate: &mut Behaviour| gate.block_subnet("10.0.0.0/24".parse().unwrap()))]
    fn test_blocks_apply_inside_the_allowed_subnets(#[case] block: fn(&mut Behaviour)) {
        let mut gate = Behaviour::restricted_to(vec!["10.0.0.0/8".parse().unwrap()].into());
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
        let mut gate = Behaviour::restricted_to(vec!["10.0.0.0/8".parse().unwrap()].into());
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
    #[case::blocked_address("blocked_address", |gate: &mut Behaviour, _: PeerId| gate.block_addr(PUBLIC_IP.parse().unwrap()))]
    #[case::blocked_subnet("blocked_subnet", |gate: &mut Behaviour, _: PeerId| gate.block_subnet(PUBLIC_SUBNET.parse().unwrap()))]
    #[case::outside_allowed_subnets("outside_allowed_subnets", |gate: &mut Behaviour, _: PeerId| {
        *gate = Behaviour::restricted_to(vec!["192.168.0.0/16".parse().unwrap()].into())
    })]
    #[case::inbound_handshakes("inbound_handshakes", |gate: &mut Behaviour, _: PeerId| {
        *gate = Behaviour::default().with_max_inbound(1);
        pending(gate, 1).expect("the first handshake is let in");
    })]
    #[case::inbound_peers("inbound_peers", |gate: &mut Behaviour, _: PeerId| {
        *gate = Behaviour::default().with_max_inbound(1);
        establish(gate, PeerId::random(), 1, true);
    })]
    #[case::inbound_connections_per_peer("inbound_connections_per_peer", |gate: &mut Behaviour, peer: PeerId| {
        establish(gate, peer, 1, true);
        establish(gate, peer, 2, true);
    })]
    #[case::peers_per_subnet("peers_per_subnet", |gate: &mut Behaviour, _: PeerId| {
        *gate = subnet_limit_one();
        Direction::Inbound.connect(gate, PeerId::random(), 1, SAME_SUBNET_IP).expect("let in");
    })]
    fn test_refused_inbound_connections_are_counted_by_reason(
        #[case] reason: &str,
        #[case] refuse: fn(&mut Behaviour, PeerId),
    ) {
        let peer = PeerId::random();
        let local: Multiaddr = "/ip4/127.0.0.1/tcp/9222".parse().unwrap();
        let remote: Multiaddr = format!("/ip4/{PUBLIC_IP}/tcp/40000").parse().unwrap();
        let mut gate = Behaviour::default();
        refuse(&mut gate, peer);

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            // The swarm asks before the handshake, then once the peer ID is known.
            let id = ConnectionId::new_unchecked(0);
            let refused = gate.handle_pending_inbound_connection(id, &local, &remote).is_err() ||
                gate.handle_established_inbound_connection(id, peer, &local, &remote).is_err();
            assert!(refused, "the gate let the connection in");
        });

        assert_eq!(refusals(&snapshotter), vec![(Some(reason.to_owned()), DebugValue::Counter(1))]);

        // The reason is counted from zero at startup, so that an alert on it has a series before
        // the first refusal.
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, crate::Metrics::zero);
        let zeroed = (Some(reason.to_owned()), DebugValue::Counter(0));
        assert!(refusals(&snapshotter).contains(&zeroed), "{reason} isn't counted from zero");
    }

    /// The gate lets in as many inbound handshakes at once as its maximum, and refuses the next.
    /// Connections without an IP address count too.
    #[test]
    fn test_inbound_handshakes_are_capped() {
        let mut gate = Behaviour::default().with_max_inbound(2);
        assert!(pending(&mut gate, 0).is_ok());
        assert!(pending(&mut gate, 1).is_ok());

        assert!(matches!(
            pending(&mut gate, 2),
            Err(DialError::InboundHandshakeLimit { limit: 2 })
        ));
    }

    /// A handshake that completes, whether the gate then lets the connection in or not, or that
    /// fails, frees its slot.
    #[rstest]
    #[case::established(|gate: &mut Behaviour, id: usize| {
        established_inbound(gate, PeerId::random(), id).expect("let in");
    })]
    #[case::established_and_refused(|gate: &mut Behaviour, id: usize| {
        let peer = PeerId::random();
        gate.block_peer(peer);
        established_inbound(gate, peer, id).expect_err("refused");
    })]
    #[case::failed(|gate: &mut Behaviour, id: usize| {
        let (local, remote) = memory_addrs();
        gate.on_swarm_event(FromSwarm::ListenFailure(ListenFailure {
            local_addr: &local,
            send_back_addr: &remote,
            error: &ListenError::Aborted,
            connection_id: ConnectionId::new_unchecked(id),
            peer_id: None,
        }));
    })]
    fn test_a_finished_handshake_frees_its_slot(#[case] finish: fn(&mut Behaviour, usize)) {
        let mut gate = Behaviour::default().with_max_inbound(1);
        pending(&mut gate, 0).expect("the first handshake is let in");

        finish(&mut gate, 0);

        assert!(pending(&mut gate, 1).is_ok());
    }

    /// A connection refused before its handshake, here for its address, takes no slot.
    #[test]
    fn test_a_refused_connection_takes_no_slot() {
        let mut gate = Behaviour::default().with_max_inbound(1);
        gate.block_addr("10.0.0.1".parse().unwrap());
        let local: Multiaddr = "/ip4/127.0.0.1/tcp/9222".parse().unwrap();
        let blocked: Multiaddr = "/ip4/10.0.0.1/tcp/40000".parse().unwrap();
        let id = ConnectionId::new_unchecked(0);
        assert!(gate.handle_pending_inbound_connection(id, &local, &blocked).is_err());

        assert!(pending(&mut gate, 1).is_ok());
    }

    /// At `max_inbound` 1, with one unprotected peer that dialed in, a new unprotected peer is
    /// refused once its handshake completes, and so is a peer connected only through our dial. A
    /// protected peer, and the peer that dialed in, are let in. Each case returns the peer that
    /// dials, given the one that dialed in.
    #[rstest]
    #[case::new_peer(|_: &mut Behaviour, _: PeerId| PeerId::random(), Err("inbound_peers"))]
    #[case::protected_peer(|gate: &mut Behaviour, _: PeerId| {
        let peer = PeerId::random();
        gate.protect_peer(peer);
        peer
    }, Ok(()))]
    #[case::peer_that_dialed_in(|_: &mut Behaviour, dialed_in: PeerId| dialed_in, Ok(()))]
    #[case::peer_we_dialed(|gate: &mut Behaviour, _: PeerId| {
        let peer = PeerId::random();
        establish(gate, peer, 1, false);
        peer
    }, Err("inbound_peers"))]
    fn test_inbound_peers_are_capped(
        #[case] dialer: fn(&mut Behaviour, PeerId) -> PeerId,
        #[case] expected: Result<(), &str>,
    ) {
        let mut gate = Behaviour::default().with_max_inbound(1);
        let dialed_in = PeerId::random();
        establish(&mut gate, dialed_in, 0, true);
        let peer = dialer(&mut gate, dialed_in);

        let result = established_inbound(&mut gate, peer, 2);

        assert_eq!(result.map_err(|refusal| refusal.reason()), expected);
    }

    /// Protected peers that dialed in aren't counted toward the inbound peers.
    #[test]
    fn test_protected_inbound_peers_dont_count() {
        let mut gate = Behaviour::default().with_max_inbound(1);
        for id in 0..2 {
            let peer = PeerId::random();
            gate.protect_peer(peer);
            establish(&mut gate, peer, id, true);
        }

        assert!(established_inbound(&mut gate, PeerId::random(), 2).is_ok());
    }

    /// A peer that dialed in, with connection 0, stops counting toward the inbound peers once its
    /// last inbound connection closes, even if one we dialed stays open; not while another inbound
    /// one does, nor when only ours closes.
    #[rstest]
    #[case::last_connection(|gate: &mut Behaviour, peer: PeerId| close(gate, peer, 0, true, 0), true)]
    #[case::ours_left_open(|gate: &mut Behaviour, peer: PeerId| {
        establish(gate, peer, 1, false);
        close(gate, peer, 0, true, 1);
    }, true)]
    #[case::another_inbound_left_open(|gate: &mut Behaviour, peer: PeerId| {
        establish(gate, peer, 1, true);
        close(gate, peer, 0, true, 1);
    }, false)]
    #[case::ours_closed(|gate: &mut Behaviour, peer: PeerId| {
        establish(gate, peer, 1, false);
        close(gate, peer, 1, false, 1);
    }, false)]
    fn test_a_closed_inbound_connection_frees_its_slot(
        #[case] connections: fn(&mut Behaviour, PeerId),
        #[case] freed: bool,
    ) {
        let mut gate = Behaviour::default().with_max_inbound(1);
        let peer = PeerId::random();
        establish(&mut gate, peer, 0, true);

        connections(&mut gate, peer);

        assert_eq!(established_inbound(&mut gate, PeerId::random(), 2).is_ok(), freed);
    }

    /// A peer with two inbound connections open is refused a third, protected or not. A
    /// connection we dialed doesn't count.
    #[rstest]
    #[case::two_inbound(|gate: &mut Behaviour, peer: PeerId| {
        establish(gate, peer, 1, true);
    }, Err("inbound_connections_per_peer"))]
    #[case::two_inbound_protected(|gate: &mut Behaviour, peer: PeerId| {
        gate.protect_peer(peer);
        establish(gate, peer, 1, true);
    }, Err("inbound_connections_per_peer"))]
    #[case::one_inbound_and_ours(|gate: &mut Behaviour, peer: PeerId| {
        establish(gate, peer, 1, false);
    }, Ok(()))]
    fn test_inbound_connections_per_peer_are_capped(
        #[case] connections: fn(&mut Behaviour, PeerId),
        #[case] expected: Result<(), &str>,
    ) {
        let mut gate = Behaviour::default();
        let peer = PeerId::random();
        establish(&mut gate, peer, 0, true);
        connections(&mut gate, peer);

        let result = established_inbound(&mut gate, peer, 2);

        assert_eq!(result.map_err(|refusal| refusal.reason()), expected);
    }

    /// At a limit of 1 per subnet, a new unprotected peer from a subnet that has one is refused, in
    /// either direction, whichever direction the first came from. A dial in flight counts.
    #[rstest]
    fn test_peers_per_subnet_are_capped(
        #[values(Direction::Inbound, Direction::Dial)] first: Direction,
        #[values(Direction::Inbound, Direction::Dial)] second: Direction,
    ) {
        let mut gate = subnet_limit_one();
        first.connect(&mut gate, PeerId::random(), 0, PUBLIC_IP).expect("let in");

        let refusal = second.connect(&mut gate, PeerId::random(), 1, SAME_SUBNET_IP);

        let full: CanonicalNet = PUBLIC_SUBNET.parse().unwrap();
        assert!(
            matches!(refusal, Err(DialError::PeersPerSubnetLimit { subnet, limit: 1, .. }) if subnet == full),
            "{refusal:?}"
        );
        assert!(second.connect(&mut gate, PeerId::random(), 2, OTHER_SUBNET_IP).is_ok());
    }

    /// Protected peers are let into a full subnet, in either direction, and don't count toward
    /// one.
    #[rstest]
    fn test_protected_peers_skip_the_subnet_limit(
        #[values(Direction::Inbound, Direction::Dial)] direction: Direction,
    ) {
        let mut gate = subnet_limit_one();
        let protected = PeerId::random();
        gate.protect_peer(protected);
        direction.connect(&mut gate, protected, 0, PUBLIC_IP).expect("let in");
        direction.connect(&mut gate, PeerId::random(), 1, SAME_SUBNET_IP).expect("let in");

        let other = PeerId::random();
        gate.protect_peer(other);
        assert!(direction.connect(&mut gate, other, 2, SAME_SUBNET_IP).is_ok());
        assert!(gate.check_addr(&other, SAME_SUBNET_IP.parse().unwrap()).is_ok());
    }

    /// A peer already counted, by a connection or a dial in flight, is let in again from its
    /// subnet, however full.
    #[rstest]
    fn test_a_counted_peer_is_let_in_again(
        #[values(Direction::Inbound, Direction::Dial)] first: Direction,
    ) {
        let mut gate = subnet_limit_one();
        let peer = PeerId::random();
        first.connect(&mut gate, peer, 0, PUBLIC_IP).expect("let in");

        assert!(Direction::Inbound.connect(&mut gate, peer, 1, PUBLIC_IP).is_ok());
    }

    /// With one unprotected peer counted in a subnet, at a limit of 1, a new peer from it is let in
    /// once the counted one has neither a connection open nor a dial in flight, or is protected.
    #[rstest]
    #[case::closed(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, true);
        close(gate, peer, 0, true, 0);
    }, true)]
    #[case::dial_failed(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Dial.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        fail_dial(gate, peer, 0);
    }, true)]
    #[case::dial_connected_then_closed(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Dial.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, false);
        close(gate, peer, 0, false, 0);
    }, true)]
    #[case::refused_by_another_behaviour(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        fail_inbound(gate, peer, 0);
    }, true)]
    #[case::protected(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, true);
        gate.protect_peer(peer);
    }, true)]
    #[case::unprotected_while_connected(|gate: &mut Behaviour, peer: PeerId| {
        gate.protect_peer(peer);
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, true);
        gate.unprotect_peer(&peer);
    }, true)]
    #[case::protected_then_closed(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, true);
        gate.protect_peer(peer);
        close(gate, peer, 0, true, 0);
    }, true)]
    #[case::open(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, true);
    }, false)]
    #[case::dial_connected(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Dial.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, false);
    }, false)]
    #[case::dial_failed_while_connected(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, true);
        Direction::Dial.connect(gate, peer, 1, PUBLIC_IP).unwrap();
        fail_dial(gate, peer, 1);
    }, false)]
    #[case::closed_while_dialing(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Dial.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        Direction::Inbound.connect(gate, peer, 1, PUBLIC_IP).unwrap();
        establish(gate, peer, 1, true);
        close(gate, peer, 1, true, 0);
    }, false)]
    #[case::refused_while_connected(|gate: &mut Behaviour, peer: PeerId| {
        Direction::Inbound.connect(gate, peer, 0, PUBLIC_IP).unwrap();
        establish(gate, peer, 0, true);
        fail_inbound(gate, peer, 1);
    }, false)]
    fn test_a_subnet_slot_is_freed_once_its_peer_is_gone(
        #[case] events: fn(&mut Behaviour, PeerId),
        #[case] freed: bool,
    ) {
        let mut gate = subnet_limit_one();
        events(&mut gate, PeerId::random());

        let result = Direction::Inbound.connect(&mut gate, PeerId::random(), 9, SAME_SUBNET_IP);

        assert_eq!(result.is_ok(), freed, "{result:?}");
    }

    /// At a limit of 1 per subnet, new unprotected peers at addresses that aren't public, such as
    /// loopback ones on a devnet, are let in, in either direction.
    #[rstest]
    fn test_non_public_peers_skip_the_subnet_limit(
        #[values(Direction::Inbound, Direction::Dial)] direction: Direction,
    ) {
        let mut gate = subnet_limit_one();
        for id in 0..3 {
            assert!(direction.connect(&mut gate, PeerId::random(), id, LOOPBACK_IP).is_ok());
        }
    }

    /// A peer unprotected while connected doesn't count by its open connection, so another peer
    /// fills its subnet, and then its next connection is refused.
    #[test]
    fn test_an_unprotected_peer_counts_from_its_next_connection() {
        let mut gate = subnet_limit_one();
        let peer = PeerId::random();
        gate.protect_peer(peer);
        Direction::Inbound.connect(&mut gate, peer, 0, PUBLIC_IP).expect("let in");
        establish(&mut gate, peer, 0, true);
        gate.unprotect_peer(&peer);

        let other = PeerId::random();
        Direction::Inbound.connect(&mut gate, other, 1, SAME_SUBNET_IP).expect("let in");
        establish(&mut gate, other, 1, true);
        let refusal = Direction::Inbound.connect(&mut gate, peer, 2, PUBLIC_IP);

        assert!(
            matches!(refusal, Err(DialError::PeersPerSubnetLimit { limit: 1, .. })),
            "{refusal:?}"
        );
    }

    /// The subnet filter for discovery starts from the gate's counts, and counts each unprotected
    /// peer it accepts on its own copy, so that one answer doesn't overfill a subnet. A protected
    /// peer passes a full subnet, and the gate's own counts don't change.
    #[test]
    fn test_the_dial_filter_counts_on_a_copy() {
        let mut gate = subnet_limit_one();
        Direction::Inbound.connect(&mut gate, PeerId::random(), 0, PUBLIC_IP).expect("let in");
        let protected = PeerId::random();
        gate.protect_peer(protected);
        let ip = |ip: &str| -> CanonicalIp { ip.parse().unwrap() };

        let mut fits = gate.dial_filter();

        assert!(!fits(PeerId::random(), ip(SAME_SUBNET_IP)), "a new peer in a full subnet");
        assert!(fits(protected, ip(SAME_SUBNET_IP)), "a protected peer in a full subnet");
        assert!(fits(PeerId::random(), ip(OTHER_SUBNET_IP)), "a new peer in another subnet");
        assert!(!fits(PeerId::random(), ip(OTHER_SUBNET_IP)), "a new peer in the subnet it filled");
        assert!(
            gate.check_addr(&PeerId::random(), ip(OTHER_SUBNET_IP)).is_ok(),
            "the gate counted a peer the filter accepted"
        );
    }

    /// The dial filter refuses what the gate would refuse to dial: a blocked or banned peer, even
    /// a protected one, and an IP address that is blocked, by itself or by a subnet, or outside
    /// the allowed subnets. Once a ban expires, the peer passes again.
    #[rstest]
    #[case::blocked_peer(|gate: &mut Behaviour, peer| gate.block_peer(peer), false)]
    #[case::banned_peer(
        |gate: &mut Behaviour, peer| gate.ban_peer(peer, Instant::now() + Duration::from_secs(60)),
        false
    )]
    #[case::expired_ban(|gate: &mut Behaviour, peer| gate.ban_peer(peer, Instant::now()), true)]
    #[case::blocked_addr(|gate: &mut Behaviour, _| gate.block_addr(PUBLIC_IP.parse().unwrap()), false)]
    #[case::blocked_subnet(
        |gate: &mut Behaviour, _| gate.block_subnet(PUBLIC_SUBNET.parse().unwrap()),
        false
    )]
    #[case::outside_the_allowed_subnets(
        |gate: &mut Behaviour, _| *gate = Behaviour::restricted_to(vec!["10.0.0.0/8".parse().unwrap()].into()),
        false
    )]
    fn test_the_dial_filter_refuses_what_the_gate_would(
        #[case] refuse: fn(&mut Behaviour, PeerId),
        #[case] fits: bool,
        #[values(false, true)] protected: bool,
    ) {
        let peer = PeerId::random();
        let mut gate = Behaviour::default();
        refuse(&mut gate, peer);
        if protected {
            gate.protect_peer(peer);
        }

        assert_eq!(gate.dial_filter()(peer, PUBLIC_IP.parse().unwrap()), fits);
    }

    /// A gate that allows one unprotected peer per subnet.
    fn subnet_limit_one() -> Behaviour {
        let subnets = Subnets {
            peers: PeersPerSubnet::new(std::num::NonZeroUsize::MIN),
            ..Subnets::default()
        };
        Behaviour { subnets, ..Behaviour::default() }
    }

    /// Which side starts a connection.
    #[derive(Debug, Clone, Copy)]
    enum Direction {
        /// The peer dials us.
        Inbound,
        /// We dial the peer.
        Dial,
    }

    impl Direction {
        /// Asks `gate` to let in the connection `id` with `peer` at `ip`: an inbound one once its
        /// handshake completes, or our dial before it starts.
        fn connect(
            self,
            gate: &mut Behaviour,
            peer: PeerId,
            id: usize,
            ip: &str,
        ) -> Result<(), DialError> {
            let local: Multiaddr = "/ip4/127.0.0.1/tcp/9222".parse().unwrap();
            let remote: Multiaddr = format!("/ip4/{ip}/tcp/9222").parse().unwrap();
            let id = ConnectionId::new_unchecked(id);
            let denied = match self {
                Self::Inbound => {
                    gate.handle_established_inbound_connection(id, peer, &local, &remote).err()
                }
                Self::Dial => gate
                    .handle_pending_outbound_connection(id, Some(peer), &[remote], Endpoint::Dialer)
                    .err(),
            };
            denied
                .map_or(Ok(()), |denied| Err(denied.downcast::<DialError>().expect("a DialError")))
        }
    }

    /// Tells `gate` that our dial `id` to `peer` failed.
    fn fail_dial(gate: &mut Behaviour, peer: PeerId, id: usize) {
        gate.on_swarm_event(FromSwarm::DialFailure(DialFailure {
            peer_id: Some(peer),
            error: &libp2p::swarm::DialError::Aborted,
            connection_id: ConnectionId::new_unchecked(id),
        }));
    }

    /// Tells `gate` that the inbound connection `id` from `peer` failed after its handshake, as
    /// when another behaviour refuses it.
    fn fail_inbound(gate: &mut Behaviour, peer: PeerId, id: usize) {
        let (local, remote) = memory_addrs();
        gate.on_swarm_event(FromSwarm::ListenFailure(ListenFailure {
            local_addr: &local,
            send_back_addr: &remote,
            error: &ListenError::Aborted,
            connection_id: ConnectionId::new_unchecked(id),
            peer_id: Some(peer),
        }));
    }

    /// The endpoint of a memory connection, inbound or one we dialed.
    fn endpoint(inbound: bool) -> ConnectedPoint {
        let (local, remote) = memory_addrs();
        if inbound {
            ConnectedPoint::Listener { local_addr: local, send_back_addr: remote }
        } else {
            ConnectedPoint::Dialer {
                address: remote,
                role_override: Endpoint::Dialer,
                port_use: PortUse::New,
            }
        }
    }

    /// Tells `gate` that the swarm established the connection `id` with `peer`.
    fn establish(gate: &mut Behaviour, peer: PeerId, id: usize, inbound: bool) {
        gate.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
            peer_id: peer,
            connection_id: ConnectionId::new_unchecked(id),
            endpoint: &endpoint(inbound),
            failed_addresses: &[],
            other_established: 0,
        }));
    }

    /// Tells `gate` that the swarm closed the connection `id` with `peer`, leaving `remaining`.
    fn close(gate: &mut Behaviour, peer: PeerId, id: usize, inbound: bool, remaining: usize) {
        gate.on_swarm_event(FromSwarm::ConnectionClosed(ConnectionClosed {
            peer_id: peer,
            connection_id: ConnectionId::new_unchecked(id),
            endpoint: &endpoint(inbound),
            cause: None,
            remaining_established: remaining,
        }));
    }

    /// Asks `gate` to let in the inbound memory connection `id` from `peer` once its handshake
    /// completes.
    fn established_inbound(gate: &mut Behaviour, peer: PeerId, id: usize) -> Result<(), DialError> {
        let (local, remote) = memory_addrs();
        let id = ConnectionId::new_unchecked(id);
        gate.handle_established_inbound_connection(id, peer, &local, &remote)
            .map(|_| ())
            .map_err(|denied| denied.downcast::<DialError>().expect("a DialError"))
    }

    /// The local and remote addresses of an inbound memory connection.
    fn memory_addrs() -> (Multiaddr, Multiaddr) {
        (Multiaddr::empty().with(Protocol::Memory(1)), Multiaddr::empty().with(Protocol::Memory(2)))
    }

    /// Asks `gate` to let in the inbound memory connection `id` before its handshake.
    fn pending(gate: &mut Behaviour, id: usize) -> Result<(), DialError> {
        let (local, remote) = memory_addrs();
        gate.handle_pending_inbound_connection(ConnectionId::new_unchecked(id), &local, &remote)
            .map_err(|denied| denied.downcast::<DialError>().expect("a DialError"))
    }

    /// The refused inbound connections counted in `snapshotter`, by their reason label.
    fn refusals(snapshotter: &Snapshotter) -> Vec<(Option<String>, DebugValue)> {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == crate::Metrics::INBOUND_CONNECTIONS_REFUSED)
            .map(|(key, _, _, value)| {
                let label =
                    key.key().labels().find(|l| l.key() == "reason").map(|l| l.value().to_owned());
                (label, value)
            })
            .collect()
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

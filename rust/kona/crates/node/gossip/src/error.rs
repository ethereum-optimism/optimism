//! Error types for the gossip networking module.

use crate::BehaviourError;
use kona_peers::{CanonicalIp, CanonicalNet};
use libp2p::{Multiaddr, PeerId};
use thiserror::Error;

/// Error encountered when publishing a payload to the gossip network.
///
/// Represents failures in the payload publishing pipeline, including
/// network-level publishing errors and payload encoding issues.
#[derive(Debug, Error)]
pub enum PublishError {
    /// Failed to publish the payload via `GossipSub` protocol.
    ///
    /// This can occur due to network connectivity issues, mesh topology
    /// problems, or protocol-level errors in the libp2p stack.
    #[error("Failed to publish payload: {0}")]
    PublishError(#[from] libp2p::gossipsub::PublishError),

    /// Failed to encode the payload before publishing.
    ///
    /// Indicates an issue with serializing the payload data structure
    /// into the binary format expected by the network protocol.
    #[error("Failed to encode payload: {0}")]
    EncodeError(#[from] HandlerEncodeError),
}

/// Error encountered when encoding payloads in the block handler.
///
/// Represents failures in the payload serialization process, typically
/// occurring when converting OP Stack data structures to network format.
#[derive(Debug, Error)]
pub enum HandlerEncodeError {
    /// The execution payload version does not match the gossip topic.
    #[error("Payload version does not match gossip topic")]
    WrongPayloadVersion,

    /// Failed to Snappy-compress the signed payload.
    #[error("Failed to compress payload: {0}")]
    SnapEncoding(#[from] snap::Error),

    /// Attempted to publish to an unknown or unsubscribed topic.
    ///
    /// This error occurs when trying to publish to a `GossipSub` topic that
    /// is not recognized or that the node is not subscribed to.
    #[error("Unknown topic: {0}")]
    UnknownTopic(libp2p::gossipsub::TopicHash),
}

/// An error type for the [`crate::GossipDriverBuilder`].
#[derive(Debug, Error)]
pub enum GossipDriverBuilderError {
    /// An error when setting up the TCP transport.
    #[error("error setting up TCP transport")]
    TcpError(#[source] libp2p::noise::Error),
    /// An error when building a [`crate::GossipTransport::Other`] transport.
    #[error("error building the transport")]
    OtherTransportError(#[source] libp2p::TransportBuilderError),
    /// An error when building the gossip behaviour.
    #[error("error building gossip behaviour")]
    BehaviourError(#[from] BehaviourError),
    /// gossipsub rejected the peer scoring parameters, for example for a block time under a
    /// second. gossipsub only gives the reason as a string.
    #[error("invalid peer scoring parameters: {0}")]
    InvalidPeerScoring(String),
}

/// An error from [`crate::GossipDriverStarter::start`].
#[derive(Debug, Error)]
pub enum StartError {
    /// The transport can't listen on the address.
    #[error("failed to listen")]
    Listen(#[from] libp2p::TransportError<std::io::Error>),
    /// The listener closed before it reported the address it listens on.
    #[error("the listener closed before it reported an address")]
    ListenerClosed(#[source] Option<std::io::Error>),
}

/// Why a peer that the [`crate::GossipCommand::ConnectPeer`] command dialed didn't connect.
#[derive(Debug, Clone, Error)]
pub enum ConnectPeerError {
    /// The gate refused the peer or its address, or the address can't be dialed. The gate refuses
    /// before the dial, or once the connection is established, for an address blocked while the
    /// dial ran.
    #[error(transparent)]
    Refused(#[from] DialError),
    /// The swarm couldn't connect, for example because the peer refused the connection. Holds the
    /// swarm's error message.
    #[error("{0}")]
    DialFailed(String),
}

/// An error type representing reasons why a peer cannot be dialed.
#[derive(Debug, Clone, Error)]
pub enum DialError {
    /// Failed to extract `PeerId` from Multiaddr.
    #[error("Failed to extract PeerId from Multiaddr: {addr}")]
    InvalidMultiaddr {
        /// The multiaddress that failed to be parsed or does not contain a valid `PeerId`
        /// component
        addr: Multiaddr,
    },
    /// Already connected to this peer.
    #[error("Already connected to peer: {peer_id}")]
    AlreadyConnected {
        /// The `PeerId` of the peer that is already connected
        peer_id: PeerId,
    },
    /// Already dialing this peer.
    #[error("Already dialing peer: {peer_id}")]
    AlreadyDialing {
        /// The `PeerId` of the peer that is already being dialed
        peer_id: PeerId,
    },
    /// Dial threshold reached for this peer.
    #[error("Dial threshold reached for peer: {addr}")]
    ThresholdReached {
        /// The multiaddress of the peer that has reached the maximum dial attempts
        addr: Multiaddr,
    },
    /// Peer is blocked.
    #[error("Peer is blocked: {peer_id}")]
    PeerBlocked {
        /// The `PeerId` of the peer that is on the blocklist
        peer_id: PeerId,
    },
    /// Peer is banned for its score, until the ban expires.
    #[error("Peer is banned: {peer_id}")]
    PeerBanned {
        /// The `PeerId` of the banned peer
        peer_id: PeerId,
    },
    /// Failed to extract IP address from Multiaddr.
    #[error("Failed to extract IP address from Multiaddr: {addr}")]
    InvalidIpAddress {
        /// The multiaddress that does not contain a valid IP address component
        addr: Multiaddr,
    },
    /// IP address is blocked.
    #[error("IP address is blocked: {ip}")]
    AddressBlocked {
        /// The IP address that is on the blocklist
        ip: CanonicalIp,
    },
    /// IP address is in a blocked subnet.
    #[error("IP address {ip} is in a blocked subnet")]
    SubnetBlocked {
        /// The IP address that belongs to a blocked subnet range
        ip: CanonicalIp,
    },
    /// IP address is outside the subnets the gate allows.
    #[error("IP address {ip} is outside the allowed subnets")]
    OutsideAllowedSubnets {
        /// The IP address that is in none of the allowed subnets
        ip: CanonicalIp,
    },
    /// As many inbound handshakes as the gate allows at once are already running.
    #[error("{limit} inbound handshakes are already running")]
    InboundHandshakeLimit {
        /// The most inbound handshakes the gate allows at once.
        limit: usize,
    },
    /// As many unprotected peers as the gate allows have an inbound connection open already.
    #[error("{limit} unprotected peers have an inbound connection already")]
    InboundPeerLimit {
        /// The most unprotected peers with an inbound connection the gate allows.
        limit: usize,
    },
    /// The peer has as many inbound connections open as the gate allows one peer.
    #[error("Peer {peer_id} has {limit} inbound connections already")]
    InboundConnectionsPerPeerLimit {
        /// The peer that dialed.
        peer_id: PeerId,
        /// The most inbound connections the gate allows one peer.
        limit: usize,
    },
    /// The subnet of the address has as many unprotected peers as the gate allows.
    #[error("Subnet {subnet} of {ip} has {limit} unprotected peers already")]
    PeersPerSubnetLimit {
        /// The address of the new peer.
        ip: CanonicalIp,
        /// The subnet it counts in.
        subnet: CanonicalNet,
        /// The most unprotected peers the gate allows from one subnet.
        limit: usize,
    },
    /// No address is left to dial, though the gate refused none: none is for the peer, or a DNS
    /// name didn't resolve.
    #[error("No address to dial peer: {peer_id}")]
    NoAddresses {
        /// The peer that had no address left.
        peer_id: PeerId,
    },
    /// The swarm refused to start the dial.
    #[error("Failed to dial peer {peer_id}: {reason}")]
    SwarmRefused {
        /// The peer that wasn't dialed.
        peer_id: PeerId,
        /// The swarm's error message.
        reason: String,
    },
}

impl DialError {
    /// Returns the reason as a metric label, such as `blocked_peer`.
    pub(crate) const fn reason(&self) -> &'static str {
        match self {
            Self::InvalidMultiaddr { .. } => "invalid_multiaddr",
            Self::AlreadyConnected { .. } => "already_connected",
            Self::AlreadyDialing { .. } => "already_dialing",
            Self::ThresholdReached { .. } => "threshold_reached",
            Self::PeerBlocked { .. } => "blocked_peer",
            Self::PeerBanned { .. } => "banned_peer",
            Self::InvalidIpAddress { .. } => "invalid_ip_address",
            Self::AddressBlocked { .. } => "blocked_address",
            Self::SubnetBlocked { .. } => "blocked_subnet",
            Self::OutsideAllowedSubnets { .. } => "outside_allowed_subnets",
            Self::InboundHandshakeLimit { .. } => "inbound_handshakes",
            Self::InboundPeerLimit { .. } => "inbound_peers",
            Self::InboundConnectionsPerPeerLimit { .. } => "inbound_connections_per_peer",
            Self::PeersPerSubnetLimit { .. } => "peers_per_subnet",
            Self::NoAddresses { .. } => "no_addresses",
            Self::SwarmRefused { .. } => "swarm_refused",
        }
    }
}

/// Peer limits that op-node refuses too, see [`PeerLimits::new`](crate::PeerLimits::new).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid peer limits: lo ({lo}) and hi ({hi}) must be above 0, and lo at most hi")]
pub struct InvalidPeerLimits {
    /// The low tide given.
    pub lo: usize,
    /// The high tide given.
    pub hi: usize,
}

/// Error parsing a [`PeerAddr`](crate::PeerAddr) address.
#[derive(Debug, Error)]
pub enum PeerAddrError {
    /// The address is not a multiaddr.
    #[error("Invalid multiaddr")]
    InvalidMultiaddr(#[source] libp2p::multiaddr::Error),
    /// The address does not end in `/p2p/<peer id>`.
    #[error("Address does not end in /p2p/<peer id>")]
    MissingPeerId,
    /// The address is only a `/p2p/<peer id>`, with nothing to dial.
    #[error("Address has nothing to dial before /p2p/<peer id>")]
    MissingAddress,
    /// The address already ends in another peer's `/p2p/<peer id>`.
    #[error("Address ends in another peer's /p2p/<peer id>")]
    WrongPeerId,
}

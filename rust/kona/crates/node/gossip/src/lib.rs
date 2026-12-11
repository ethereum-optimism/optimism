//! Gossip protocol implementation for the OP Stack.
//!
//! This crate provides a comprehensive gossip networking implementation for the OP Stack,
//! including GossipSub-based consensus layer networking, RPC interfaces for network
//! administration, and metrics collection.
//!
//! ## Key Components
//!
//! - [`GossipDriver`]: Main driver managing the libp2p swarm and event handling
//! - [`Behaviour`]: Custom libp2p behavior combining the connection gate, `GossipSub`, Ping, and
//!   Identify
//! - [`BlockHandler`]: Validates and processes incoming block payloads
//! - [`ConnectionGater`]: Sophisticated connection management and rate limiting
//! - [`GossipQueryHandle`]: Read-only access to published gossip state
//! - [`GossipCommand`]: Commands for network administration
//! - [`Metrics`]: Metrics collection for monitoring and observability

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ethereum-optimism/optimism/develop/rust/kona/assets/kona-logo.png"
)]
#![doc(issue_tracker_base_url = "https://github.com/ethereum-optimism/optimism/issues/")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

#[macro_use]
extern crate tracing;
// Used in tests
#[allow(unused_extern_crates)]
extern crate alloy_rlp;

mod metrics;
pub use metrics::Metrics;

mod rpc;
pub use rpc::{
    Connectedness, Direction, GossipCommand, GossipCommandReceiver, GossipCommandSender,
    GossipQueryHandle, GossipScores, GossipState, NetworkActorStopped, PeerCount, PeerDump,
    PeerInfo, PeerScores, PeerStats, ReqRespScores, TopicScores,
};

mod behaviour;
pub use behaviour::{Behaviour, BehaviourError, Gossipsub};

mod config;
pub use config::{
    DEFAULT_MESH_D, DEFAULT_MESH_DHI, DEFAULT_MESH_DLAZY, DEFAULT_MESH_DLO,
    DEFAULT_MESH_OUTBOUND_MIN, GLOBAL_VALIDATE_THROTTLE, GOSSIP_HEARTBEAT, MAX_GOSSIP_SIZE,
    MAX_OUTBOUND_QUEUE, MAX_VALIDATE_QUEUE, MIN_GOSSIP_SIZE, PEER_SCORE_INSPECT_FREQUENCY,
    SEEN_MESSAGES_TTL, default_config, default_config_builder,
};

pub mod gate;
pub use gate::ConnectionGate;

mod gater;
pub use gater::{
    ConnectionGater, // implementation
    GaterConfig,
};

mod builder;
pub use builder::{GossipDriverBuilder, GossipTransport, TransportBuilder};

mod error;
pub use error::{
    ConnectPeerError, DialError, GossipDriverBuilderError, HandlerEncodeError, InvalidPeerLimits,
    PeerAddrError, PublishError, StartError,
};

mod event;
pub use event::Event;

mod peer_addr;
pub use peer_addr::PeerAddr;

mod peer_limits;
pub use peer_limits::PeerLimits;

mod payload;

mod signer;
pub use signer::{SIGNER_GRACE_PERIOD, UnsafeBlockSigner};

mod handler;
pub use handler::{BlockHandler, Handler};

mod driver;
pub use driver::{GossipDriver, GossipDriverConfig, GossipDriverStarter};

mod block_validity;
pub use block_validity::BlockInvalidError;

#[cfg(test)]
pub(crate) use block_validity::tests::*;

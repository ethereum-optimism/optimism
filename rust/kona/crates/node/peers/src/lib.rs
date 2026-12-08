#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ethereum-optimism/optimism/develop/rust/kona/assets/square.png",
    html_favicon_url = "https://raw.githubusercontent.com/ethereum-optimism/optimism/develop/rust/kona/assets/favicon.ico",
    issue_tracker_base_url = "https://github.com/ethereum-optimism/optimism/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate tracing;

/// Alias for a peer identifier.
///
/// This is the most primitive secp256k1 public key identifier for a given peer.
pub type PeerId = alloy_primitives::B512;

mod nodes;
pub use nodes::{BootNodes, OP_RAW_BOOTNODES, OP_RAW_TESTNET_BOOTNODES};

mod store;
pub use store::{BootStore, BootStoreEntry, BootStoreError, BootStoreFile};

mod score;
pub use score::PeerScoreLevel;

mod enr;
pub use enr::{EnrValidation, OpStackEnr, OpStackEnrError};

mod any;
pub use any::{AnyNode, DialOptsError};

mod boot;
pub use boot::{BootNode, BootNodeParseError};

mod record;
pub use record::{NodeRecord, NodeRecordParseError};

mod utils;
pub use utils::{
    PeerIdConversionError, enr_tcp_socket, enr_to_multiaddr, enr_to_peer_id, local_id_to_p2p_id,
    peer_id_to_node_id, peer_id_to_secp256k1_pubkey,
};

mod monitoring;
pub use monitoring::PeerMonitoring;

mod canonical;
pub use canonical::{AllowedSubnets, CanonicalIp, CanonicalNet};

mod subnet_limit;
pub use subnet_limit::PeersPerSubnet;

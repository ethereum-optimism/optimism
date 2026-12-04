//! The Optimism RPC API using `jsonrpsee`

use crate::{
    BlockAtTimestampResponse, BlockRef, ExecutingMessagesAtResponse, LogsAtResponse,
    OutputResponse, PayloadInfo, SafeHeadResponse, SignedExecutionPayloadEnvelope,
    health::HealthzResponse, superroot::SuperRootAtTimestampResponse,
};
use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::{B256, U64};
use core::net::IpAddr;
use ipnet::IpNet;
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use kona_engine::VerifierStatus;
use kona_genesis::{DependencySet, RollupConfig};
use kona_gossip::{PeerCount, PeerDump, PeerInfo, PeerStats};
use kona_protocol::SyncStatus;
use op_alloy_rpc_types_engine::{OpExecutionPayloadEnvelope, OpPayloadAttributes};

#[cfg_attr(all(target_arch = "wasm32", target_os = "unknown"), allow(unused_imports))]
use getrandom as _; // required for compiling wasm32-unknown-unknown

// Re-export apis defined in upstream `op-alloy-rpc-jsonrpsee`
pub use op_alloy_rpc_jsonrpsee::traits::{MinerApiExtServer, OpAdminApiServer};

/// Optimism specified rpc interface.
///
/// https://docs.optimism.io/builders/node-operators/json-rpc
/// https://github.com/ethereum-optimism/optimism/blob/8dd17a7b114a7c25505cd2e15ce4e3d0f7e3f7c1/op-node/node/api.go#L114
#[cfg_attr(not(feature = "client"), rpc(server, namespace = "optimism"))]
#[cfg_attr(feature = "client", rpc(server, client, namespace = "optimism"))]
pub trait RollupNodeApi {
    /// Get the output root at a specific block.
    #[method(name = "outputAtBlock")]
    async fn op_output_at_block(&self, block_number: BlockNumberOrTag)
    -> RpcResult<OutputResponse>;

    /// Get the safe head at an L1 block.
    #[method(name = "safeHeadAtL1Block")]
    async fn op_safe_head_at_l1_block(&self, block_number: U64) -> RpcResult<SafeHeadResponse>;

    /// Get the synchronization status.
    #[method(name = "syncStatus")]
    async fn op_sync_status(&self) -> RpcResult<SyncStatus>;

    /// Get the rollup configuration parameters.
    #[method(name = "rollupConfig")]
    async fn op_rollup_config(&self) -> RpcResult<RollupConfig>;

    /// Get the interop dependency set the node runs with. A node without one answers not found.
    #[method(name = "dependencySet")]
    async fn op_dependency_set(&self) -> RpcResult<DependencySet>;

    /// Get the software version.
    #[method(name = "version")]
    async fn op_version(&self) -> RpcResult<String>;
}

/// The super root API op-node serves for its single chain, the non-interop counterpart of
/// op-supernode's.
#[cfg_attr(not(feature = "client"), rpc(server, namespace = "superroot"))]
#[cfg_attr(feature = "client", rpc(server, client, namespace = "superroot"))]
pub trait SuperRootApi {
    /// Returns the super root at a timestamp, the output it is built from, and the L1 block that
    /// first made that output safe.
    #[method(name = "atTimestamp")]
    async fn superroot_at_timestamp(
        &self,
        timestamp: U64,
    ) -> RpcResult<SuperRootAtTimestampResponse>;
}

/// The cross-chain verification authority a node follows for its safe and finalized labels.
///
/// A node polls [`Self::chain_status`]: the safe label follows its verified head, finality its
/// finalized head, derivation replaces its denied blocks, and a change of its epoch makes the node
/// derive again from its finalized head. The authority serves any number of nodes per chain and
/// knows none of them.
#[cfg_attr(not(feature = "client"), rpc(server, namespace = "interop"))]
#[cfg_attr(feature = "client", rpc(server, client, namespace = "interop"))]
pub trait InteropAuthorityApi {
    /// The authority's epoch, the verified and finalized heads of `chain_id`, and its blocks at or
    /// above `denied_from` that verification rejected, ascending, all from one snapshot.
    #[method(name = "chainStatus")]
    async fn chain_status(&self, chain_id: u64, denied_from: u64) -> RpcResult<VerifierStatus>;
}

/// What a node following a cross-chain verification authority serves the authority.
#[cfg_attr(not(feature = "client"), rpc(server, namespace = "interop"))]
#[cfg_attr(feature = "client", rpc(server, client, namespace = "interop"))]
pub trait InteropNodeApi {
    /// The authority epoch the node derives under: it derived again from its finalized head when
    /// it took this epoch on. `None` until it did.
    #[method(name = "appliedEpoch")]
    async fn applied_epoch(&self) -> RpcResult<Option<B256>>;

    /// The node's epoch, its derivation progress and its local-safe block at `timestamp`, with
    /// the block's executing messages, all from one view of the node.
    ///
    /// The block is absent while it is not local-safe. Its L1 block is the earliest at which the
    /// local-safe head reached it. It carries its first [`crate::MAX_EXECUTING_MESSAGES`]
    /// executing messages; `interop_executingMessagesAt` serves the rest.
    #[method(name = "blockAtTimestamp")]
    async fn block_at_timestamp(&self, timestamp: u64) -> RpcResult<BlockAtTimestampResponse>;

    /// The executing messages of the block with hash `block_hash` in log order, at most `max` of
    /// them from position `from` on, with the block's executing-message count. At most
    /// [`crate::MAX_EXECUTING_MESSAGES`] messages are served per request.
    #[method(name = "executingMessagesAt")]
    async fn executing_messages_at(
        &self,
        block_hash: B256,
        from: u64,
        max: u64,
    ) -> RpcResult<ExecutingMessagesAtResponse>;

    /// The logs at `indexes` of `block`, with the block's header and log count. An index at or
    /// beyond the log count names no log and is left out of the answer. At most
    /// [`crate::MAX_LOG_INDEXES`] indexes are served per request.
    #[method(name = "logsAt")]
    async fn logs_at(&self, block: BlockRef, indexes: Vec<u32>) -> RpcResult<LogsAtResponse>;
}

/// The opp2p namespace handles peer interactions.
#[cfg_attr(not(feature = "client"), rpc(server, namespace = "opp2p"))]
#[cfg_attr(feature = "client", rpc(server, client, namespace = "opp2p"))]
pub trait OpP2PApi {
    /// Returns information of node
    #[method(name = "self")]
    async fn opp2p_self(&self) -> RpcResult<PeerInfo>;

    /// Returns information of peers
    #[method(name = "peerCount")]
    async fn opp2p_peer_count(&self) -> RpcResult<PeerCount>;

    /// Returns information of peers. If `connected` is true, only returns connected peers.
    #[method(name = "peers")]
    async fn opp2p_peers(&self, connected: bool) -> RpcResult<PeerDump>;

    /// Returns statistics of peers
    #[method(name = "peerStats")]
    async fn opp2p_peer_stats(&self) -> RpcResult<PeerStats>;

    /// Returns the discovery table
    #[method(name = "discoveryTable")]
    async fn opp2p_discovery_table(&self) -> RpcResult<Vec<String>>;

    /// Blocks the given peer: closes its connections, refuses its new ones in both directions, and
    /// ignores its gossip until it is unblocked.
    ///
    /// This applies to protected and static peers too: a static peer isn't dialed again while it
    /// is blocked. Unlike op-node, which leaves a blocked peer's open connections in place.
    #[method(name = "blockPeer")]
    async fn opp2p_block_peer(&self, peer: String) -> RpcResult<()>;

    /// Unblocks the given peer, and lifts its ban if it is banned for its score. A static peer is
    /// dialed again within a minute, or at once with `opp2p_connectPeer`.
    #[method(name = "unblockPeer")]
    async fn opp2p_unblock_peer(&self, peer: String) -> RpcResult<()>;

    /// Lists blocked peers. Peers banned for their score aren't listed, as in op-node.
    #[method(name = "listBlockedPeers")]
    async fn opp2p_list_blocked_peers(&self) -> RpcResult<Vec<String>>;

    /// Blocks the given IP address: closes the connections to and from it, whichever peer they
    /// belong to, and refuses new ones in both directions until it is unblocked. Unlike op-node,
    /// which leaves open connections in place.
    #[method(name = "blockAddr")]
    async fn opp2p_block_addr(&self, ip: IpAddr) -> RpcResult<()>;

    /// Unblocks the given address
    #[method(name = "unblockAddr")]
    async fn opp2p_unblock_addr(&self, ip: IpAddr) -> RpcResult<()>;

    /// Lists blocked addresses
    #[method(name = "listBlockedAddrs")]
    async fn opp2p_list_blocked_addrs(&self) -> RpcResult<Vec<IpAddr>>;

    /// Blocks the given subnet: closes the connections to and from the IP addresses in it,
    /// whichever peers they belong to, and refuses new ones in both directions until it is
    /// unblocked. Unlike op-node, which leaves open connections in place.
    #[method(name = "blockSubnet")]
    async fn opp2p_block_subnet(&self, subnet: IpNet) -> RpcResult<()>;

    /// Unblocks the given subnet
    #[method(name = "unblockSubnet")]
    async fn opp2p_unblock_subnet(&self, subnet: IpNet) -> RpcResult<()>;

    /// Lists blocked subnets
    #[method(name = "listBlockedSubnets")]
    async fn opp2p_list_blocked_subnets(&self) -> RpcResult<Vec<IpNet>>;

    /// Protects the given peer
    #[method(name = "protectPeer")]
    async fn opp2p_protect_peer(&self, peer: String) -> RpcResult<()>;

    /// Unprotects the given peer
    #[method(name = "unprotectPeer")]
    async fn opp2p_unprotect_peer(&self, peer: String) -> RpcResult<()>;

    /// Connects to the peer at the given multiaddr, which must end in its `/p2p/<peer id>`, and
    /// returns once the peer is connected.
    ///
    /// Respects blocks and bans: if the peer, its IP address or its subnet is blocked, or the peer
    /// is banned for its score, it fails at once with the reason, and dials nothing. Unblock first
    /// to connect such a peer; `opp2p_unblockPeer` lifts a ban too.
    /// It also fails at once if the peer has reached its redial limit. A dial that fails, for
    /// example because nothing listens at the address, returns the dial's error, and one that
    /// doesn't finish within 30 seconds times out, as in op-node.
    #[method(name = "connectPeer")]
    async fn opp2p_connect_peer(&self, peer: String) -> RpcResult<()>;

    /// Disconnects from the given peer, and returns once its connections have closed. A static
    /// peer is dialed again about a second later.
    #[method(name = "disconnectPeer")]
    async fn opp2p_disconnect_peer(&self, peer: String) -> RpcResult<()>;
}

/// The admin namespace for the consensus node.
#[cfg_attr(not(feature = "client"), rpc(server, namespace = "admin"))]
#[cfg_attr(feature = "client", rpc(server, client, namespace = "admin"))]
#[async_trait]
pub trait AdminApi {
    /// Validates the payload's block hash and queues it for engine processing.
    ///
    /// Returns after queue admission, before execution. Submitted payloads are not gossiped.
    #[method(name = "postUnsafePayload")]
    async fn admin_post_unsafe_payload(&self, payload: OpExecutionPayloadEnvelope)
    -> RpcResult<()>;

    /// Checks if the sequencer is active.
    #[method(name = "sequencerActive")]
    async fn admin_sequencer_active(&self) -> RpcResult<bool>;

    /// Starts the sequencer at the expected unsafe head.
    #[method(name = "startSequencer")]
    async fn admin_start_sequencer(&self, head: B256) -> RpcResult<()>;

    /// Stops the sequencer.
    #[method(name = "stopSequencer")]
    async fn admin_stop_sequencer(&self) -> RpcResult<B256>;

    /// Checks if the conductor is enabled.
    #[method(name = "conductorEnabled")]
    async fn admin_conductor_enabled(&self) -> RpcResult<bool>;

    /// Gets the recover mode.
    #[method(name = "adminRecoverMode")]
    async fn admin_recover_mode(&self) -> RpcResult<bool>;

    /// Sets the recover mode.
    #[method(name = "setRecoverMode")]
    async fn admin_set_recover_mode(&self, mode: bool) -> RpcResult<()>;

    /// Locally bypasses conductor leadership checks and commits until the node restarts.
    #[method(name = "overrideLeader")]
    async fn admin_override_leader(&self) -> RpcResult<()>;

    /// Resets the derivation pipeline.
    #[method(name = "resetDerivationPipeline")]
    async fn admin_reset_derivation_pipeline(&self) -> RpcResult<()>;
}

/// The experimental block-building namespace of op-node, through which a sequencer outside the
/// node, such as op-test-sequencer, builds, commits and publishes blocks on it. Each method has
/// the name, parameters and results of op-node's, and fails with op-node's error codes.
#[cfg_attr(not(feature = "client"), rpc(server, namespace = "opstack"))]
#[cfg_attr(feature = "client", rpc(server, client, namespace = "opstack"))]
pub trait OpStackApi {
    /// Starts building a block with `attributes` on `parent`, which can be any block the
    /// execution layer has, and returns the build's identifier.
    #[method(name = "openBlockV1")]
    async fn open_block_v1(
        &self,
        parent: BlockNumHash,
        attributes: OpPayloadAttributes,
    ) -> RpcResult<PayloadInfo>;

    /// Cancels a build. The execution layer has no cancellation, so this fetches and drops the
    /// payload, as op-node does.
    #[method(name = "cancelBlockV1")]
    async fn cancel_block_v1(&self, id: PayloadInfo) -> RpcResult<()>;

    /// Completes a build and returns its payload, without importing it.
    #[method(name = "sealBlockV1")]
    async fn seal_block_v1(&self, id: PayloadInfo) -> RpcResult<OpExecutionPayloadEnvelope>;

    /// Imports the payload and makes it the unsafe head. The signature is not checked.
    #[method(name = "commitBlockV1")]
    async fn commit_block_v1(&self, envelope: SignedExecutionPayloadEnvelope) -> RpcResult<()>;

    /// Gossips the payload with its signature, as the node gossips its own sequenced blocks.
    #[method(name = "publishBlockV1")]
    async fn publish_block_v1(&self, signed: SignedExecutionPayloadEnvelope) -> RpcResult<()>;
}

/// The admin namespace for the consensus node.
#[cfg_attr(not(feature = "client"), rpc(server))]
#[cfg_attr(feature = "client", rpc(server, client))]
pub trait HealthzApi {
    /// Gets the health of the kona-node.
    #[method(name = "healthz")]
    async fn healthz(&self) -> RpcResult<HealthzResponse>;
}

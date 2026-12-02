use alloy_eips::BlockNumHash;
use jsonrpsee::{
    core::RpcResult,
    types::{ErrorCode, ErrorObject},
};
use kona_genesis::RollupConfig;
use kona_protocol::BlockInfo;
use tokio::sync::oneshot::Sender;

/// The L1 watcher state accessible from RPC queries.
#[derive(Debug, Clone)]
pub struct L1State {
    /// The current L1 block.
    ///
    /// This is the L1 block that the derivation process is last idled at.
    /// This may not be fully derived into L2 data yet.
    /// The safe L2 blocks were produced/included fully from the L1 chain up to _but excluding_
    /// this L1 block. If the node is synced, this matches the `head_l1`, minus the verifier
    /// confirmation distance.
    pub current_l1: Option<BlockInfo>,
    /// The current L1 finalized block.
    ///
    /// This is a legacy sync-status attribute. This is deprecated.
    /// A previous version of the L1 finalization-signal was updated only after the block was
    /// retrieved by number. This attribute just matches `finalized_l1` now.
    pub current_l1_finalized: Option<BlockInfo>,
    /// The L1 head block ref.
    ///
    /// The head is not guaranteed to build on the other L1 sync status fields,
    /// as the node may be in progress of resetting to adapt to a L1 reorg.
    pub head_l1: Option<BlockInfo>,
    /// The L1 safe head block ref.
    pub safe_l1: Option<BlockInfo>,
    /// The finalized L1 block ref.
    pub finalized_l1: Option<BlockInfo>,
}

impl L1State {
    /// Asks the L1 watcher for its current state.
    pub async fn query(sender: &L1WatcherQuerySender) -> RpcResult<Self> {
        let (reply, response) = tokio::sync::oneshot::channel();
        sender
            .send(L1WatcherQueries::L1State(reply))
            .await
            .map_err(|_| ErrorObject::from(ErrorCode::InternalError))?;
        response.await.map_err(|_| ErrorObject::from(ErrorCode::InternalError))
    }
}

/// Whether derivation's L1 block, read as `before` ahead of a view of the engine and as `after`
/// behind it, moved back or was cleared in between.
///
/// Read ahead of the view, the L1 block claims that the view's local-safe chain holds every
/// block derived from the L1 blocks below it. Derivation moving forward keeps that claim true.
/// It moves back only once the engine moved the local-safe head back, which clears the L1 block
/// in one step with publishing that state, so `before` may describe blocks the view no longer
/// holds exactly when this is true.
pub(crate) const fn moved_back(before: Option<BlockNumHash>, after: Option<BlockNumHash>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => after.number < before.number,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// The L1 block derivation is at, as the L1 watcher behind `sender` reports it.
pub(crate) async fn current_l1(sender: &L1WatcherQuerySender) -> RpcResult<Option<BlockNumHash>> {
    Ok(L1State::query(sender).await?.current_l1.map(|block| block.id()))
}

/// A sender for L1 watcher queries.
pub type L1WatcherQuerySender = tokio::sync::mpsc::Sender<L1WatcherQueries>;

/// The inbound queries to the L1 watcher.
#[derive(Debug)]
pub enum L1WatcherQueries {
    /// Get the rollup config from the L1 watcher.
    Config(Sender<RollupConfig>),
    /// Get a complete view of the L1 state.
    L1State(Sender<L1State>),
}

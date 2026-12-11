use kona_protocol::BlockInfo;
use tokio::sync::watch;

/// The L1 blocks served by `optimism_syncStatus`, as published by the L1 watcher and the
/// derivation pipeline.
///
/// Reading them never waits on L1: the L1 watcher polls each label in the background, as
/// op-node's status tracker does, so a slow L1 read cannot hold up a status request.
#[derive(Debug, Clone)]
pub struct L1StateReceiver {
    /// The current L1 block.
    ///
    /// This is the L1 block that the derivation process is last idled at.
    /// This may not be fully derived into L2 data yet.
    /// The safe L2 blocks were produced/included fully from the L1 chain up to _but excluding_
    /// this L1 block. If the node is synced, this matches the `head_l1`, minus the verifier
    /// confirmation distance.
    pub current_l1: watch::Receiver<Option<BlockInfo>>,
    /// The L1 head block ref.
    ///
    /// The head is not guaranteed to build on the other L1 sync status fields,
    /// as the node may be in progress of resetting to adapt to a L1 reorg.
    pub head_l1: watch::Receiver<Option<BlockInfo>>,
    /// The L1 safe head block ref.
    pub safe_l1: watch::Receiver<Option<BlockInfo>>,
    /// The finalized L1 block ref.
    pub finalized_l1: watch::Receiver<Option<BlockInfo>>,
}

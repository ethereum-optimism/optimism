use alloy_eips::BlockNumHash;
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

/// The L1 block derivation is at, as published in `current_l1`.
pub(crate) fn current_l1(current_l1: &watch::Receiver<Option<BlockInfo>>) -> Option<BlockNumHash> {
    current_l1.borrow().map(|block| block.id())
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

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::unchanged(Some(5), Some(5), false)]
    #[case::moved_on(Some(5), Some(6), false)]
    #[case::moved_back(Some(5), Some(4), true)]
    #[case::cleared(Some(5), None, true)]
    #[case::published(None, Some(5), false)]
    #[case::unpublished(None, None, false)]
    fn moved_back_is_a_lower_or_cleared_block(
        #[case] before: Option<u64>,
        #[case] after: Option<u64>,
        #[case] expected: bool,
    ) {
        let block = |number| BlockNumHash { number, ..Default::default() };
        assert_eq!(moved_back(before.map(block), after.map(block)), expected);
    }
}

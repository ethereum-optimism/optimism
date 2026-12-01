//! The safe heads a source reports.

use alloy_eips::BlockNumHash;
use kona_protocol::L2BlockInfo;
use thiserror::Error;

/// The safe heads a source reports, imported as separate labels.
///
/// Before interop both are the same block. Under interop the cross-safe head can lag the
/// local-safe head while the source verifies cross-chain dependencies, and only the cross-safe
/// head may reach the execution layer as its safe block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceSafeHeads {
    local_safe_head: L2BlockInfo,
    cross_safe_head: L2BlockInfo,
}

/// Safe heads that no consistent source reports.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum InconsistentSafeHeadsError {
    /// The cross-safe head is ahead of the local-safe head.
    #[error("Safe head {safe} is ahead of local safe head {local_safe}")]
    SafeAheadOfLocalSafe {
        /// The number of the source's local-safe head.
        local_safe: u64,
        /// The number of the source's cross-safe head.
        safe: u64,
    },
    /// The cross-safe head is a different block at the local-safe head's height.
    #[error("Safe head {safe:?} conflicts with local safe head {local_safe:?}")]
    SafeConflictsWithLocalSafe {
        /// The source's local-safe head.
        local_safe: BlockNumHash,
        /// The source's cross-safe head.
        safe: BlockNumHash,
    },
}

impl SourceSafeHeads {
    /// Pairs the source's local-safe head, derived from L1 with cross-chain dependencies not
    /// verified yet, with its cross-safe head, which must be at or below it on the same chain: not
    /// ahead of it, and not a different block at its height.
    pub fn new(
        local_safe_head: L2BlockInfo,
        cross_safe_head: L2BlockInfo,
    ) -> Result<Self, InconsistentSafeHeadsError> {
        let local_safe = local_safe_head.block_info.id();
        let safe = cross_safe_head.block_info.id();
        if safe.number > local_safe.number {
            return Err(InconsistentSafeHeadsError::SafeAheadOfLocalSafe {
                local_safe: local_safe.number,
                safe: safe.number,
            });
        }
        if safe.number == local_safe.number && safe.hash != local_safe.hash {
            return Err(InconsistentSafeHeadsError::SafeConflictsWithLocalSafe {
                local_safe,
                safe,
            });
        }
        Ok(Self { local_safe_head, cross_safe_head })
    }

    /// The source's local-safe head.
    pub const fn local_safe_head(&self) -> L2BlockInfo {
        self.local_safe_head
    }

    /// The source's cross-safe head.
    pub const fn cross_safe_head(&self) -> L2BlockInfo {
        self.cross_safe_head
    }

    /// The follower's new cross-safe label, once its local-safe label is `new_local_safe`: this
    /// cross-safe head when it is above the follower's `engine_cross_safe`, or when
    /// `engine_cross_safe` would otherwise sit above `new_local_safe`, even though this cross-safe
    /// head is lower then. `None` keeps `engine_cross_safe`.
    pub(crate) const fn cross_safe_update(
        &self,
        engine_cross_safe: &L2BlockInfo,
        new_local_safe: &L2BlockInfo,
    ) -> Option<L2BlockInfo> {
        let is_source_ahead =
            self.cross_safe_head.block_info.number > engine_cross_safe.block_info.number;
        let would_break_label_order =
            engine_cross_safe.block_info.number > new_local_safe.block_info.number;
        if is_source_ahead || would_break_label_order { Some(self.cross_safe_head) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::test_block_info;
    use alloy_primitives::B256;
    use kona_protocol::BlockInfo;
    use rstest::rstest;

    const LOCAL_SAFE_HEAD: L2BlockInfo = L2BlockInfo {
        block_info: BlockInfo {
            hash: B256::repeat_byte(0x10),
            number: 10,
            parent_hash: B256::ZERO,
            timestamp: 0,
        },
        l1_origin: BlockNumHash { hash: B256::ZERO, number: 0 },
        seq_num: 0,
    };

    /// A different block at the height of `block`.
    fn conflicting_block(block: L2BlockInfo) -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo { hash: !block.block_info.hash, ..block.block_info },
            ..block
        }
    }

    #[rstest]
    #[case::cross_safe_lags(test_block_info(8), true)]
    #[case::same_block(LOCAL_SAFE_HEAD, true)]
    #[case::conflicting_at_same_height(conflicting_block(LOCAL_SAFE_HEAD), false)]
    #[case::cross_safe_ahead(test_block_info(11), false)]
    fn new_rejects_cross_safe_off_the_local_safe_chain(
        #[case] safe_head: L2BlockInfo,
        #[case] accepted: bool,
    ) {
        let heads = SourceSafeHeads::new(LOCAL_SAFE_HEAD, safe_head);

        assert_eq!(heads.is_ok(), accepted, "got {heads:?}");
    }

    /// With the cross-safe label at 7, a cross-safe head strictly above it replaces it; one at or
    /// below it replaces it only when the label would otherwise sit above the new local-safe label.
    #[rstest]
    #[case::above(8, 10, true)]
    #[case::same_height(7, 10, false)]
    #[case::below(6, 10, false)]
    #[case::below_with_the_label_above_the_local_safe_label(6, 6, true)]
    fn cross_safe_update_moves_up_or_below_the_local_safe_label(
        #[case] source_cross_safe: u64,
        #[case] local_safe: u64,
        #[case] updates: bool,
    ) {
        let heads =
            SourceSafeHeads::new(test_block_info(10), test_block_info(source_cross_safe)).unwrap();

        let update = heads.cross_safe_update(&test_block_info(7), &test_block_info(local_safe));

        assert_eq!(update.is_some(), updates);
    }
}

use crate::{ConsolidateInput, SourceSafeHeads};
use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use kona_protocol::{BlockInfo, L2BlockInfo};

/// Helper to create a test `L2BlockInfo` at a specific block number
pub fn test_block_info(number: u64) -> L2BlockInfo {
    L2BlockInfo {
        block_info: BlockInfo {
            number,
            hash: B256::random(),
            parent_hash: B256::random(),
            timestamp: number * 2,
        },
        l1_origin: BlockNumHash::default(),
        seq_num: 0,
    }
}

/// A source's safe heads as a consolidation input. Pass the same block twice for a source before
/// interop.
pub fn source_safe_heads(
    local_safe_head: L2BlockInfo,
    cross_safe_head: L2BlockInfo,
) -> ConsolidateInput {
    SourceSafeHeads::new(local_safe_head, cross_safe_head)
        .expect("the cross-safe head must be at or below the local-safe head, on its chain")
        .into()
}

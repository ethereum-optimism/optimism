//! Test helpers shared by the derived and followed consolidation tests.

use crate::{
    EngineState, EngineSyncState, ImportedBlockSink,
    state::EngineSyncStateUpdate,
    test_utils::{TestEngineStateBuilder, test_block_info},
};
use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use alloy_rpc_types_eth::{Block as RpcBlock, BlockTransactions, Header as RpcHeader};
use kona_genesis::{ChainGenesis, RollupConfig};
use kona_protocol::L2BlockInfo;
use op_alloy_rpc_types::Transaction;
use std::sync::Arc;

/// Records the blocks the engine hands over after consolidating.
#[derive(Debug, Default)]
pub(super) struct RecordingSink(pub(super) std::sync::Mutex<Vec<B256>>);

impl ImportedBlockSink for RecordingSink {
    fn block_imported(&self, _: op_alloy_consensus::OpBlock, info: L2BlockInfo) {
        self.0.lock().unwrap().push(info.block_info.hash);
    }
}

/// An engine state with the unsafe head at 20, the finalized head at 5 and `safe_head` between.
pub(super) fn engine_state_with_safe_head(safe_head: L2BlockInfo) -> EngineState {
    TestEngineStateBuilder::new()
        .with_unsafe_head(test_block_info(20))
        .with_local_safe_head(safe_head)
        .with_safe_head(safe_head)
        .with_finalized_head(test_block_info(5))
        .build()
}

pub(super) fn with_safe_head(state: &EngineState, safe_head: L2BlockInfo) -> EngineSyncState {
    state.sync_state.apply_update(EngineSyncStateUpdate {
        local_safe_head: Some(safe_head),
        safe_head: Some(safe_head),
        ..Default::default()
    })
}

pub(super) fn block_info_of(cfg: &RollupConfig, block: &RpcBlock<Transaction>) -> L2BlockInfo {
    let consensus_block =
        block.clone().into_consensus().map_transactions(|t| t.inner.inner.into_inner());
    L2BlockInfo::from_block_and_genesis(&consensus_block, &cfg.genesis).unwrap()
}

/// An empty block at `number`, with genesis pinned to it so its `L2BlockInfo` needs no L1-info
/// deposit.
pub(super) fn genesis_pinned_block(number: u64) -> (RpcBlock<Transaction>, Arc<RollupConfig>) {
    let header = RpcHeader::new(alloy_consensus::Header { number, ..Default::default() });
    let cfg = Arc::new(RollupConfig {
        genesis: ChainGenesis {
            l2: BlockNumHash { hash: header.hash, number },
            ..Default::default()
        },
        ..Default::default()
    });
    (RpcBlock::new(header, BlockTransactions::Full(vec![])), cfg)
}

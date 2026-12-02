//! Reads of the node's local-safe blocks, with the L1 block that first made each safe.

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use kona_engine::{EngineClientError, EngineQueryClient, EngineSyncState};
use kona_genesis::RollupConfig;
use kona_protocol::{L2BlockInfo, OutputRoot};
use kona_safedb::{SafeDb, SafeDbError, SafeHeadRecord};
use std::sync::Arc;

/// A failed read of a local-safe block.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryError {
    /// The safe head database failed to answer the L1 block that made the block safe.
    #[error("l1AtSafeHead@{block_number}: {error}")]
    SafeDb {
        /// The block.
        block_number: u64,
        /// The database's error.
        error: SafeDbError,
    },
    /// The execution layer failed to answer the block's output.
    #[error("output of block {block_number}: {error}")]
    Engine {
        /// The block.
        block_number: u64,
        /// The execution layer's error.
        error: EngineClientError,
    },
}

/// A local-safe block, its output and the L1 block that first made it safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalSafeOutput {
    /// The block.
    pub(crate) block: L2BlockInfo,
    /// The block's output root preimage.
    pub(crate) output: OutputRoot,
    /// The L1 block that first made the block safe.
    pub(crate) required_l1: BlockNumHash,
}

/// Reads local-safe blocks from the safe head database and the execution layer.
#[derive(Debug, Clone)]
pub(crate) struct LocalSafeHistory {
    engine_client: EngineQueryClient,
    rollup_config: Arc<RollupConfig>,
    safe_db: Option<Arc<dyn SafeDb>>,
}

impl LocalSafeHistory {
    pub(crate) const fn new(
        engine_client: EngineQueryClient,
        rollup_config: Arc<RollupConfig>,
        safe_db: Option<Arc<dyn SafeDb>>,
    ) -> Self {
        Self { engine_client, rollup_config, safe_db }
    }

    /// The engine client the history reads the execution layer with.
    pub(crate) const fn engine_client(&self) -> &EngineQueryClient {
        &self.engine_client
    }

    /// The record of the safe head database that first reached block `block_number`, or `None`
    /// when the database has not recorded a head that high. The genesis block needs no L1 data
    /// and no database.
    fn record(&self, block_number: u64) -> Result<Option<SafeHeadRecord>, HistoryError> {
        if block_number == self.rollup_config.genesis.l2.number {
            return Ok(Some(SafeHeadRecord {
                l1: BlockNumHash { hash: B256::ZERO, number: 0 },
                safe_head: self.rollup_config.genesis.l2,
            }));
        }
        match self
            .safe_db
            .as_ref()
            .ok_or(SafeDbError::NotEnabled)
            .and_then(|database| database.l1_at_safe_head(block_number))
        {
            Ok(record) => Ok(Some(record)),
            Err(SafeDbError::L1AtSafeHeadNotFound) => Ok(None),
            Err(error) => Err(HistoryError::SafeDb { block_number, error }),
        }
    }

    /// Block `block_number`, read once against `sync`, whose local-safe head is at or above it.
    ///
    /// Returns `None` when the read does not hold together: the safe head database has not
    /// recorded `sync`'s local-safe head yet, as the engine publishes a head before derivation
    /// records it, or recorded a head above it, or its record changed during the read, or the
    /// execution layer no longer has the recorded head on its canonical chain. A retry once the
    /// node settles can succeed. Whether the local-safe head itself moved during the read is for
    /// the caller to check, against its own view of the node.
    pub(crate) async fn read(
        &self,
        block_number: u64,
        sync: &EngineSyncState,
    ) -> Result<Option<LocalSafeOutput>, HistoryError> {
        let local_safe = sync.local_safe_head().block_info;
        let Some(record) = self.record(block_number)? else {
            warn!(block_number, local_safe = ?local_safe.id(), "The safe head database has not recorded the local-safe head yet");
            return Ok(None);
        };
        if record.safe_head.number > local_safe.number {
            warn!(block_number, recorded_head = ?record.safe_head, "Recorded history is ahead of the local-safe head");
            return Ok(None);
        }
        let output = self
            .engine_client
            .output_at_ancestor(block_number, record.safe_head)
            .await
            .map_err(|error| HistoryError::Engine { block_number, error })?;
        let history_unchanged = self.record(block_number)? == Some(record);
        let Some((block, output)) = output else { return Ok(None) };
        let within_local_safe =
            block.block_info.number < local_safe.number || block.block_info.id() == local_safe.id();
        Ok((history_unchanged && within_local_safe && block.block_info.number == block_number)
            .then_some(LocalSafeOutput { block, output, required_l1: record.l1 }))
    }
}

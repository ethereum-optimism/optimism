//! The `superroot_atTimestamp` server.

use crate::{
    DecimalChainId, L1State, OutputV0Response, OutputWithRequiredL1, SuperRootApiServer,
    SuperRootAtTimestampResponse, SuperRootResponseData, SuperV1Response,
    l1_watcher::L1WatcherQuerySender,
    local_safe::{HistoryError, LocalSafeHistory},
    safe_db_error::safe_db_error,
};
use alloy_eips::BlockNumHash;
use alloy_primitives::U64;
use async_trait::async_trait;
use jsonrpsee::{
    core::RpcResult,
    types::{ErrorCode, ErrorObject},
};
use kona_engine::{EngineQueryClient, EngineState, EngineSyncState};
use kona_genesis::RollupConfig;
use kona_interop::{OutputRootWithChain, SuperRoot};
use kona_protocol::OutputRoot;
use kona_safedb::SafeDb;
use std::{collections::BTreeMap, sync::Arc};

const MAX_HISTORY_READ_ATTEMPTS: usize = 3;

/// The server for [`SuperRootApiServer`].
#[derive(Debug)]
pub struct SuperRootRpc {
    engine_state: tokio::sync::watch::Receiver<EngineState>,
    l1_watcher_sender: L1WatcherQuerySender,
    rollup_config: Arc<RollupConfig>,
    history: LocalSafeHistory,
}

impl SuperRootRpc {
    /// Constructs a new [`SuperRootRpc`].
    pub fn new(
        engine_client: EngineQueryClient,
        engine_state: tokio::sync::watch::Receiver<EngineState>,
        l1_watcher_sender: L1WatcherQuerySender,
        rollup_config: Arc<RollupConfig>,
        safe_db: Option<Arc<dyn SafeDb>>,
    ) -> Self {
        let history = LocalSafeHistory::new(engine_client, rollup_config.clone(), safe_db);
        Self { engine_state, l1_watcher_sender, rollup_config, history }
    }

    fn chain_id(&self) -> DecimalChainId {
        DecimalChainId(self.rollup_config.l2_chain_id.id())
    }

    async fn current_l1(&self) -> RpcResult<BlockNumHash> {
        let l1_state = L1State::query(&self.l1_watcher_sender).await?;
        Ok(l1_state.current_l1.map(|block| block.id()).unwrap_or_default())
    }

    /// The part of the response that describes the node's progress rather than the requested
    /// block. It is all that is returned while the block at the timestamp is not yet local-safe.
    fn progress_only(
        &self,
        current_l1: BlockNumHash,
        sync: &EngineSyncState,
    ) -> SuperRootAtTimestampResponse {
        SuperRootAtTimestampResponse {
            current_l1,
            current_safe_timestamp: sync.safe_head().block_info.timestamp,
            current_local_safe_timestamp: sync.local_safe_head().block_info.timestamp,
            current_finalized_timestamp: sync.finalized_head().block_info.timestamp,
            optimistic_at_timestamp: BTreeMap::new(),
            chain_ids: vec![self.chain_id()],
            data: None,
        }
    }

    async fn verified_output(
        &self,
        block_number: u64,
    ) -> RpcResult<Option<(OutputRoot, BlockNumHash, EngineSyncState)>> {
        for attempt in 1..=MAX_HISTORY_READ_ATTEMPTS {
            let sync = self.engine_state.borrow().sync_state;
            if block_number > sync.local_safe_head().block_info.number {
                return Ok(None);
            }
            let read = self.history.read(block_number, &sync).await.map_err(history_error)?;
            let current_sync = self.engine_state.borrow().sync_state;
            // An unchanged local-safe head also rules out, in practice, the EL switching away
            // from the recorded head and back during the read: as long as this node alone drives
            // the EL's forkchoice, restoring the same local-safe head takes rewinding and
            // re-deriving every block up to it within that read.
            if let Some(read) = read &&
                current_sync.local_safe_head() == sync.local_safe_head()
            {
                return Ok(Some((read.output, read.required_l1, current_sync)));
            }
            tracing::warn!(
                attempt,
                block_number,
                "Safe head history changed during super-root query; retrying"
            );
        }
        tracing::error!(
            attempts = MAX_HISTORY_READ_ATTEMPTS,
            block_number,
            "Unable to read consistent safe head history"
        );
        Err(ErrorObject::owned(-32000, "safe head history changed during query; retry", None::<()>))
    }
}

/// The error answered for a failed read of the local-safe history: a database error in the shape
/// op-node answers it.
fn history_error(error: HistoryError) -> ErrorObject<'static> {
    match error {
        HistoryError::SafeDb { block_number, error } => {
            safe_db_error(error, format_args!("l1AtSafeHead@{block_number}"))
        }
        error @ HistoryError::Engine { .. } => {
            tracing::error!(%error, "Failed to read the output of a local-safe block");
            ErrorObject::from(ErrorCode::InternalError)
        }
    }
}

#[async_trait]
impl SuperRootApiServer for SuperRootRpc {
    async fn superroot_at_timestamp(
        &self,
        timestamp: U64,
    ) -> RpcResult<SuperRootAtTimestampResponse> {
        let timestamp = timestamp.to::<u64>();
        let config = &self.rollup_config;
        if timestamp < config.genesis.l2_time {
            return Err(ErrorObject::owned(
                ErrorCode::InvalidParams.code(),
                format!(
                    "timestamp {timestamp} precedes the L2 genesis time {}",
                    config.genesis.l2_time
                ),
                None::<()>,
            ));
        }
        let block_number = config.block_number_from_timestamp(timestamp);

        // The L1 block derivation is at is read before the view and again after it, as the
        // interop namespace's `blockAtTimestamp` does, so that an undo between the two reads,
        // which moves derivation back, is not answered with derivation's L1 block from before it.
        let mut read = None;
        for attempt in 1..=MAX_HISTORY_READ_ATTEMPTS {
            let current_l1 = self.current_l1().await?;
            let verified = self.verified_output(block_number).await?;
            let sync = self.engine_state.borrow().sync_state;
            if self.current_l1().await? == current_l1 {
                read = Some((current_l1, verified, sync));
                break;
            }
            tracing::warn!(
                attempt,
                block_number,
                "Derivation's L1 block changed during super-root query; retrying"
            );
        }
        let Some((current_l1, verified, sync)) = read else {
            return Err(ErrorObject::owned(
                -32000,
                "derivation's L1 block changed during query; retry",
                None::<()>,
            ));
        };
        let Some((output, required_l1, sync)) = verified else {
            return Ok(self.progress_only(current_l1, &sync));
        };
        let output_root = output.hash();
        let chain_id = self.chain_id();
        let super_root =
            SuperRoot::new(timestamp, vec![OutputRootWithChain::new(chain_id.0, output_root)]);

        let mut response = self.progress_only(current_l1, &sync);
        response.optimistic_at_timestamp.insert(
            chain_id,
            OutputWithRequiredL1 {
                output: OutputV0Response::from(&output),
                output_root,
                required_l1,
            },
        );
        response.data = Some(SuperRootResponseData {
            verified_required_l1: required_l1,
            super_v1: SuperV1Response::from(&super_root),
            super_root: super_root.hash(),
        });
        Ok(response)
    }
}

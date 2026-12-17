//! A task to insert an unsafe payload into the execution engine.

use crate::{
    EngineClient, EngineState, ExecutableEngineTask, ImportedBlockSink, InsertTaskError,
    state::EngineSyncStateUpdate, task_queue::synchronize,
};
use alloy_rpc_types_engine::{ExecutionPayloadInputV2, PayloadStatusEnum};
use async_trait::async_trait;
use kona_genesis::RollupConfig;
use kona_protocol::L2BlockInfo;
use op_alloy_consensus::OpBlock;
use op_alloy_provider::ext::engine::OpEngineApi;
use op_alloy_rpc_types_engine::OpExecutionPayloadEnvelope;
use std::sync::Arc;

/// The task to insert a payload into the execution engine.
#[derive(Debug, Clone)]
pub struct InsertTask {
    /// The engine client.
    client: Arc<EngineClient>,
    /// The rollup config.
    rollup_config: Arc<RollupConfig>,
    /// The complete execution payload envelope.
    payload: OpExecutionPayloadEnvelope,
    /// If the payload is safe this is true.
    /// A payload is safe if it is derived from a safe block.
    is_payload_safe: bool,
    /// Where to hand the decoded block once the engine has canonicalized it.
    block_sink: Arc<dyn ImportedBlockSink>,
}

impl InsertTask {
    /// Creates a new insert task.
    pub const fn new(
        client: Arc<EngineClient>,
        rollup_config: Arc<RollupConfig>,
        payload: OpExecutionPayloadEnvelope,
        is_attributes_derived: bool,
        block_sink: Arc<dyn ImportedBlockSink>,
    ) -> Self {
        Self { client, rollup_config, payload, is_payload_safe: is_attributes_derived, block_sink }
    }
}

#[async_trait]
impl ExecutableEngineTask for InsertTask {
    type Output = L2BlockInfo;

    type Error = InsertTaskError;

    /// An unsafe payload at or below the local-safe head is skipped, as op-node also drops it: the
    /// derived chain already settled that height. Importing it would move the unsafe head below
    /// the safe heads, a forkchoice the execution layer rejects as invalid, which resets the
    /// engine. Such a payload arrives when gossip of a block reaches the engine after derivation
    /// built that block, as after an execution layer outage.
    async fn execute(&self, state: &mut EngineState) -> Result<L2BlockInfo, InsertTaskError> {
        let local_safe_head = state.sync_state.local_safe_head().block_info.number;
        let number = self.payload.block_number();
        if !self.is_payload_safe && number <= local_safe_head {
            return Err(InsertTaskError::BelowLocalSafeHead { number, local_safe_head });
        }
        insert_payload(
            self.client.as_ref(),
            &self.rollup_config,
            state,
            self.payload.clone(),
            self.is_payload_safe,
            self.block_sink.as_ref(),
        )
        .await
    }
}

/// Inserts `payload` into the execution engine with `engine_newPayload`, then makes it the unsafe
/// head, and the safe head too if `is_payload_safe`, with a forkchoice update. Returns the
/// inserted block's [`L2BlockInfo`].
///
/// Once the block is canonical it is handed to `block_sink`.
#[tracing::instrument(
    name = "insert",
    target = "engine",
    level = "info",
    skip_all,
    fields(
        hash = %payload.block_hash(),
        number = payload.block_number(),
        l2_time = payload.timestamp(),
        is_payload_safe,
    )
)]
pub(in crate::task_queue) async fn insert_payload(
    client: &EngineClient,
    rollup_config: &RollupConfig,
    state: &mut EngineState,
    payload: OpExecutionPayloadEnvelope,
    is_payload_safe: bool,
    block_sink: &dyn ImportedBlockSink,
) -> Result<L2BlockInfo, InsertTaskError> {
    // Insert the new payload.
    // Form the new unsafe block ref from the execution payload.
    let response = match payload.clone() {
        // A V1 envelope has no withdrawals, so it is a pre-Canyon payload. It goes through
        // engine_newPayloadV2, which accepts a V1 payload; op-reth serves no engine_newPayloadV1.
        OpExecutionPayloadEnvelope::V1(payload) => {
            let payload_input =
                ExecutionPayloadInputV2 { execution_payload: payload, withdrawals: None };
            client.new_payload_v2(payload_input).await
        }
        OpExecutionPayloadEnvelope::V2(payload) => {
            let payload_input = ExecutionPayloadInputV2 {
                execution_payload: payload.payload_inner,
                withdrawals: Some(payload.withdrawals),
            };
            client.new_payload_v2(payload_input).await
        }
        OpExecutionPayloadEnvelope::V3 { payload, parent_beacon_block_root } => {
            client.new_payload_v3(payload, parent_beacon_block_root).await
        }
        OpExecutionPayloadEnvelope::V4 { payload, parent_beacon_block_root } => {
            client.new_payload_v4(payload, parent_beacon_block_root).await
        }
    };

    // Check the `engine_newPayload` response.
    let response = response.map_err(InsertTaskError::InsertFailed)?;
    if !matches!(response.status, PayloadStatusEnum::Valid | PayloadStatusEnum::Syncing) {
        return Err(InsertTaskError::UnexpectedPayloadStatus(response.status));
    }

    let block: OpBlock = payload.try_into_block().map_err(InsertTaskError::FromBlockError)?;
    let new_unsafe_ref = L2BlockInfo::from_block_and_genesis(&block, &rollup_config.genesis)
        .map_err(InsertTaskError::L2BlockInfoConstruction)?;

    // Send a FCU to canonicalize the imported block.
    synchronize(
        client,
        state,
        EngineSyncStateUpdate {
            unsafe_head: Some(new_unsafe_ref),
            local_safe_head: is_payload_safe.then_some(new_unsafe_ref),
            safe_head: is_payload_safe.then_some(new_unsafe_ref),
            ..Default::default()
        },
    )
    .await?;

    // The block is now canonical, so anything reading the L2 chain locally can rely on it.
    block_sink.block_imported(block, new_unsafe_ref);

    info!(
        target: "engine",
        hash = %new_unsafe_ref.block_info.hash,
        number = new_unsafe_ref.block_info.number,
        "Inserted new unsafe block"
    );

    Ok(new_unsafe_ref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EngineTaskError, EngineTaskErrorSeverity, NoopBlockSink,
        test_utils::{TestEngineStateBuilder, test_block_info, test_engine_client, test_l2_block},
    };
    use alloy_rpc_types_engine::{ExecutionPayloadV1, PayloadStatus};

    /// Gossip of a block can reach the engine after derivation built it, as after an execution
    /// layer outage. Importing it would move the unsafe head below the safe heads, a forkchoice the
    /// execution layer rejects as invalid, so the task is skipped without an engine API call. The
    /// local-safe head is the bound: a safe head that lags it, as with interop, does not admit a
    /// payload between the two.
    #[rstest::rstest]
    #[case::below_local_safe(7, 8)]
    #[case::at_local_safe(8, 8)]
    #[case::between_safe_and_local_safe(6, 5)]
    #[tokio::test]
    async fn unsafe_payload_at_or_below_the_local_safe_head_is_skipped(
        #[case] number: u64,
        #[case] safe_head: u64,
    ) {
        let cfg = Arc::new(RollupConfig::default());
        let (client, l1, l2) = test_engine_client(cfg.clone());
        let mut state = TestEngineStateBuilder::new()
            .with_unsafe_head(test_block_info(8))
            .with_local_safe_head(test_block_info(8))
            .with_safe_head(test_block_info(safe_head))
            .build();
        let before = state;
        let block = test_l2_block(number, Default::default(), 0);
        let task = InsertTask::new(
            Arc::new(client),
            cfg,
            OpExecutionPayloadEnvelope::V1(ExecutionPayloadV1::from_block_slow(&block)),
            false,
            Arc::new(NoopBlockSink),
        );

        let err = task.execute(&mut state).await.unwrap_err();

        assert!(
            matches!(err, InsertTaskError::BelowLocalSafeHead { number: n, local_safe_head: 8 } if n == number),
            "got {err:?}"
        );
        assert_eq!(err.severity(), EngineTaskErrorSeverity::Skip);
        assert_eq!(state, before);
        l1.assert_finished();
        l2.assert_finished();
    }

    /// A derived payload is not gossip: it may land at the local-safe head, and is still imported
    /// with `engine_newPayload` and a forkchoice update that makes it the safe heads.
    #[tokio::test]
    async fn safe_payload_at_the_local_safe_head_is_imported() {
        let envelope = OpExecutionPayloadEnvelope::V1(ExecutionPayloadV1::from_block_slow(
            &test_l2_block(0, Default::default(), 0),
        ));
        // Pin genesis to this block so the L2BlockInfo can be built without an L1-info deposit.
        let block: OpBlock = envelope.clone().try_into_block().unwrap();
        let mut cfg = RollupConfig::default();
        cfg.genesis.l2.hash = block.header.hash_slow();
        let cfg = Arc::new(cfg);
        let valid = || PayloadStatus::from_status(PayloadStatusEnum::Valid);
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect("engine_newPayloadV2", valid());
        l2.expect(
            "engine_forkchoiceUpdatedV3",
            alloy_rpc_types_engine::ForkchoiceUpdated::new(valid()),
        );
        // The default state's local-safe head is block 0, the payload's height.
        let mut state = EngineState::default();
        let task = InsertTask::new(Arc::new(client), cfg, envelope, true, Arc::new(NoopBlockSink));

        let inserted = task.execute(&mut state).await.unwrap();

        assert_eq!(inserted.block_info.number, 0);
        assert_eq!(state.sync_state.unsafe_head(), inserted);
        assert_eq!(state.sync_state.local_safe_head(), inserted);
        assert_eq!(state.sync_state.safe_head(), inserted);
        l1.assert_finished();
        l2.assert_finished();
    }
}

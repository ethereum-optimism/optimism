//! A task to consolidate the engine state.

use crate::{
    ConsolidateTaskError, DelegatedSafeHeads, EngineClient, EngineState, ExecutableEngineTask,
    ImportedBlockSink,
};
use async_trait::async_trait;
use kona_genesis::RollupConfig;
use kona_protocol::OpAttributesWithParent;
use std::sync::Arc;

/// Input for consolidation - either derived attributes or delegated safe heads
#[derive(Debug, Clone)]
pub enum ConsolidateInput {
    /// Consolidate based on derived attributes.
    Attributes(Box<OpAttributesWithParent>),
    /// Derivation Delegation: consolidate onto the safe heads a derivation delegate reports.
    Delegated(Box<DelegatedSafeHeads>),
}

impl From<DelegatedSafeHeads> for ConsolidateInput {
    fn from(heads: DelegatedSafeHeads) -> Self {
        Self::Delegated(Box::new(heads))
    }
}

impl From<OpAttributesWithParent> for ConsolidateInput {
    fn from(v: OpAttributesWithParent) -> Self {
        Self::Attributes(Box::new(v))
    }
}

/// The [`ConsolidateTask`] attempts to consolidate the engine state
/// using the specified derived attributes or delegated safe heads.
#[derive(Debug, Clone)]
pub struct ConsolidateTask {
    /// The engine client.
    pub client: Arc<EngineClient>,
    /// The [`RollupConfig`].
    pub cfg: Arc<RollupConfig>,
    /// The input for consolidation (either derived attributes or delegated safe heads).
    pub input: ConsolidateInput,
    /// Where to hand the decoded block once the engine has canonicalized it.
    pub block_sink: Arc<dyn ImportedBlockSink>,
}

impl ConsolidateTask {
    /// Creates a new [`ConsolidateTask`] with the specified input
    pub const fn new(
        client: Arc<EngineClient>,
        cfg: Arc<RollupConfig>,
        input: ConsolidateInput,
        block_sink: Arc<dyn ImportedBlockSink>,
    ) -> Self {
        Self { client, cfg, input, block_sink }
    }

    /// Attempts consolidation on the engine state: derived attributes against the execution
    /// layer's block at their height, or delegated safe heads below the unsafe head.
    pub async fn consolidate(&self, state: &mut EngineState) -> Result<(), ConsolidateTaskError> {
        match &self.input {
            ConsolidateInput::Attributes(attributes) => {
                self.consolidate_derived(state, attributes).await
            }
            ConsolidateInput::Delegated(heads) => self.consolidate_followed(state, heads).await,
        }
    }
}

#[async_trait]
impl ExecutableEngineTask for ConsolidateTask {
    type Output = ();

    type Error = ConsolidateTaskError;

    /// Derived attributes are consolidated in the `derived` module, and safe heads followed from
    /// a source in the `followed` module.
    async fn execute(&self, state: &mut EngineState) -> Result<(), ConsolidateTaskError> {
        match &self.input {
            ConsolidateInput::Attributes(attributes) => {
                self.execute_derived(state, attributes).await
            }
            ConsolidateInput::Delegated(heads) => self.execute_followed(state, heads).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        task_queue::tasks::consolidate::test_helpers::{RecordingSink, genesis_pinned_block},
        test_utils::{delegated_safe_heads, test_engine_client},
    };

    use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};

    use kona_protocol::{BlockInfo, L2BlockInfo};

    use std::sync::Arc;

    #[tokio::test]
    async fn consolidated_blocks_are_handed_to_the_block_sink() {
        // Consolidation reads the unsafe block in full to compare it against the derived
        // attributes; the next attributes built ask for this same block's system config, so it
        // must reach the sink rather than being dropped.
        let (block, cfg) = genesis_pinned_block(0);
        let block_hash = block.header.hash;
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_params("eth_getBlockByNumber", serde_json::json!(["0x0", true]), block);
        l2.expect(
            "engine_forkchoiceUpdatedV3",
            ForkchoiceUpdated::new(PayloadStatus::from_status(PayloadStatusEnum::Valid)),
        );
        let client = Arc::new(client);

        let safe_l2 = L2BlockInfo {
            block_info: BlockInfo { hash: block_hash, number: 0, ..Default::default() },
            ..Default::default()
        };
        let sink = Arc::new(RecordingSink::default());
        let task =
            ConsolidateTask::new(client, cfg, delegated_safe_heads(safe_l2, safe_l2), sink.clone());

        task.consolidate(&mut EngineState::default()).await.unwrap();

        assert_eq!(sink.0.lock().unwrap().as_slice(), &[block_hash]);
        l1.assert_finished();
        l2.assert_finished();
    }
}

//! A task to consolidate the engine state.

use crate::{
    ConsolidateTaskError, DeniedBlocks, EngineClient, EngineState, ExecutableEngineTask,
    ImportedBlockSink, SourceSafeHeads,
};
use async_trait::async_trait;
use kona_genesis::RollupConfig;
use kona_protocol::OpAttributesWithParent;
use std::sync::Arc;

/// Input for consolidation - either derived attributes or source safe heads
#[derive(Debug, Clone)]
pub enum ConsolidateInput {
    /// Consolidate based on derived attributes.
    Attributes(Box<OpAttributesWithParent>),
    /// Light CL mode: consolidate onto the safe heads a source reports.
    Followed(Box<SourceSafeHeads>),
}

impl From<SourceSafeHeads> for ConsolidateInput {
    fn from(heads: SourceSafeHeads) -> Self {
        Self::Followed(Box::new(heads))
    }
}

impl From<OpAttributesWithParent> for ConsolidateInput {
    fn from(v: OpAttributesWithParent) -> Self {
        Self::Attributes(Box::new(v))
    }
}

/// The [`ConsolidateTask`] attempts to consolidate the engine state
/// using the specified derived attributes or source safe heads.
#[derive(Debug, Clone)]
pub struct ConsolidateTask {
    /// The engine client.
    pub client: Arc<EngineClient>,
    /// The [`RollupConfig`].
    pub cfg: Arc<RollupConfig>,
    /// The input for consolidation (either derived attributes or source safe heads).
    pub input: ConsolidateInput,
    /// Where to hand the decoded block once the engine has canonicalized it.
    pub block_sink: Arc<dyn ImportedBlockSink>,
    /// The blocks a cross-chain verifier denied, which derived attributes never import.
    pub denied: DeniedBlocks,
}

impl ConsolidateTask {
    /// Creates a new [`ConsolidateTask`] with the specified input, for a node that follows no
    /// cross-chain verifier.
    pub fn new(
        client: Arc<EngineClient>,
        cfg: Arc<RollupConfig>,
        input: ConsolidateInput,
        block_sink: Arc<dyn ImportedBlockSink>,
    ) -> Self {
        Self { client, cfg, input, block_sink, denied: DeniedBlocks::none() }
    }

    /// Consults `denied` before importing a block from derived attributes.
    pub fn with_denied_blocks(self, denied: DeniedBlocks) -> Self {
        Self { denied, ..self }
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
            ConsolidateInput::Followed(heads) => self.execute_followed(state, heads).await,
        }
    }
}

//! Consolidation onto payload attributes kona derived from L1 itself.
//!
//! When the attributes match the block the execution layer already has at their height, usually
//! from gossip, that block becomes safe without being executed again. A mismatch builds the block
//! from the attributes, which reorgs the unsafe chain. Derived mode moves the local-safe head, and
//! the cross-safe head with it, since kona verifies no cross-chain messages itself, unless a
//! cross-chain verifier moves the cross-safe head ([`crate::SafeLabel::Verified`]). A block the
//! verifier denied is never adopted: it is replaced with its deposits-only block.

use super::ConsolidateTask;
use crate::{
    ConsolidateTaskError, EngineState, ReplaceDeniedError,
    state::EngineSyncStateUpdate,
    task_queue::{build_and_import, replace_denied, synchronize, synchronize_unconditionally},
};
use alloy_eips::BlockNumHash;
use alloy_rpc_types_eth::Block;
use kona_protocol::{L2BlockInfo, OpAttributesWithParent};
use op_alloy_rpc_types::Transaction;

impl ConsolidateTask {
    /// Consolidates derived attributes as long as the unsafe head is ahead of the local-safe head,
    /// and builds their block otherwise. The local-safe head is advanced through the normal
    /// derivation flow, where the derivation actor and the engine actor coordinate both local-safe
    /// and unsafe heads.
    pub(super) async fn execute_derived(
        &self,
        state: &mut EngineState,
        attributes: &OpAttributesWithParent,
    ) -> Result<(), ConsolidateTaskError> {
        // Derivation builds on the local-safe head. Attributes on another block were derived
        // before a reset or a denied block moved the local-safe head, and derivation restarts.
        let local_safe = state.sync_state.local_safe_head().block_info.id();
        let parent = attributes.parent.block_info.id();
        if parent != local_safe {
            return Err(ConsolidateTaskError::StaleAttributes { parent, local_safe });
        }
        if state.sync_state.local_safe_head().block_info.number <
            state.sync_state.unsafe_head().block_info.number
        {
            self.consolidate_derived(state, attributes).await
        } else {
            self.build_and_import_attributes(state, attributes).await
        }
    }

    /// This is used when the [`ConsolidateTask`] fails to consolidate the engine state
    async fn build_and_import_attributes(
        &self,
        state: &mut EngineState,
        attributes: &OpAttributesWithParent,
    ) -> Result<(), ConsolidateTaskError> {
        build_and_import(
            self.client.as_ref(),
            &self.cfg,
            state,
            attributes.clone(),
            &self.denied,
            self.block_sink.as_ref(),
        )
        .await?;
        Ok(())
    }

    /// Looks up the execution layer's block at `block_num`, `None` if it has none.
    async fn unsafe_block(
        &self,
        block_num: u64,
    ) -> Result<Option<Block<Transaction>>, ConsolidateTaskError> {
        self.client
            .l2_block_by_label(block_num.into())
            .await
            .map_err(|_| ConsolidateTaskError::FailedToFetchUnsafeL2Block)
    }

    /// Consolidates the derived attributes against the execution layer's block at their height.
    #[tracing::instrument(
        name = "consolidate",
        target = "engine",
        level = "info",
        skip_all,
        fields(number = attributes.block_number())
    )]
    async fn consolidate_derived(
        &self,
        state: &mut EngineState,
        attributes: &OpAttributesWithParent,
    ) -> Result<(), ConsolidateTaskError> {
        // Fetch the unsafe L2 block
        let block_num = attributes.block_number();
        let block = match self.unsafe_block(block_num).await? {
            Some(block) => block,
            // The execution layer answers the engine's unchanged forkchoice with `SYNCING` while it
            // syncs toward the unsafe head, and the task then waits for it to fill the block in. A
            // reset would instead restart from the execution layer's own labels, which are genesis
            // after a datadir wipe, and derive the chain again. Like op-node, the engine resets
            // only when an execution layer that has the unsafe head still lacks the block.
            None => {
                synchronize_unconditionally(
                    self.client.as_ref(),
                    state,
                    EngineSyncStateUpdate::default(),
                )
                .await?;
                if !state.el_applied_last_forkchoice {
                    debug!(
                        target: "engine",
                        block_num,
                        unsafe_number = state.sync_state.unsafe_head().block_info.number,
                        "Waiting for the execution layer to sync the derived block"
                    );
                    return Err(ConsolidateTaskError::MissingUnsafeL2BlockDuringElSync(block_num));
                }
                self.unsafe_block(block_num).await?.ok_or_else(|| {
                    warn!(target: "engine", "Received `None` block for {}", block_num);
                    ConsolidateTaskError::MissingUnsafeL2Block(block_num)
                })?
            }
        };
        let block_hash = block.header.hash;

        if !crate::AttributesMatch::check(&self.cfg, attributes, &block).is_match() {
            debug!(
                target: "engine",
                input = ?self.input,
                block_hash = %block_hash,
                "ConsolidateInput mismatch! Initiating reorg",
            );
            return self.build_and_import_attributes(state, attributes).await;
        }

        // The block derived attributes produce is never adopted once denied, whether the node
        // still has it or re-derives it.
        let block_id = BlockNumHash { number: block_num, hash: block_hash };
        if self
            .denied
            .contains(block_id, block.header.timestamp)
            .map_err(ReplaceDeniedError::from)?
        {
            return Err(replace_denied(
                self.client.as_ref(),
                &self.cfg,
                state,
                attributes,
                block_id,
                self.block_sink.as_ref(),
            )
            .await
            .into());
        }

        trace!(
            target: "engine",
            input = ?self.input,
            block_hash = %block_hash,
            "Consolidating engine state",
        );
        let consensus_block =
            block.into_consensus().map_transactions(|t| t.inner.inner.into_inner());
        let block_info = match L2BlockInfo::from_block_and_genesis(
            &consensus_block,
            &self.cfg.genesis,
        ) {
            Ok(block_info) => block_info,
            Err(e) => {
                // Continue on to build the block since we failed to construct the block info.
                warn!(target: "engine", ?e, "Failed to construct L2BlockInfo, proceeding to build task");
                return self.build_and_import_attributes(state, attributes).await;
            }
        };

        // A span batch's blocks before its last one only move the safe label; the last block's
        // forkchoice update delivers them all. This avoids sending a FCU call for every block in
        // the span batch.
        if !attributes.is_last_in_span {
            // The next attributes built are this block's child, and ask for its config.
            self.block_sink.block_imported(consensus_block, block_info);

            // Apply a transient update to the safe head.
            state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
                local_safe_head: Some(block_info),
                ..Default::default()
            });

            info!(
                target: "engine",
                hash = %block_info.block_info.hash,
                number = block_info.block_info.number,
                "Updated safe head via L1 consolidation"
            );

            return Ok(());
        }

        // The next attributes built are this block's child, and ask for its config.
        self.block_sink.block_imported(consensus_block, block_info);

        // Derived attributes move the local-safe head on every consolidation, so an unchanged
        // forkchoice was already sent. The safe label moves along unless a cross-chain verifier
        // moves it, see [`crate::SafeLabel`].
        let update =
            EngineSyncStateUpdate { local_safe_head: Some(block_info), ..Default::default() };
        synchronize(self.client.as_ref(), state, update).await.map_err(|e| {
            warn!(target: "engine", ?e, "Consolidation failed");
            e
        })?;

        info!(
            target: "engine",
            hash = %block_info.block_info.hash,
            number = block_info.block_info.number,
            "Updated safe head via L1 consolidation"
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConsolidateInput, EngineClient, EngineTaskError, ExecutableEngineTask, NoopBlockSink,
        SealTaskError,
        task_queue::tasks::consolidate::test_helpers::{
            RecordingSink, block_info_of, engine_state_with_safe_head, with_safe_head,
        },
        test_utils::{TestAttributesBuilder, l1_info_deposit, test_block_info, test_engine_client},
    };
    use alloy_consensus::transaction::Recovered;
    use alloy_eips::Encodable2718;
    use alloy_primitives::Address;
    use alloy_rpc_types_engine::PayloadStatusEnum;
    use alloy_rpc_types_eth::{Block as RpcBlock, BlockTransactions, Header as RpcHeader};
    use kona_genesis::RollupConfig;
    use kona_protocol::OpAttributesWithParent;
    use op_alloy_rpc_types::Transaction;
    use std::sync::Arc;

    const DEPOSIT: u8 = op_alloy_consensus::DEPOSIT_TX_TYPE_ID;

    fn holocene_cfg() -> Arc<RollupConfig> {
        let mut cfg = RollupConfig::default();
        cfg.hardforks.ecotone_time = Some(0);
        cfg.hardforks.holocene_time = Some(0);
        Arc::new(cfg)
    }

    fn derived(transactions: Vec<alloy_primitives::Bytes>) -> OpAttributesWithParent {
        crate::test_utils::TestAttributesBuilder::new()
            .with_parent(crate::test_utils::test_block_info(10))
            .with_transactions(transactions)
            .build()
    }

    async fn build_derived(
        client: Arc<EngineClient>,
        cfg: Arc<RollupConfig>,
        attributes: &OpAttributesWithParent,
    ) -> ConsolidateTaskError {
        let mut state = crate::test_utils::TestEngineStateBuilder::new()
            .with_unsafe_head(attributes.parent)
            .build();
        let task = ConsolidateTask::new(
            client,
            cfg,
            ConsolidateInput::Attributes(Box::new(attributes.clone())),
            Arc::new(crate::NoopBlockSink),
        );
        task.build_and_import_attributes(&mut state, attributes)
            .await
            .expect_err("the mock never completes a seal")
    }

    // An FCU rejection with -38003 (invalid payload attributes) triggers deposits-only recovery.
    #[tokio::test]
    async fn attributes_rejected_at_fcu_are_replaced_with_deposits_only() {
        let deposit = alloy_primitives::Bytes::from(vec![DEPOSIT, 0x01]);
        let attributes = derived(vec![deposit.clone(), alloy_primitives::Bytes::from(vec![0x02])]);
        let cfg = holocene_cfg();
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_error_code("engine_forkchoiceUpdatedV3", -38003);
        let forkchoice = crate::test_utils::TestEngineStateBuilder::new()
            .with_unsafe_head(attributes.parent)
            .build()
            .sync_state
            .create_forkchoice_state();
        l2.expect_params(
            "engine_forkchoiceUpdatedV3",
            serde_json::json!([forkchoice, attributes.as_deposits_only().attributes]),
            alloy_rpc_types_engine::ForkchoiceUpdated {
                payload_status: alloy_rpc_types_engine::PayloadStatus::from_status(
                    alloy_rpc_types_engine::PayloadStatusEnum::Valid,
                ),
                payload_id: Some(alloy_rpc_types_engine::PayloadId::new([1; 8])),
            },
        );
        l2.expect_error("engine_getPayloadV3");
        let err = build_derived(Arc::new(client), cfg, &attributes).await;
        l1.assert_finished();
        l2.assert_finished();
        // The mock fails the replacement's getPayload.
        assert!(
            matches!(
                err,
                ConsolidateTaskError::SealTaskFailed(
                    SealTaskError::DepositOnlyPayloadReattemptFailed
                )
            ),
            "got {err:?}",
        );
    }

    // An internal error at FCU is a failure of the execution layer, not of the batch.
    #[tokio::test]
    async fn internal_error_at_fcu_is_retried_not_replaced() {
        let attributes = derived(vec![
            alloy_primitives::Bytes::from(vec![DEPOSIT, 0x01]),
            alloy_primitives::Bytes::from(vec![0x02]),
        ]);
        let cfg = holocene_cfg();
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_error("engine_forkchoiceUpdatedV3");
        let err = build_derived(Arc::new(client), cfg, &attributes).await;
        l1.assert_finished();
        l2.assert_finished();
        assert!(matches!(err, ConsolidateTaskError::BuildTaskFailed(_)), "got {err:?}");
        assert_eq!(err.severity(), crate::EngineTaskErrorSeverity::Temporary);
    }

    #[tokio::test]
    async fn transport_failure_at_fcu_is_retried_not_replaced() {
        let attributes = derived(vec![
            alloy_primitives::Bytes::from(vec![DEPOSIT, 0x01]),
            alloy_primitives::Bytes::from(vec![0x02]),
        ]);
        let cfg = holocene_cfg();
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_transport_error("engine_forkchoiceUpdatedV3");
        let err = build_derived(Arc::new(client), cfg, &attributes).await;
        l1.assert_finished();
        l2.assert_finished();
        assert!(matches!(err, ConsolidateTaskError::BuildTaskFailed(_)), "got {err:?}");
        assert_eq!(err.severity(), crate::EngineTaskErrorSeverity::Temporary);
    }

    // Before Holocene, nothing replaces rejected attributes, so the task keeps the rejection.
    #[tokio::test]
    async fn attributes_rejected_at_fcu_before_holocene_are_not_replaced() {
        let attributes = derived(vec![
            alloy_primitives::Bytes::from(vec![DEPOSIT, 0x01]),
            alloy_primitives::Bytes::from(vec![0x02]),
        ]);
        let mut cfg = RollupConfig::default();
        cfg.hardforks.ecotone_time = Some(0);
        let cfg = Arc::new(cfg);
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_error_code("engine_forkchoiceUpdatedV3", -38003);
        let err = build_derived(Arc::new(client), cfg, &attributes).await;
        l1.assert_finished();
        l2.assert_finished();
        assert!(
            matches!(&err, ConsolidateTaskError::BuildTaskFailed(build) if build.is_invalid_attributes()),
            "got {err:?}"
        );
    }

    /// Derived attributes whose block is missing below the unsafe head wait while the execution
    /// layer syncs toward the unsafe head, instead of resetting the engine.
    #[tokio::test]
    async fn derived_attributes_missing_from_syncing_el_wait() {
        let cfg = Arc::new(RollupConfig::default());
        let attributes = derived_attributes(true);
        let mut state = engine_state_with_safe_head(attributes.parent);
        let sync_state_before = state.sync_state;
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_block_by_number(10, None);
        l2.expect_forkchoice_updated(
            sync_state_before.create_forkchoice_state(),
            PayloadStatusEnum::Syncing,
        );
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            ConsolidateInput::Attributes(Box::new(attributes)),
            Arc::new(NoopBlockSink),
        );

        let err = task.execute(&mut state).await.unwrap_err();

        assert!(
            matches!(err, ConsolidateTaskError::MissingUnsafeL2BlockDuringElSync(10)),
            "got {err:?}"
        );
        assert_eq!(err.severity(), crate::EngineTaskErrorSeverity::Wait);
        assert_eq!(state.sync_state, sync_state_before);
        assert!(!state.el_applied_last_forkchoice);
        l1.assert_finished();
        l2.assert_finished();
    }

    /// An execution layer that cannot be asked whether it has the unsafe head has not shown that it
    /// lost the derived block, so the task is retried instead of resetting the engine.
    #[tokio::test]
    async fn derived_attributes_missing_from_unreachable_el_are_retried() {
        let cfg = Arc::new(RollupConfig::default());
        let attributes = derived_attributes(true);
        let mut state = engine_state_with_safe_head(attributes.parent);
        let state_before = state;
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_block_by_number(10, None);
        l2.expect_transport_error("engine_forkchoiceUpdatedV3");
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            ConsolidateInput::Attributes(Box::new(attributes)),
            Arc::new(NoopBlockSink),
        );

        let err = task.execute(&mut state).await.unwrap_err();

        assert!(matches!(err, ConsolidateTaskError::ForkchoiceUpdateFailed(_)), "got {err:?}");
        assert_eq!(err.severity(), crate::EngineTaskErrorSeverity::Temporary);
        assert_eq!(state, state_before);
        l1.assert_finished();
        l2.assert_finished();
    }

    /// An execution layer that has the unsafe head but not the derived block below it has lost
    /// the block or is on another chain, so the engine still resets.
    #[tokio::test]
    async fn derived_attributes_missing_from_synced_el_reset_the_engine() {
        let cfg = Arc::new(RollupConfig::default());
        let attributes = derived_attributes(true);
        let mut state = engine_state_with_safe_head(attributes.parent);
        let state_before = state;
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_block_by_number(10, None);
        l2.expect_forkchoice_updated(
            state.sync_state.create_forkchoice_state(),
            PayloadStatusEnum::Valid,
        );
        l2.expect_block_by_number(10, None);
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            ConsolidateInput::Attributes(Box::new(attributes)),
            Arc::new(NoopBlockSink),
        );

        let err = task.execute(&mut state).await.unwrap_err();

        assert!(matches!(err, ConsolidateTaskError::MissingUnsafeL2Block(10)), "got {err:?}");
        assert_eq!(err.severity(), crate::EngineTaskErrorSeverity::Reset);
        assert_eq!(state, state_before);
        l1.assert_finished();
        l2.assert_finished();
    }

    /// The execution layer can commit the derived block between the lookup and its answer that it
    /// has the unsafe head, as when it finishes syncing. The block is then consolidated.
    #[tokio::test]
    async fn derived_attributes_consolidate_once_el_has_unsafe_head() {
        let cfg = Arc::new(RollupConfig::default());
        let attributes = derived_attributes(true);
        let block = unsafe_block_matching(&attributes);
        let mut state = engine_state_with_safe_head(attributes.parent);
        let expected_sync_state = with_safe_head(&state, block_info_of(&cfg, &block));
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_block_by_number(10, None);
        l2.expect_forkchoice_updated(
            state.sync_state.create_forkchoice_state(),
            PayloadStatusEnum::Valid,
        );
        l2.expect_block_by_number(10, Some(block));
        l2.expect_forkchoice_updated(
            expected_sync_state.create_forkchoice_state(),
            PayloadStatusEnum::Valid,
        );
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            ConsolidateInput::Attributes(Box::new(attributes)),
            Arc::new(NoopBlockSink),
        );

        task.execute(&mut state).await.unwrap();

        assert_eq!(state.sync_state, expected_sync_state);
        l1.assert_finished();
        l2.assert_finished();
    }

    fn derived_attributes(is_last_in_span: bool) -> OpAttributesWithParent {
        let mut attributes = TestAttributesBuilder::new()
            .with_parent(test_block_info(9))
            .with_transactions(vec![l1_info_deposit().encoded_2718().into()])
            .build();
        attributes.is_last_in_span = is_last_in_span;
        attributes
    }

    /// The unsafe block that `attributes` derive, so consolidation finds it consistent.
    fn unsafe_block_matching(attributes: &OpAttributesWithParent) -> RpcBlock<Transaction> {
        let payload_attributes = &attributes.attributes.payload_attributes;
        let header = alloy_consensus::Header {
            beneficiary: payload_attributes.suggested_fee_recipient,
            gas_limit: attributes.attributes.gas_limit.unwrap(),
            mix_hash: payload_attributes.prev_randao,
            number: attributes.block_number(),
            parent_beacon_block_root: payload_attributes.parent_beacon_block_root,
            parent_hash: attributes.parent.block_info.hash,
            timestamp: payload_attributes.timestamp,
            ..Default::default()
        };
        let deposit = Transaction::from_transaction(
            Recovered::new_unchecked(l1_info_deposit(), Address::ZERO),
            Default::default(),
        );
        RpcBlock::new(RpcHeader::new(header), BlockTransactions::Full(vec![deposit]))
    }

    /// Derived blocks inside a span batch only move the safe label; the span's last block sends
    /// the forkchoice update that delivers it.
    #[rstest::rstest]
    #[case::intermediate_block_defers_forkchoice(false, 0)]
    #[case::last_block_sends_forkchoice(true, 1)]
    #[tokio::test]
    async fn span_batch_sends_forkchoice_only_at_its_last_block(
        #[case] is_last_in_span: bool,
        #[case] forkchoice_updates: usize,
    ) {
        let cfg = Arc::new(RollupConfig::default());
        let attributes = derived_attributes(is_last_in_span);
        let block = unsafe_block_matching(&attributes);
        let derived_safe_head = block_info_of(&cfg, &block);
        let mut state = engine_state_with_safe_head(attributes.parent);
        let expected_sync_state = with_safe_head(&state, derived_safe_head);
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_params("eth_getBlockByNumber", serde_json::json!(["0xa", true]), block);
        for _ in 0..forkchoice_updates {
            l2.expect_forkchoice_updated(
                expected_sync_state.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        }
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            ConsolidateInput::Attributes(Box::new(attributes)),
            Arc::new(NoopBlockSink),
        );

        task.execute(&mut state).await.unwrap();

        assert_eq!(state.sync_state, expected_sync_state);
        l1.assert_finished();
        l2.assert_finished();
    }

    /// A consolidated derived block reaches the block sink: the next attributes built are its
    /// child, and ask for its system config.
    #[tokio::test]
    async fn consolidated_blocks_are_handed_to_the_block_sink() {
        let cfg = Arc::new(RollupConfig::default());
        let attributes = derived_attributes(true);
        let block = unsafe_block_matching(&attributes);
        let consolidated = block_info_of(&cfg, &block);
        let mut state = engine_state_with_safe_head(attributes.parent);
        let expected_sync_state = with_safe_head(&state, consolidated);
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_params("eth_getBlockByNumber", serde_json::json!(["0xa", true]), block);
        l2.expect_forkchoice_updated(
            expected_sync_state.create_forkchoice_state(),
            PayloadStatusEnum::Valid,
        );
        let sink = Arc::new(RecordingSink::default());
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            ConsolidateInput::Attributes(Box::new(attributes)),
            sink.clone(),
        );

        task.execute(&mut state).await.unwrap();

        assert_eq!(sink.0.lock().unwrap().as_slice(), &[consolidated.block_info.hash]);
        l1.assert_finished();
        l2.assert_finished();
    }

    /// The denial cases: attributes with a user transaction on block 9, the engine at block 20.
    mod denied {
        use super::*;
        use crate::{
            DeniedBlocks, EngineClient, EngineSyncStateUpdate, EngineTaskErrorSeverity,
            ReplaceDeniedError, test_utils::TestEngineStateBuilder,
        };
        use alloy_consensus::{Block, Signed, TxEip1559};
        use alloy_primitives::Signature;
        use alloy_rpc_types_engine::{
            ExecutionPayloadEnvelopeV2, ExecutionPayloadFieldV2, ExecutionPayloadV1,
            ForkchoiceUpdated, PayloadId, PayloadStatus,
        };
        use op_alloy_consensus::{OpBlock, OpTxEnvelope};
        use op_alloy_rpc_types_engine::OpExecutionPayloadEnvelope;

        fn user_transaction() -> OpTxEnvelope {
            let tx = TxEip1559 { chain_id: 10, nonce: 1, gas_limit: 21_000, ..Default::default() };
            OpTxEnvelope::Eip1559(Signed::new_unhashed(tx, Signature::test_signature()))
        }

        /// Derived attributes on block 9 with the L1 info deposit and a user transaction.
        fn attributes() -> OpAttributesWithParent {
            TestAttributesBuilder::new()
                .with_parent(test_block_info(9))
                .with_transactions(vec![
                    l1_info_deposit().encoded_2718().into(),
                    user_transaction().encoded_2718().into(),
                ])
                .build()
        }

        /// The block `attributes` produce, which a verifier denies.
        fn denied_block(attributes: &OpAttributesWithParent) -> RpcBlock<Transaction> {
            let mut block = unsafe_block_matching(attributes);
            let BlockTransactions::Full(transactions) = &mut block.transactions else {
                unreachable!()
            };
            transactions.push(Transaction::from_transaction(
                Recovered::new_unchecked(user_transaction(), Address::ZERO),
                Default::default(),
            ));
            block
        }

        fn id(block: &RpcBlock<Transaction>) -> BlockNumHash {
            BlockNumHash { number: block.header.number, hash: block.header.hash }
        }

        /// The engine at block 20, with `attributes`' parent as its local-safe head.
        fn state(attributes: &OpAttributesWithParent) -> EngineState {
            TestEngineStateBuilder::new()
                .with_unsafe_head(test_block_info(20))
                .with_safe_head(attributes.parent)
                .with_finalized_head(test_block_info(5))
                .build()
        }

        fn denied(blocks: Vec<BlockNumHash>) -> DeniedBlocks {
            DeniedBlocks::applied(blocks)
        }

        fn task(
            client: EngineClient,
            cfg: Arc<RollupConfig>,
            attributes: &OpAttributesWithParent,
            denied: DeniedBlocks,
        ) -> ConsolidateTask {
            ConsolidateTask::new(
                Arc::new(client),
                cfg,
                ConsolidateInput::Attributes(Box::new(attributes.clone())),
                Arc::new(NoopBlockSink),
            )
            .with_denied_blocks(denied)
        }

        /// An empty pre-Canyon payload at block 10 whose advertised hash survives decoding, and the
        /// config pinning genesis to it so it needs no L1 info deposit.
        fn payload_at_10(
            parent: BlockNumHash,
        ) -> (ExecutionPayloadEnvelopeV2, OpBlock, Arc<RollupConfig>) {
            let mut block = Block::<OpTxEnvelope>::default();
            block.header.number = 10;
            block.header.parent_hash = parent.hash;
            // V1 round trips restore Some(0); keep the advertised and decoded hashes identical.
            block.header.base_fee_per_gas = Some(0);
            let payload = ExecutionPayloadV1::from_block_slow(&block);
            let decoded: OpBlock =
                OpExecutionPayloadEnvelope::V1(payload.clone()).try_into_block().unwrap();
            let mut cfg = RollupConfig::default();
            cfg.genesis.l2 = BlockNumHash { number: 10, hash: decoded.header.hash_slow() };
            let envelope = ExecutionPayloadEnvelopeV2 {
                execution_payload: ExecutionPayloadFieldV2::V1(payload),
                block_value: Default::default(),
            };
            (envelope, decoded, Arc::new(cfg))
        }

        fn forkchoice_with_payload_id() -> ForkchoiceUpdated {
            ForkchoiceUpdated {
                payload_status: PayloadStatus::from_status(PayloadStatusEnum::Valid),
                payload_id: Some(PayloadId::new([1; 8])),
            }
        }

        /// A denied block the engine has is not adopted: the deposits-only block is built on its
        /// parent, made the head once validated, and read back, and the channel is flushed.
        #[tokio::test]
        async fn denied_block_is_replaced_with_the_deposits_only_block() {
            let attributes = attributes();
            let denied_block = denied_block(&attributes);
            let (payload, replacement, cfg) = payload_at_10(attributes.parent.block_info.id());
            let replacement_info =
                L2BlockInfo::from_block_and_genesis(&replacement, &cfg.genesis).unwrap();
            let mut state = state(&attributes);
            let build_forkchoice = state
                .sync_state
                .apply_update(EngineSyncStateUpdate {
                    unsafe_head: Some(attributes.parent),
                    ..Default::default()
                })
                .create_forkchoice_state();
            let head_forkchoice = state
                .sync_state
                .apply_update(EngineSyncStateUpdate {
                    unsafe_head: Some(replacement_info),
                    local_safe_head: Some(replacement_info),
                    ..Default::default()
                })
                .create_forkchoice_state();
            let (client, l1, l2) = test_engine_client(cfg.clone());
            for _ in 0..2 {
                l2.expect_block_by_number(10, Some(denied_block.clone()));
            }
            l2.expect_params(
                "engine_forkchoiceUpdatedV2",
                serde_json::json!([build_forkchoice, attributes.as_deposits_only().attributes]),
                forkchoice_with_payload_id(),
            );
            l2.expect("engine_getPayloadV2", payload);
            l2.expect("engine_newPayloadV2", PayloadStatus::from_status(PayloadStatusEnum::Valid));
            l2.expect_forkchoice_updated(head_forkchoice, PayloadStatusEnum::Valid);
            l2.expect_block_header_by_number(
                10,
                Some(crate::test_utils::test_rpc_block(&replacement)),
            );
            let task = task(client, cfg, &attributes, denied(vec![id(&denied_block)]));

            let err = task.execute(&mut state).await.unwrap_err();

            assert!(
                matches!(
                    err,
                    ConsolidateTaskError::Denied(ReplaceDeniedError::Replaced { denied, replacement })
                        if denied == id(&denied_block) && replacement == replacement_info.block_info.id()
                ),
                "{err:?}"
            );
            assert_eq!(err.severity(), EngineTaskErrorSeverity::Flush);
            assert_eq!(state.sync_state.unsafe_head(), replacement_info);
            assert_eq!(state.sync_state.local_safe_head(), replacement_info);
            l1.assert_finished();
            l2.assert_finished();
        }

        /// A replacement the engine does not validate is never made the head.
        #[tokio::test]
        async fn unvalidated_replacement_does_not_become_the_head() {
            let attributes = attributes();
            let denied_block = denied_block(&attributes);
            let (payload, _, cfg) = payload_at_10(attributes.parent.block_info.id());
            let mut state = state(&attributes);
            let state_before = state;
            let (client, l1, l2) = test_engine_client(cfg.clone());
            for _ in 0..2 {
                l2.expect_block_by_number(10, Some(denied_block.clone()));
            }
            l2.expect("engine_forkchoiceUpdatedV2", forkchoice_with_payload_id());
            l2.expect("engine_getPayloadV2", payload);
            l2.expect(
                "engine_newPayloadV2",
                PayloadStatus::from_status(PayloadStatusEnum::Syncing),
            );
            let task = task(client, cfg, &attributes, denied(vec![id(&denied_block)]));

            let err = task.execute(&mut state).await.unwrap_err();

            assert!(
                matches!(err, ConsolidateTaskError::Denied(ReplaceDeniedError::NotValidated(_))),
                "{err:?}"
            );
            assert_eq!(err.severity(), EngineTaskErrorSeverity::Temporary);
            assert_eq!(state, state_before);
            l1.assert_finished();
            l2.assert_finished();
        }

        /// Re-deriving a replaced block, as after a restart, finds the deposits-only block where
        /// the attributes produce a denied one: it is adopted as local-safe without a reorg, and
        /// the channel is flushed.
        #[tokio::test]
        async fn rederived_denied_block_adopts_the_existing_replacement() {
            let attributes = attributes();
            let replacement = unsafe_block_matching(&attributes.as_deposits_only());
            let (rebuilt_denied, rebuilt_block, _) =
                payload_at_10(attributes.parent.block_info.id());
            let rebuilt_denied_id =
                BlockNumHash { number: 10, hash: rebuilt_block.header.hash_slow() };
            let cfg = Arc::new(RollupConfig::default());
            let replacement_info = block_info_of(&cfg, &replacement);
            let mut state = state(&attributes);
            let unsafe_head = state.sync_state.unsafe_head();
            let expected = state.sync_state.apply_update(EngineSyncStateUpdate {
                local_safe_head: Some(replacement_info),
                ..Default::default()
            });
            let (client, l1, l2) = test_engine_client(cfg.clone());
            l2.expect_block_by_number(10, Some(replacement.clone()));
            l2.expect_params(
                "engine_forkchoiceUpdatedV2",
                serde_json::json!([
                    state
                        .sync_state
                        .apply_update(EngineSyncStateUpdate {
                            unsafe_head: Some(attributes.parent),
                            ..Default::default()
                        })
                        .create_forkchoice_state(),
                    attributes.attributes
                ]),
                forkchoice_with_payload_id(),
            );
            l2.expect("engine_getPayloadV2", rebuilt_denied);
            l2.expect_block_by_number(10, Some(replacement.clone()));
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
            let task = task(client, cfg, &attributes, denied(vec![rebuilt_denied_id]));

            let err = task.execute(&mut state).await.unwrap_err();

            assert!(
                matches!(
                    err,
                    ConsolidateTaskError::Denied(ReplaceDeniedError::Replaced { replacement, .. })
                        if replacement == replacement_info.block_info.id()
                ),
                "{err:?}"
            );
            assert_eq!(state.sync_state, expected);
            assert_eq!(state.sync_state.unsafe_head(), unsafe_head, "no reorg");
            l1.assert_finished();
            l2.assert_finished();
        }

        /// Until the verifier's denied blocks are known, no derived block is adopted.
        #[tokio::test]
        async fn unknown_denied_blocks_hold_derived_attributes() {
            let attributes = attributes();
            let cfg = Arc::new(RollupConfig::default());
            let mut state = state(&attributes);
            let state_before = state;
            let (client, l1, l2) = test_engine_client(cfg.clone());
            l2.expect_block_by_number(10, Some(denied_block(&attributes)));
            let task = task(client, cfg, &attributes, DeniedBlocks::from_verifier(0).1);

            let err = task.execute(&mut state).await.unwrap_err();

            assert!(
                matches!(err, ConsolidateTaskError::Denied(ReplaceDeniedError::Unknown(_))),
                "{err:?}"
            );
            assert_eq!(err.severity(), EngineTaskErrorSeverity::AwaitDenials);
            assert_eq!(state, state_before);
            l1.assert_finished();
            l2.assert_finished();
        }

        /// Attributes that do not build on the local-safe head were derived before it moved, and
        /// are skipped without touching the engine.
        #[tokio::test]
        async fn attributes_off_the_local_safe_head_are_skipped() {
            let attributes = attributes();
            let cfg = Arc::new(RollupConfig::default());
            let mut state = TestEngineStateBuilder::new()
                .with_unsafe_head(test_block_info(20))
                .with_safe_head(test_block_info(8))
                .with_finalized_head(test_block_info(5))
                .build();
            let state_before = state;
            let (client, l1, l2) = test_engine_client(cfg.clone());
            let task = task(client, cfg, &attributes, DeniedBlocks::none());

            let err = task.execute(&mut state).await.unwrap_err();

            assert!(matches!(err, ConsolidateTaskError::StaleAttributes { .. }), "{err:?}");
            assert_eq!(err.severity(), EngineTaskErrorSeverity::Skip);
            assert_eq!(state, state_before);
            l1.assert_finished();
            l2.assert_finished();
        }
    }
}

//! Consolidation onto the safe heads a source reports, in Light CL mode (`--l2-follow-source`).
//!
//! | Letter | Meaning |
//! |---|---|
//! | `U`, `LS`, `CS`, `F` | the follower's unsafe, local-safe, cross-safe and finalized heads |
//! | `LS'`, `CS'` | the source's local-safe and cross-safe heads ([`SourceSafeHeads`]) |
//! | `E` | the execution layer accepted the heads kona last sent it |
//!
//! kona sends `U`, `CS` and `F` to the execution layer together, as one update. If the execution
//! layer has `U`, it checks that `CS` and `F` are on `U`'s chain, and accepts or refuses the
//! update. If it doesn't have `U` yet, it answers that it is syncing, and checks nothing. Once it
//! has synced, it moves its head to `U`, but discards a `CS` or `F` that isn't on `U`'s chain,
//! without telling kona. kona only finds out when it sends the same heads again, and the execution
//! layer refuses them. kona sends its heads for every sync status from the source, even when
//! nothing changed, except when the source is behind and no label changes.
//!
//! `CS` is [`safe_head`](crate::EngineSyncState::safe_head). The follower's chain is `U` and its
//! ancestors. To compare a source head with it, kona needs the follower's block at that height, but
//! it holds only its labels. Of those, only `U` and `F` are sure to be on the follower's chain: `U`
//! is its head, and `F` can't change. `LS` and `CS` can sit on a fork the chain has left. At any
//! other height kona asks the execution layer, but only while `E` holds and at or below `U`:
//! otherwise the execution layer's chain may predate a sync.
//!
//! Before the task runs, the derivation actor has checked the source's status: `CS'` is at or
//! below `LS'`, and `LS'` itself at the same height. The source's finalized head is at or below
//! `CS'` and not behind `F`. The L1 blocks the source's heads were built on, and the one its
//! derivation has reached, are on the follower's own L1 chain, so both worked from the same L1.
//!
//! The follower's labels are in order, `F ≤ CS ≤ LS ≤ U`, unless gossip brings blocks the sequencer
//! rebuilt below the safe labels. It does that only when the batches behind them are gone, after an
//! L1 reorg or when interop replaces a block, and the source soon reports the same change. Until
//! then, kona compares `LS'` with `U` only, ignoring `LS`, and takes `CS'` when keeping `CS` would
//! leave it above the new `LS`, even though `CS'` is lower then.
//!
//! Where kona can't tell whether the two chains agree, it may send a `CS` that isn't an ancestor of
//! `U`. The execution layer doesn't reorg to it, since only `U` decides its chain, but refuses the
//! update, if need be only after syncing, as above. kona then resets its engine: it rebuilds its
//! labels from the execution layer's chain, keeping `F`, taking `U` from the execution layer's
//! head, and setting `LS` and `CS` to the highest block whose L1 origin is more than a sequencing
//! window older than `U`'s, or `F`.
//!
//! Apart from a reset, `LS` and `CS` are heads the source reported earlier. The reset's block sits
//! below what a caught-up source reports, so the next sync status moves both labels up.
//!
//! The diagrams have one column per height. Both chains share `F`, and the same column on both is
//! the same block until the source's chain leaves with `\`. `·` marks blocks the follower can't
//! see. A scenario with variants has a row for the source in each, with the variant on the right.
//!
//! Several rows end in a **reorg**: the source's chain left the follower's, after an L1 reorg on
//! the source, interop replacing a block with a deposits-only one, or the sequencer rebuilding
//! blocks that the source derived differently. A reorg moves `U` and `LS` to `LS'`, and `CS` to
//! `CS'` even when lower, since the old `CS` may be on the abandoned chain. Blocks above `LS'` are
//! dropped, and gossip or execution-layer sync brings the tip back.
//!
//! ## 1. The source is at or ahead of `U`
//!
//! Gossip lags or is down, or the follower just started.
//!
//! ```text
//! height    5    12   14   15   18   20   21   25
//! follower ─F────CS───o────LS───o────U
//! source   ─F────o────CS'──o────o────LS'              LS' is U
//! source   ─F────o────CS'──o────o────o────LS'         LS' right after U
//! source   ─F·········CS'······················LS'    LS' further up
//! source   ─F────o────CS'──o────o
//!                                \
//!                                 ───LS'              another block at U
//! ```
//!
//! An `LS'` whose parent is `U` extends the follower's chain. Further up, kona can't see the blocks
//! in between, or whether they build on the follower's chain.
//!
//! | Row | kona finds | The labels become |
//! |---|---|---|
//! | 1a | `LS'` is `U` | `U = LS = LS'`; `CS = CS'` if higher |
//! | 1b | `LS'`'s parent is `U` | same as above |
//! | 1c | another block at `U`'s height | reorg |
//! | 1d | right after `U`'s height, with another parent | reorg |
//! | 1e | further up | `U = LS = LS'`; `CS = CS'` if higher |
//!
//! In 1e, `LS'` becomes the execution layer's sync target. If the source's chain doesn't contain
//! `CS`, the execution layer refuses it once it has synced `LS'`, and kona resets.
//!
//! ## 2. Gossip is ahead of the source: `LS ≤ LS' < U`
//!
//! The normal case: the sequencer gossips blocks before it batches them. While the follower's
//! execution layer is still syncing to `U`, it can't show the follower's block at `LS'`'s height.
//!
//! ```text
//! height    5    12   14   15   18   20
//! follower ─F────CS───o────LS───o────U
//! source   ─F────o────CS'──o────LS'         same chain
//! source   ─F────o
//!                 \
//!                  ───CS'──o────LS'         forked
//! ```
//!
//! | Row | kona finds at `LS'`'s height in the execution layer | The labels become |
//! |---|---|---|
//! | 2a | `LS'` | `U` kept; `LS = LS'`; `CS = CS'` if higher |
//! | 2b | no block yet | same as above |
//! | 2c | another block, without `E` | same as above |
//! | 2d | another block, while `E` holds | reorg |
//!
//! In 2c, another block doesn't show that the chains differ: it may be from the chain the
//! execution layer had before its sync. In 2b and 2c, `CS'` may not be on the follower's chain
//! either. The execution layer then refuses it once it has `U`, and kona resets.
//!
//! ## 3. The source is behind: `LS' < LS`
//!
//! It restarted, or a load balancer switched to a lagging backend.
//!
//! ```text
//! height    5    8    10   12   15   20
//! follower ─F────o────o────CS───LS───U
//! source   ─F────CS'──LS'                   same chain
//! source   ─F────o
//!                 \
//!                  ───CS'──LS'              forked
//! ```
//!
//! | Row | kona finds at `LS'`'s height in the execution layer | The labels become |
//! |---|---|---|
//! | 3a | `LS'`, while `E` holds | `U`, `LS` kept; `CS = CS'` if higher |
//! | 3b | no block, while `E` holds | same as above |
//! | 3c | nothing: without `E`, kona doesn't ask | same as above |
//! | 3d | another block, while `E` holds | reorg |
//!
//! In 3b, the block is missing because the execution layer crashed before saving it. In 3b and
//! 3c, `CS'` may not be on the follower's chain either. The execution layer then refuses it once
//! it has `U`, and kona resets. When no label changes, kona sends nothing.
//!
//! ## Defensive check
//!
//! Both source heads are normally at or above `F`, which the derivation actor checks. One check
//! only matters when that has already gone wrong:
//!
//! - **D1.** A source head is below `F`, or another block at `F`'s height, because `F` moved after
//!   the actor's check, or the source is faulty. kona then ignores that sync status before asking
//!   the execution layer anything: the task is skipped, no label changes, and the next poll brings
//!   a new one. Every scenario can then rely on `F ≤ CS' ≤ LS'`.

use super::ConsolidateTask;
use crate::{
    ConsolidateTaskError, EngineState, SourceSafeHeads, state::EngineSyncStateUpdate,
    task_queue::synchronize_unconditionally,
};
use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use kona_protocol::L2BlockInfo;

impl ConsolidateTask {
    /// Follows safe heads a source reports. They are injected by the derivation actor while it
    /// follows the source, and are not coordinated with the engine actor's heads. Where `LS'` sits
    /// picks the scenario of the module docs, by block numbers alone: whether the blocks are on the
    /// follower's chain is for the scenario to find out.
    pub(super) async fn execute_followed(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
    ) -> Result<(), ConsolidateTaskError> {
        // D1: a source head below `F`, or another block at its height, skips this sync status.
        state.sync_state.ensure_respects_finality(source.local_safe_head().block_info.id())?;
        state.sync_state.ensure_respects_finality(source.cross_safe_head().block_info.id())?;
        let engine = &state.sync_state;
        // Labels with the unsafe head below the safe labels take the paths below, which move them
        // back into order; ignoring a lagging source would keep them broken until a finalization
        // above the unsafe head fails.
        let are_engine_labels_in_order = engine.unsafe_head().block_info.number >=
            engine.local_safe_head().block_info.number &&
            engine.unsafe_head().block_info.number >= engine.safe_head().block_info.number;
        if are_engine_labels_in_order &&
            source.local_safe_head().block_info.number <
                engine.local_safe_head().block_info.number
        {
            self.source_behind(state, source).await
        } else if source.local_safe_head().block_info.number <
            engine.unsafe_head().block_info.number
        {
            self.gossip_ahead(state, source).await
        } else {
            self.source_ahead(state, source).await
        }
    }

    /// Scenario 1, the source is at or ahead of `U`: moves the engine to source safe heads at or
    /// above the unsafe head. `LS'` extends the engine's chain when it is `U` or `U`'s child.
    /// Another block at `U`'s height, or a parent other than `U` right after it, shows that the
    /// source's chain left the follower's, and reorgs. Further up, `LS'`'s ancestry is unknown, and
    /// kona moves onto it all the same.
    async fn source_ahead(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
    ) -> Result<(), ConsolidateTaskError> {
        let unsafe_head = state.sync_state.unsafe_head().block_info;
        let local_safe = source.local_safe_head().block_info;
        let is_at_unsafe_height = local_safe.number == unsafe_head.number;
        let is_right_after_unsafe_height = local_safe.number == unsafe_head.number + 1;
        if is_at_unsafe_height && local_safe.hash != unsafe_head.hash {
            let divergence = "The source's local-safe head is another block at the unsafe height";
            return self.reorg(state, source, divergence, unsafe_head.id()).await;
        }
        if is_right_after_unsafe_height && local_safe.parent_hash != unsafe_head.hash {
            let divergence = "The source's local-safe head doesn't build on the unsafe head";
            return self.reorg(state, source, divergence, unsafe_head.id()).await;
        }
        let cross_safe_head =
            source.cross_safe_update(&state.sync_state.safe_head(), &source.local_safe_head());
        self.move_unsafe_head_to_source(state, source, cross_safe_head).await
    }

    /// Scenario 2, gossip is ahead of the source: consolidates source safe heads below the unsafe
    /// head against the execution layer's block at the local-safe head's height.
    #[tracing::instrument(
        name = "consolidate",
        target = "engine",
        level = "info",
        skip_all,
        fields(number = source.local_safe_head().block_info.number)
    )]
    async fn gossip_ahead(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
    ) -> Result<(), ConsolidateTaskError> {
        // Fetch the unsafe L2 block
        let block_num = source.local_safe_head().block_info.number;
        let block = match self.client.l2_block_by_label(block_num.into()).await {
            Ok(Some(block)) => block,
            Ok(None) => return self.move_local_safe_to_source(state, source).await,
            Err(_) => {
                return Err(ConsolidateTaskError::FailedToFetchUnsafeL2Block);
            }
        };
        let block_hash = block.header.hash;

        if block_hash != source.local_safe_head().block_info.hash {
            // A different block from an execution layer that has not applied the engine's
            // forkchoice may be from before its sync, so it does not prove the source diverged.
            if !state.el_applied_last_forkchoice {
                return self.move_local_safe_to_source(state, source).await;
            }
            let divergence =
                "The execution layer has another block at the source's local-safe height";
            let el_block = BlockNumHash { number: block_num, hash: block_hash };
            return self.reorg(state, source, divergence, el_block).await;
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
            // The block matches the source's local-safe head by hash, so the source's info
            // describes it, and the block stays where it is on the engine's chain.
            Err(e) => {
                warn!(target: "engine", ?e, "Failed to construct L2BlockInfo, using the source's local-safe head's");
                source.local_safe_head()
            }
        };

        let cross_safe_head =
            source.cross_safe_update(&state.sync_state.safe_head(), &source.local_safe_head());
        // The next attributes built are this block's child, and ask for its config.
        self.block_sink.block_imported(consensus_block, block_info);

        // A source's safe head can repeat a forkchoice the execution layer answered `SYNCING` or
        // lost, so it is always sent.
        let update = EngineSyncStateUpdate {
            local_safe_head: Some(block_info),
            safe_head: cross_safe_head,
            ..Default::default()
        };
        synchronize_unconditionally(self.client.as_ref(), state, update).await.map_err(|e| {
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

    /// Scenario 3, the source is behind: follows source safe heads below the engine's local-safe
    /// head. Only a different block at that height in a synced execution layer proves divergence
    /// and reorgs; otherwise the cross-safe head may only move the safe label. After an L1 reorg on
    /// the source whose fork point is above its reported head, the labels stay on the abandoned
    /// blocks until it passes that point.
    async fn source_behind(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
    ) -> Result<(), ConsolidateTaskError> {
        let local_safe = source.local_safe_head().block_info;
        let el_hash = self.el_canonical_hash_at(state, local_safe.number).await?;
        if let Some(el_hash) = el_hash &&
            el_hash != local_safe.hash
        {
            let divergence =
                "The execution layer has another block at the source's local-safe height";
            let el_block = BlockNumHash { number: local_safe.number, hash: el_hash };
            return self.reorg(state, source, divergence, el_block).await;
        }
        // `LS` stays, so the safe label is checked against the follower's own local-safe label.
        let cross_safe_head = source
            .cross_safe_update(&state.sync_state.safe_head(), &state.sync_state.local_safe_head());
        let Some(cross_safe_head) = cross_safe_head else {
            debug!(
                target: "engine",
                ?source,
                engine_cross_safe_number = state.sync_state.safe_head().block_info.number,
                "The source is behind, and its cross-safe head isn't above the safe head; no label changes"
            );
            return Ok(());
        };
        self.update_labels(
            state,
            source,
            EngineSyncStateUpdate { safe_head: Some(cross_safe_head), ..Default::default() },
            "Updated safe head from a source behind the local-safe head",
        )
        .await
    }

    /// The reorg of the module docs, onto source safe heads whose chain differs from the engine's:
    /// `U = LS = LS'`, and `CS = CS'` even when lower, since the old `CS` may be on the abandoned
    /// chain. `divergence` says how kona found the chains differ, and `engine_block` is the
    /// follower's block it found differing.
    async fn reorg(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
        divergence: &str,
        engine_block: BlockNumHash,
    ) -> Result<(), ConsolidateTaskError> {
        warn!(
            target: "engine",
            source_local_safe = %source.local_safe_head(),
            source_cross_safe = %source.cross_safe_head(),
            ?engine_block,
            "{divergence}; reorging onto the source's chain"
        );
        self.move_unsafe_head_to_source(state, source, Some(source.cross_safe_head())).await
    }

    /// `U = LS = LS'`, and `CS = cross_safe_head` when it's given.
    async fn move_unsafe_head_to_source(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
        cross_safe_head: Option<L2BlockInfo>,
    ) -> Result<(), ConsolidateTaskError> {
        debug!(
            target: "engine",
            local_safe_l2 = %source.local_safe_head(),
            safe_l2 = %source.cross_safe_head(),
            safe_head = ?cross_safe_head,
            "Apply safe head"
        );

        // We intentionally set the unsafe head to the local-safe head to ensure the engine observes
        // a self-consistent head state. This is required to correctly handle reorgs (where unsafe
        // may be ahead on a non-canonical fork) and to trigger EL sync when the local unsafe head
        // lags behind the safe head.
        self.update_labels(
            state,
            source,
            EngineSyncStateUpdate {
                local_safe_head: Some(source.local_safe_head()),
                safe_head: cross_safe_head,
                unsafe_head: Some(source.local_safe_head()),
                ..Default::default()
            },
            "Updated safe head via follow safe",
        )
        .await
    }

    /// `LS = LS'`, and `CS = CS'` if higher, while `U` stays: the execution layer doesn't show
    /// `LS'` yet, so `U` remains its sync target.
    async fn move_local_safe_to_source(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
    ) -> Result<(), ConsolidateTaskError> {
        warn!(
            target: "engine",
            local_safe_l2 = %source.local_safe_head(),
            unsafe_number = state.sync_state.unsafe_head().block_info.number,
            "Execution layer does not have the source's safe head yet; keeping its sync target"
        );

        let cross_safe_head =
            source.cross_safe_update(&state.sync_state.safe_head(), &source.local_safe_head());
        self.update_labels(
            state,
            source,
            EngineSyncStateUpdate {
                local_safe_head: Some(source.local_safe_head()),
                safe_head: cross_safe_head,
                ..Default::default()
            },
            "Updated safe head while the execution layer syncs",
        )
        .await
    }

    /// Updates kona's labels with `update`, and sends `U`, `CS` and `F` to the execution layer even
    /// when they didn't change: it may have answered `SYNCING` to the same labels before, or lost
    /// them in a restart. `LS` stays with kona.
    async fn update_labels(
        &self,
        state: &mut EngineState,
        source: &SourceSafeHeads,
        update: EngineSyncStateUpdate,
        outcome: &'static str,
    ) -> Result<(), ConsolidateTaskError> {
        synchronize_unconditionally(self.client.as_ref(), state, update).await.map_err(|e| {
            warn!(target: "engine", ?e, ?source, "Applying the source safe heads failed");
            e
        })?;

        info!(
            target: "engine",
            local_safe_hash = %source.local_safe_head().block_info.hash,
            local_safe_number = source.local_safe_head().block_info.number,
            safe_hash = %state.sync_state.safe_head().block_info.hash,
            safe_number = state.sync_state.safe_head().block_info.number,
            "{outcome}"
        );

        Ok(())
    }

    /// The hash of the execution layer's canonical block at `number`, only while that chain is the
    /// engine's: the execution layer applied the engine's last forkchoice, and `number` is at or
    /// below the unsafe head. Otherwise its canonical blocks may predate a sync, or sit above a
    /// rewound unsafe head, and prove nothing, so `None` without a lookup.
    async fn el_canonical_hash_at(
        &self,
        state: &EngineState,
        number: u64,
    ) -> Result<Option<B256>, ConsolidateTaskError> {
        let is_el_canonical_chain_current = state.el_applied_last_forkchoice &&
            number <= state.sync_state.unsafe_head().block_info.number;
        if is_el_canonical_chain_current { self.el_block_hash(number).await } else { Ok(None) }
    }

    /// The hash of the execution layer's canonical block at `number`, or `None` when it has none
    /// there. Only the hash is needed, so the block is fetched without its transactions.
    async fn el_block_hash(&self, number: u64) -> Result<Option<B256>, ConsolidateTaskError> {
        debug!(target: "engine", number, "Looking up the execution layer's block hash");
        let block = self.client.get_l2_block(number.into()).await.map_err(|err| {
            warn!(target: "engine", ?err, number, "Failed to look up the execution layer's block");
            ConsolidateTaskError::FailedToFetchSourceSafeBlock(number)
        })?;
        let el_hash = block.map(|block| block.header.hash);
        debug!(target: "engine", number, ?el_hash, "Looked up the execution layer's block hash");
        Ok(el_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EngineSyncState, EngineTaskError, EngineTaskErrorSeverity, ExecutableEngineTask,
        NoopBlockSink,
        task_queue::tasks::consolidate::test_helpers::{
            RecordingSink, block_info_of, engine_state_with_safe_head, genesis_pinned_block,
            with_safe_head,
        },
        test_utils::{
            RpcMock, TestEngineStateBuilder, source_safe_heads, test_block_info, test_engine_client,
        },
    };

    use alloy_rpc_types_engine::PayloadStatusEnum;
    use alloy_rpc_types_eth::{Block as RpcBlock, BlockTransactions, Header as RpcHeader};
    use kona_genesis::{ChainGenesis, RollupConfig};
    use kona_protocol::{BlockInfo, L2BlockInfo};
    use op_alloy_rpc_types::Transaction;
    use std::sync::Arc;

    /// What the execution layer answers for the block at the source's safe head's height.
    fn el_block(el_has_block: bool, block: RpcBlock<Transaction>) -> Option<RpcBlock<Transaction>> {
        el_has_block.then_some(block)
    }

    /// The safe head before consolidation: either already the source's target, as a `SYNCING`
    /// answer or an earlier poll leaves it, or an older block.
    fn initial_safe_head(starts_at_target: bool, target: L2BlockInfo) -> L2BlockInfo {
        if starts_at_target { target } else { test_block_info(5) }
    }

    /// Scenarios 2a and 2b (`*_missing_from_syncing_el`, answering `SYNCING`), before interop:
    /// `F = 5`, `U = 20`, `CS' = LS' = 10`, and `CS = LS` is 10 (`repeated_target*`) or 5
    /// (`new_target*`). `CS = LS = 10`, and the heads are sent even when unchanged. Only a block
    /// the execution layer has reaches the block sink.
    #[rstest::rstest]
    #[case::new_target(true, false, PayloadStatusEnum::Valid)]
    #[case::repeated_target(true, true, PayloadStatusEnum::Valid)]
    #[case::new_target_missing_from_syncing_el(false, false, PayloadStatusEnum::Syncing)]
    #[case::repeated_target_missing_from_syncing_el(false, true, PayloadStatusEnum::Syncing)]
    #[tokio::test]
    async fn source_safe_head_below_unsafe_head_is_always_sent(
        #[case] el_has_block: bool,
        #[case] starts_at_target: bool,
        #[case] reply: PayloadStatusEnum,
    ) {
        let (block, cfg) = genesis_pinned_block(10);
        let source_safe_head = block_info_of(&cfg, &block);
        let mut state =
            engine_state_with_safe_head(initial_safe_head(starts_at_target, source_safe_head));
        let expected_sync_state = with_safe_head(&state, source_safe_head);
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_params(
            "eth_getBlockByNumber",
            serde_json::json!(["0xa", true]),
            el_block(el_has_block, block),
        );
        l2.expect_forkchoice_updated(expected_sync_state.create_forkchoice_state(), reply);
        let sink = Arc::new(RecordingSink::default());
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            source_safe_heads(source_safe_head, source_safe_head),
            sink.clone(),
        );

        task.execute(&mut state).await.unwrap();

        assert_eq!(state.sync_state, expected_sync_state);
        assert_eq!(sink.0.lock().unwrap().len(), usize::from(el_has_block));
        l1.assert_finished();
        l2.assert_finished();
    }

    /// D1: `F = 5` and `U = 20`, with `LS`, `CS`, `LS'` and `CS'` as in each case. A source head
    /// below `F`, or another chain's block at `F`'s height, makes kona ignore the sync status
    /// before asking the execution layer: the task is skipped, and no label changes.
    #[rstest::rstest]
    #[case::local_safe_below_finalized((12, 12), engine_chain_block(4), engine_chain_block(4))]
    #[case::local_safe_conflicting_with_finalized((12, 12), other_chain_block(5), other_chain_block(5))]
    #[case::scenario_2a_cross_safe_below_finalized((9, 7), engine_chain_block(10), engine_chain_block(4))]
    #[case::scenario_2a_cross_safe_conflicting_with_finalized(
        (9, 7),
        engine_chain_block(10),
        other_chain_block(5)
    )]
    #[case::scenario_3a_cross_safe_conflicting_with_finalized(
        (12, 12),
        engine_chain_block(10),
        other_chain_block(5)
    )]
    #[case::scenario_1c_cross_safe_below_finalized((15, 15), other_chain_block(20), other_chain_block(4))]
    #[case::scenario_1c_cross_safe_conflicting_with_finalized(
        (15, 15),
        other_chain_block(20),
        other_chain_block(5)
    )]
    #[tokio::test]
    async fn source_heads_breaking_finality_are_skipped(
        #[case] (local_safe, safe): (u64, u64),
        #[case] source_local_safe: L2BlockInfo,
        #[case] source_cross_safe: L2BlockInfo,
    ) {
        let mut state = engine_state_with_safe_labels(local_safe, safe);
        let state_before = state;

        let err = run_followed(&mut state, source_local_safe, source_cross_safe, |_| {})
            .await
            .unwrap_err();

        assert!(matches!(err, ConsolidateTaskError::BreaksFinality(_)), "got {err:?}");
        assert_eq!(err.severity(), EngineTaskErrorSeverity::Skip);
        assert_eq!(state, state_before);
    }

    /// A block at `number` on the chain identified by `chain`, and its info. Blocks on different
    /// chains at the same height have different hashes.
    fn chain_block(number: u64, chain: u64) -> (RpcBlock<Transaction>, L2BlockInfo) {
        let header = RpcHeader::new(alloy_consensus::Header {
            number,
            timestamp: chain,
            ..Default::default()
        });
        let info = L2BlockInfo {
            block_info: BlockInfo { hash: header.hash, number, ..Default::default() },
            ..Default::default()
        };
        (RpcBlock::new(header, BlockTransactions::Full(vec![])), info)
    }

    /// The engine's chain.
    const ENGINE_CHAIN: u64 = 0;

    /// A chain that diverged from the engine's.
    const OTHER_CHAIN: u64 = 1;

    fn engine_chain_block(number: u64) -> L2BlockInfo {
        chain_block(number, ENGINE_CHAIN).1
    }

    fn other_chain_block(number: u64) -> L2BlockInfo {
        chain_block(number, OTHER_CHAIN).1
    }

    /// What the execution layer holds at a height: the engine chain's block, another chain's, or
    /// nothing.
    #[derive(Clone, Copy, Debug)]
    enum ElHas {
        EngineChain,
        Missing,
        OtherChain,
    }

    impl ElHas {
        fn block(self, number: u64) -> Option<RpcBlock<Transaction>> {
            match self {
                Self::EngineChain => Some(chain_block(number, ENGINE_CHAIN).0),
                Self::Missing => None,
                Self::OtherChain => Some(chain_block(number, OTHER_CHAIN).0),
            }
        }
    }

    /// An engine state with the unsafe head at 20 and the finalized head at 5 on the engine's
    /// chain, and its local-safe and safe heads at the given heights, which differ under interop.
    fn engine_state_with_safe_labels(local_safe: u64, safe: u64) -> EngineState {
        TestEngineStateBuilder::new()
            .with_unsafe_head(engine_chain_block(20))
            .with_local_safe_head(engine_chain_block(local_safe))
            .with_safe_head(engine_chain_block(safe))
            .with_finalized_head(engine_chain_block(5))
            .build()
    }

    /// Runs a consolidation of the source's `local_safe` and `cross_safe` heads against an
    /// execution layer that `expect_engine_calls` scripts, and checks every scripted call was made.
    /// Genesis is pinned to the local-safe head, so its empty block decodes without an L1-info
    /// deposit.
    async fn run_followed(
        state: &mut EngineState,
        local_safe: L2BlockInfo,
        cross_safe: L2BlockInfo,
        expect_engine_calls: impl FnOnce(&RpcMock),
    ) -> Result<(), ConsolidateTaskError> {
        let cfg = Arc::new(RollupConfig {
            genesis: ChainGenesis { l2: local_safe.block_info.id(), ..Default::default() },
            ..Default::default()
        });
        let (client, l1, l2) = test_engine_client(cfg.clone());
        expect_engine_calls(&l2);
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            source_safe_heads(local_safe, cross_safe),
            Arc::new(NoopBlockSink),
        );

        let result = task.execute(state).await;

        l1.assert_finished();
        l2.assert_finished();
        result
    }

    /// The labels after the engine moves its local-safe head, and its safe head to `safe`.
    fn labels_after(
        state: &EngineState,
        local_safe: L2BlockInfo,
        safe: L2BlockInfo,
    ) -> EngineSyncState {
        state.sync_state.apply_update(EngineSyncStateUpdate {
            local_safe_head: Some(local_safe),
            safe_head: Some(safe),
            ..Default::default()
        })
    }

    /// The labels after a reorg onto the source's heads.
    fn labels_after_reorg(
        state: &EngineState,
        local_safe: L2BlockInfo,
        cross_safe: L2BlockInfo,
    ) -> EngineSyncState {
        state.sync_state.apply_update(EngineSyncStateUpdate {
            local_safe_head: Some(local_safe),
            safe_head: Some(cross_safe),
            unsafe_head: Some(local_safe),
            ..Default::default()
        })
    }

    /// Scenario 2a: `F = 5`, `CS = 7`, `LS = 9`, `U = 20`, `CS' = 8`, `LS' = 10`. `LS = 10` and
    /// `CS = 8`, without a lookup at `CS'`.
    #[tokio::test]
    async fn advancing_cross_safe_head_moves_the_safe_label() {
        let (local_safe, cross_safe) = (engine_chain_block(10), engine_chain_block(8));
        let mut state = engine_state_with_safe_labels(9, 7);
        let expected = labels_after(&state, local_safe, cross_safe);

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_block_by_number(10, ElHas::EngineChain.block(10));
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// The safe label's own block is known, so a cross-safe head there needs no lookup.
    fn cross_safe_at_safe_label(l2: &RpcMock) {
        l2.expect_block_by_number(10, ElHas::EngineChain.block(10));
    }

    /// A cross-safe head behind the safe label can neither advance nor replace it, so it is not
    /// looked up.
    fn cross_safe_behind_safe_label(l2: &RpcMock) {
        l2.expect_block_by_number(10, ElHas::EngineChain.block(10));
    }

    /// The execution layer still syncs toward the local-safe head, so the cross-safe head is not
    /// looked up.
    fn el_syncing_cross_safe_behind_safe_label(l2: &RpcMock) {
        l2.expect_block_by_number(10, ElHas::Missing.block(10));
    }

    /// Scenarios 2a and 2b: `F = 5`, `CS = 7`, `LS = 9`, `U = 20`, `LS' = 10`. `LS = 10`, and `CS`
    /// stays 7 without a lookup at `CS'` when `CS'` is 7 (`at_safe_label`) or 6
    /// (`behind_safe_label`, and `el_syncing_behind_safe_label` in 2b).
    #[rstest::rstest]
    #[case::at_safe_label(7, cross_safe_at_safe_label)]
    #[case::behind_safe_label(6, cross_safe_behind_safe_label)]
    #[case::el_syncing_behind_safe_label(6, el_syncing_cross_safe_behind_safe_label)]
    #[tokio::test]
    async fn cross_safe_head_not_advancing_keeps_the_safe_label(
        #[case] cross_safe_number: u64,
        #[case] expect_lookups: fn(&RpcMock),
    ) {
        let local_safe = engine_chain_block(10);
        let mut state = engine_state_with_safe_labels(9, 7);
        let expected = labels_after(&state, local_safe, state.sync_state.safe_head());

        run_followed(&mut state, local_safe, engine_chain_block(cross_safe_number), |l2| {
            expect_lookups(l2);
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// The execution layer has the lagging local-safe head at 10.
    fn el_has_local_safe_10(l2: &RpcMock) {
        l2.expect_block_header_by_number(10, ElHas::EngineChain.block(10));
    }

    /// The execution layer lacks the lagging local-safe head at 10, so the cross-safe head is not
    /// looked up.
    fn el_missing_local_safe_10(l2: &RpcMock) {
        l2.expect_block_header_by_number(10, ElHas::Missing.block(10));
    }

    /// Scenarios 3a (`el_has_local_safe`) and 3b (`el_missing_local_safe`): `F = 5`, `CS = 8`,
    /// `LS = 12`, `U = 20`, `CS' = 9`, `LS' = 10`. `U` and `LS` stay, and `CS = 9`, without a
    /// lookup at `CS'`.
    #[rstest::rstest]
    #[case::el_has_local_safe(el_has_local_safe_10)]
    #[case::el_missing_local_safe(el_missing_local_safe_10)]
    #[tokio::test]
    async fn source_behind_moves_only_an_advancing_safe_label(
        #[case] expect_lookups: fn(&RpcMock),
    ) {
        let (local_safe, cross_safe) = (engine_chain_block(10), engine_chain_block(9));
        let mut state = engine_state_with_safe_labels(12, 8);
        let expected = state.sync_state.apply_update(EngineSyncStateUpdate {
            safe_head: Some(cross_safe),
            ..Default::default()
        });

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            expect_lookups(l2);
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// Scenarios 3a (`el_has_block`, `at_finalized_head`) and 3b (`el_missing_block`), before
    /// interop: `F = 5`, `CS = LS = 12`, `U = 20`, and `CS' = LS'` at 10, or at `F`. No label
    /// changes, and nothing is sent.
    #[rstest::rstest]
    #[case::el_has_block(10, ElHas::EngineChain)]
    #[case::el_missing_block(10, ElHas::Missing)]
    #[case::at_finalized_head(5, ElHas::EngineChain)]
    #[tokio::test]
    async fn source_behind_before_interop_changes_nothing(
        #[case] source_number: u64,
        #[case] el_at_local_safe: ElHas,
    ) {
        let source_head = engine_chain_block(source_number);
        let mut state = engine_state_with_safe_labels(12, 12);
        let state_before = state;

        run_followed(&mut state, source_head, source_head, |l2| {
            l2.expect_block_header_by_number(source_number, el_at_local_safe.block(source_number));
        })
        .await
        .unwrap();

        assert_eq!(state, state_before);
    }

    /// Scenario 3a: `F = 5`, `CS = LS = 12`, `U = 20`, `CS' = 7`, `LS' = 10`. No label changes,
    /// nothing is sent, and `CS'` isn't looked up.
    #[tokio::test]
    async fn source_behind_with_cross_safe_head_behind_the_safe_label_changes_nothing() {
        let mut state = engine_state_with_safe_labels(12, 12);
        let state_before = state;

        run_followed(&mut state, engine_chain_block(10), engine_chain_block(7), |l2| {
            l2.expect_block_header_by_number(10, ElHas::EngineChain.block(10));
        })
        .await
        .unwrap();

        assert_eq!(state, state_before);
    }

    /// Scenario 3b: `F = 5`, `CS = LS = 12`, `U = 20`, and `CS' = 8`, `LS' = 10` on another chain,
    /// which kona can't see. No label changes.
    #[tokio::test]
    async fn source_behind_missing_from_the_el_never_reorgs() {
        let mut state = engine_state_with_safe_labels(12, 12);
        let state_before = state;

        run_followed(&mut state, other_chain_block(10), other_chain_block(8), |l2| {
            l2.expect_block_header_by_number(10, ElHas::Missing.block(10));
        })
        .await
        .unwrap();

        assert_eq!(state, state_before);
    }

    /// Scenario 3c: `F = 5`, `CS = LS = 12`, `U = 20`, and `CS' = 8`, `LS' = 10` on another chain.
    /// kona doesn't ask the execution layer, and no label changes.
    #[tokio::test]
    async fn source_behind_is_not_judged_against_a_syncing_el() {
        let mut state = engine_state_with_safe_labels(12, 12);
        state.el_applied_last_forkchoice = false;
        let state_before = state;

        run_followed(&mut state, other_chain_block(10), other_chain_block(8), |_| {})
            .await
            .unwrap();

        assert_eq!(state, state_before);
    }

    /// Source behind: the execution layer has another block at its local-safe height.
    fn lagging_local_safe_off_the_el_chain(l2: &RpcMock) {
        l2.expect_block_header_by_number(10, ElHas::EngineChain.block(10));
    }

    /// Below the unsafe head: the execution layer has another block at the local-safe height.
    fn local_safe_off_the_el_chain(l2: &RpcMock) {
        l2.expect_block_by_number(18, ElHas::EngineChain.block(18));
    }

    /// At or above the unsafe head: the local-safe head is another block at the unsafe height.
    const fn local_safe_off_the_unsafe_head(_: &RpcMock) {}

    /// A reorg onto `CS' = 8` and an `LS'` on another chain: `F = 5`, `CS = LS = 12`, `U = 20`. `U`
    /// and `LS` move to `LS'`, `CS` to `CS'`, and `F` stays. By case, with `LS'` at:
    ///
    /// - 10 (`lagging_local_safe`): scenario 3d;
    /// - 18 (`local_safe_below_unsafe`): scenario 2d;
    /// - 20 (`local_safe_at_unsafe`): scenario 1c.
    #[rstest::rstest]
    #[case::lagging_local_safe(10, lagging_local_safe_off_the_el_chain)]
    #[case::local_safe_below_unsafe(18, local_safe_off_the_el_chain)]
    #[case::local_safe_at_unsafe(20, local_safe_off_the_unsafe_head)]
    #[tokio::test]
    async fn source_heads_off_the_engine_chain_reorg_the_engine(
        #[case] local_safe_number: u64,
        #[case] expect_lookups: fn(&RpcMock),
    ) {
        let (local_safe, cross_safe) = (other_chain_block(local_safe_number), other_chain_block(8));
        let mut state = engine_state_with_safe_labels(12, 12);
        let finalized_before = state.sync_state.finalized_head();
        let expected = labels_after_reorg(&state, local_safe, cross_safe);

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            expect_lookups(l2);
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
        assert_eq!(state.sync_state.finalized_head(), finalized_before);
    }

    /// Scenarios 1a (`at_unsafe_head`) and 1b (`child_of_unsafe_head`): `F = 5`, `CS = LS = 15`,
    /// `U = 20`, `CS' = 17`, and `LS'` at 20 or 21. `U = LS = LS'` and `CS = 17`, without a lookup
    /// at `CS'`.
    #[rstest::rstest]
    #[case::at_unsafe_head(engine_chain_block(20))]
    #[case::child_of_unsafe_head(child_of_engine_unsafe_head())]
    #[tokio::test]
    async fn source_heads_extending_the_engine_chain_move_an_advancing_safe_label(
        #[case] local_safe: L2BlockInfo,
    ) {
        let cross_safe = engine_chain_block(17);
        let mut state = engine_state_with_safe_labels(15, 15);
        let expected = labels_after_reorg(&state, local_safe, cross_safe);

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// Scenario 1a with a stale `CS`: `F = 5`, `U = 20`, `CS` and `LS` another chain's block at 12,
    /// `CS' = 12`, and `LS'` is `U`. kona doesn't repair a stale `CS` in place: `CS'` isn't higher,
    /// so `CS` stays, without a lookup at `CS'`. The execution layer refuses the update, and the
    /// task fails with `Reset` severity, leaving the labels to the reset. A stale `CS` while `E`
    /// holds means the execution layer's state changed since it accepted kona's last update.
    #[tokio::test]
    async fn stale_safe_label_is_left_to_the_reset() {
        let (local_safe, cross_safe) = (engine_chain_block(20), engine_chain_block(12));
        let mut state = TestEngineStateBuilder::new()
            .with_unsafe_head(engine_chain_block(20))
            .with_local_safe_head(other_chain_block(12))
            .with_safe_head(other_chain_block(12))
            .with_finalized_head(engine_chain_block(5))
            .build();
        let state_before = state;

        let err = run_followed(&mut state, local_safe, cross_safe, expect_invalid_forkchoice_state)
            .await
            .unwrap_err();

        assert_eq!(err.severity(), EngineTaskErrorSeverity::Reset, "got {err:?}");
        assert_eq!(state, state_before);
    }

    /// Scenario 1a, without `E`: `F = 5`, `CS = LS = 15`, `U = 20`, `CS' = 17`, and `LS'` is `U`.
    /// `LS = 20` and `CS = 17`, without a lookup at 17.
    #[tokio::test]
    async fn cross_safe_head_is_not_judged_against_a_syncing_el() {
        let (local_safe, cross_safe) = (engine_chain_block(20), engine_chain_block(17));
        let mut state = TestEngineStateBuilder::new()
            .with_unsafe_head(engine_chain_block(20))
            .with_safe_head(engine_chain_block(15))
            .with_finalized_head(engine_chain_block(5))
            .with_el_sync_finished(false)
            .build();
        let expected = labels_after_reorg(&state, local_safe, cross_safe);

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// The engine chain's block at 21, the child of the engine's unsafe head at 20.
    fn child_of_engine_unsafe_head() -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo {
                parent_hash: engine_chain_block(20).block_info.hash,
                ..engine_chain_block(21).block_info
            },
            ..Default::default()
        }
    }

    /// Scenario 1b: `F = 5`, `CS = LS = 15`, `U = 20`, `CS' = 12`, `LS' = 21`. `U = LS = 21`, and
    /// `CS` stays 15.
    #[tokio::test]
    async fn child_of_the_unsafe_head_keeps_the_safe_label() {
        let local_safe = child_of_engine_unsafe_head();
        let mut state = engine_state_with_safe_labels(15, 15);
        let expected = state.sync_state.apply_update(EngineSyncStateUpdate {
            local_safe_head: Some(local_safe),
            unsafe_head: Some(local_safe),
            ..Default::default()
        });

        run_followed(&mut state, local_safe, engine_chain_block(12), |l2| {
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// The other chain's block at 21: right after `U`'s height, but its parent isn't `U`.
    fn right_after_unsafe_height_with_another_parent() -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo {
                parent_hash: other_chain_block(20).block_info.hash,
                ..other_chain_block(21).block_info
            },
            ..Default::default()
        }
    }

    /// Scenario 1d: `F = 5`, `CS = LS = 15`, `U = 20`, and `CS' = 12` and `LS' = 21` on the
    /// source's chain, where `LS'`'s parent isn't `U`. The source's chain left the follower's at or
    /// below `U`, so kona reorgs: `U = LS = 21` and `CS = 12`, without a lookup at `CS`.
    #[tokio::test]
    async fn source_right_after_the_unsafe_height_with_another_parent_reorgs() {
        let (local_safe, cross_safe) =
            (right_after_unsafe_height_with_another_parent(), other_chain_block(12));
        let mut state = engine_state_with_safe_labels(15, 15);
        let expected = labels_after_reorg(&state, local_safe, cross_safe);

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// Scenario 1a: `F = 5`, `CS = LS = 15`, `U = 20`, `LS'` is `U`, and `CS'` is 15
    /// (`at_safe_label`) or 12 (`behind_safe_label`). `LS = 20`, and `CS` stays 15 without a
    /// lookup.
    #[rstest::rstest]
    #[case::at_safe_label(15, no_lookup)]
    #[case::behind_safe_label(12, no_lookup)]
    #[tokio::test]
    async fn source_heads_at_the_unsafe_head_keep_the_safe_label(
        #[case] cross_safe_number: u64,
        #[case] expect_cross_safe_lookup: fn(&RpcMock),
    ) {
        let local_safe = engine_chain_block(20);
        let mut state = engine_state_with_safe_labels(15, 15);
        let expected = state.sync_state.apply_update(EngineSyncStateUpdate {
            local_safe_head: Some(local_safe),
            unsafe_head: Some(local_safe),
            ..Default::default()
        });

        run_followed(&mut state, local_safe, engine_chain_block(cross_safe_number), |l2| {
            expect_cross_safe_lookup(l2);
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// A cross-safe head at one of the engine's labels is not looked up.
    const fn no_lookup(_: &RpcMock) {}

    fn expect_invalid_forkchoice_state(l2: &RpcMock) {
        l2.expect_error_code(
            "engine_forkchoiceUpdatedV3",
            i64::from(alloy_rpc_types_engine::INVALID_FORK_CHOICE_STATE_ERROR),
        );
    }

    /// The execution layer refusing the update in scenarios 1c (`reorg`) and 1e (`extension`):
    /// `F = 5`, `CS = LS = 15`, `U = 20`, and `CS' = LS'` another chain's block at 20, or 25. The
    /// task fails with `Reset` severity, and no label changes.
    #[rstest::rstest]
    #[case::reorg(other_chain_block(20))]
    #[case::extension(engine_chain_block(25))]
    #[tokio::test]
    async fn rejected_forkchoice_for_source_heads_resets_the_engine(
        #[case] source_head: L2BlockInfo,
    ) {
        let mut state = engine_state_with_safe_labels(15, 15);
        let state_before = state;

        let err =
            run_followed(&mut state, source_head, source_head, expect_invalid_forkchoice_state)
                .await
                .unwrap_err();

        assert_eq!(err.severity(), EngineTaskErrorSeverity::Reset, "got {err:?}");
        assert_eq!(state, state_before);
    }

    /// Scenario 2b: `F = 5`, `CS = LS = 15`, `U = 20`, `LS' = 18`. `LS = 18`, and `CS` stays 15 for
    /// `CS'` another chain's block at 12 (`other_chain_below_safe_label`), or becomes 16
    /// (`advancing`), without a lookup at `CS'`.
    #[rstest::rstest]
    #[case::other_chain_below_safe_label(other_chain_block(12), engine_chain_block(15))]
    #[case::advancing(engine_chain_block(16), engine_chain_block(16))]
    #[tokio::test]
    async fn el_sync_moves_the_safe_label_only_forward_without_lookups(
        #[case] cross_safe: L2BlockInfo,
        #[case] expected_safe: L2BlockInfo,
    ) {
        let local_safe = engine_chain_block(18);
        let mut state = engine_state_with_safe_labels(15, 15);
        let expected = labels_after(&state, local_safe, expected_safe);

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_block_by_number(18, ElHas::Missing.block(18));
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// Scenario 2a: `F = 5`, `CS = LS = 15`, `U = 20`, `LS' = 18`. `LS = 18`, and `CS` stays 15,
    /// without a lookup at `CS'`: for `CS' = CS` (`at_safe_label`), and for `CS'` another block at
    /// 15, which isn't higher (`conflicting_with_safe_label`).
    #[rstest::rstest]
    #[case::at_safe_label(engine_chain_block(15))]
    #[case::conflicting_with_safe_label(other_chain_block(15))]
    #[tokio::test]
    async fn cross_safe_head_off_the_engine_chain_keeps_the_safe_label(
        #[case] cross_safe: L2BlockInfo,
    ) {
        let local_safe = engine_chain_block(18);
        let mut state = engine_state_with_safe_labels(15, 15);
        let expected = labels_after(&state, local_safe, engine_chain_block(15));

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_block_by_number(18, ElHas::EngineChain.block(18));
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// Scenario 2a, with a block whose info kona can't build: `F = 5`, `CS = LS = 15`, `U = 20`,
    /// `CS' = LS' = 18`. kona uses the source's block info, and `CS = LS = 18`.
    #[tokio::test]
    async fn undecodable_source_block_is_consolidated_without_a_reorg() {
        let (block, local_safe) = chain_block(18, ENGINE_CHAIN);
        let cfg = Arc::new(RollupConfig::default());
        let mut state = engine_state_with_safe_labels(15, 15);
        let expected = labels_after(&state, local_safe, local_safe);
        let (client, l1, l2) = test_engine_client(cfg.clone());
        l2.expect_block_by_number(18, Some(block));
        l2.expect_forkchoice_updated(expected.create_forkchoice_state(), PayloadStatusEnum::Valid);
        let task = ConsolidateTask::new(
            Arc::new(client),
            cfg,
            source_safe_heads(local_safe, local_safe),
            Arc::new(NoopBlockSink),
        );

        task.execute(&mut state).await.unwrap();

        assert_eq!(state.sync_state, expected);
        l1.assert_finished();
        l2.assert_finished();
    }

    /// Scenario 2c: `F = 5`, `CS = LS = 15`, `U = 20`, `CS' = 17`, `LS' = 18`. `U` stays, `LS = 18`
    /// and `CS = 17`.
    #[tokio::test]
    async fn source_block_off_a_syncing_el_moves_only_the_safe_labels() {
        let (local_safe, cross_safe) = (engine_chain_block(18), engine_chain_block(17));
        let mut state = engine_state_with_safe_labels(15, 15);
        state.el_applied_last_forkchoice = false;
        let expected = labels_after(&state, local_safe, cross_safe);

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_block_by_number(18, ElHas::OtherChain.block(18));
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Syncing,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
    }

    /// Scenario 1e, with `CS' < CS`: `F = 5`, `CS = LS = 15`, `U = 20`, `CS' = 12`, `LS' = 23`.
    /// `U = LS = 23`, and `CS` stays 15 without a lookup, whether `E` holds (`with_e`) or not
    /// (`without_e`).
    #[rstest::rstest]
    #[case::with_e(true)]
    #[case::without_e(false)]
    #[tokio::test]
    async fn catch_up_above_the_unsafe_head_keeps_the_safe_label(#[case] el_applied: bool) {
        let (local_safe, cross_safe) = (engine_chain_block(23), engine_chain_block(12));
        let mut state = engine_state_with_safe_labels(15, 15);
        state.el_applied_last_forkchoice = el_applied;
        let engine_cross_safe = state.sync_state.safe_head();
        let expected = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(local_safe),
            local_safe_head: Some(local_safe),
            safe_head: Some(engine_cross_safe),
            ..Default::default()
        });

        run_followed(&mut state, local_safe, cross_safe, |l2| {
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
        assert_eq!(state.sync_state.safe_head(), engine_cross_safe);
    }

    /// Labels out of order, so kona compares `LS'` with `U` only: `F = 5`, `U = 10`,
    /// `CS = LS = 15`, and `CS' = LS' = 12`, which is scenario 1e. `U = LS = 12`, and keeping `CS`
    /// would leave it above the new `LS`, so `CS = CS' = 12`, although it's lower.
    #[tokio::test]
    async fn labels_out_of_order_move_the_safe_label_with_the_local_safe_label() {
        let source_head = engine_chain_block(12);
        let mut state = TestEngineStateBuilder::new()
            .with_unsafe_head(engine_chain_block(10))
            .with_safe_head(engine_chain_block(15))
            .with_finalized_head(engine_chain_block(5))
            .build();
        let expected = state.sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(source_head),
            local_safe_head: Some(source_head),
            safe_head: Some(source_head),
            ..Default::default()
        });

        run_followed(&mut state, source_head, source_head, |l2| {
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
        assert_eq!(state.sync_state.safe_head(), source_head);
    }

    /// Labels out of order, so kona compares `LS'` with `U` only: `F = 5`, `U = 20`,
    /// `CS = LS = 22`, and `CS' = LS' = 18`, which is scenario 2a: the execution layer has `LS'`.
    /// `U` stays and `LS = 18`, and keeping `CS` would leave it above the new `LS`, so
    /// `CS = CS' = 18`, although it's lower.
    #[tokio::test]
    async fn labels_out_of_order_below_the_unsafe_head_move_the_safe_label_with_the_local_safe_label()
     {
        let source_head = engine_chain_block(18);
        let mut state = TestEngineStateBuilder::new()
            .with_unsafe_head(engine_chain_block(20))
            .with_safe_head(engine_chain_block(22))
            .with_finalized_head(engine_chain_block(5))
            .build();
        let expected = state.sync_state.apply_update(EngineSyncStateUpdate {
            local_safe_head: Some(source_head),
            safe_head: Some(source_head),
            ..Default::default()
        });

        run_followed(&mut state, source_head, source_head, |l2| {
            l2.expect_block_by_number(18, ElHas::EngineChain.block(18));
            l2.expect_forkchoice_updated(
                expected.create_forkchoice_state(),
                PayloadStatusEnum::Valid,
            );
        })
        .await
        .unwrap();

        assert_eq!(state.sync_state, expected);
        assert_eq!(state.sync_state.safe_head(), source_head);
    }
}

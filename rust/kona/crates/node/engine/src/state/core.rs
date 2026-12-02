//! The internal state of the engine controller.

use crate::Metrics;
use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use alloy_rpc_types_engine::ForkchoiceState;
use kona_protocol::L2BlockInfo;
use serde::{Deserialize, Serialize};

/// The synchronization state of the execution layer across different safety levels.
///
/// Tracks block progression through various stages of verification and finalization,
/// from initial unsafe blocks received via P2P to fully finalized blocks derived from
/// finalized L1 data. Each level represents increasing confidence in the block's validity.
///
/// # Safety Levels
///
/// The state tracks blocks at different safety levels, listed from least to most safe:
///
/// 1. **Unsafe** - Most recent blocks from P2P network (unverified)
/// 2. **Local-safe** - Derived from L1 data, completed span-batch
/// 3. **Safe** - Cross-verified with safe L1 dependencies
/// 4. **Finalized** - Derived from finalized L1 data only
///
/// See the [OP Stack specifications](https://specs.optimism.io) for detailed safety definitions.
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub struct EngineSyncState {
    /// Most recent block found on the P2P network (lowest safety level).
    unsafe_head: L2BlockInfo,
    /// Derived from L1 data as a completed span-batch, but not yet cross-verified.
    local_safe_head: L2BlockInfo,
    /// Derived from L1 data and cross-verified to have safe L1 dependencies.
    safe_head: L2BlockInfo,
    /// Derived from finalized L1 data with only finalized dependencies (highest safety level).
    finalized_head: L2BlockInfo,
    /// What moves the safe label.
    safe_label: SafeLabel,
}

/// What moves the safe label of an [`EngineSyncState`].
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub enum SafeLabel {
    /// The safe label is the local-safe head: every local-safe update moves it too.
    #[default]
    LocalSafe,
    /// An external verifier moves the safe label, through [`crate::PromoteTask`], from the
    /// verifier's activation on. Local-safe updates leave it, except that it never stays ahead of
    /// local-safe or below finality: a local-safe head moving under it, as a reset does, drops it
    /// to the finalized head.
    ///
    /// While the local-safe head is before activation, no block can have a cross-chain
    /// dependency, so the safe label is the local-safe head, whatever the verifier says.
    Verified {
        /// The first L2 timestamp the verifier covers.
        activation_timestamp: u64,
    },
    /// A derivation delegate's safe head moves the safe label, through a
    /// [`crate::ConsolidateTask`] following its heads. As with [`Self::Verified`], local-safe
    /// updates leave it, and it never stays ahead of local-safe or below finality.
    Delegated,
}

impl EngineSyncState {
    /// An empty sync state whose safe label is moved as `safe_label` says.
    pub fn new(safe_label: SafeLabel) -> Self {
        Self { safe_label, ..Default::default() }
    }

    /// Returns what moves the safe label.
    pub const fn safe_label(&self) -> SafeLabel {
        self.safe_label
    }

    /// Returns the current unsafe head.
    pub const fn unsafe_head(&self) -> L2BlockInfo {
        self.unsafe_head
    }

    /// Returns the current local safe head.
    pub const fn local_safe_head(&self) -> L2BlockInfo {
        self.local_safe_head
    }

    /// Returns the current safe head.
    pub const fn safe_head(&self) -> L2BlockInfo {
        self.safe_head
    }

    /// Returns the current finalized head.
    pub const fn finalized_head(&self) -> L2BlockInfo {
        self.finalized_head
    }

    /// Returns the id of the finalized head once finality is established. The default finalized
    /// head means it is not yet, so no block pins finality.
    pub fn established_finalized_head(&self) -> Option<BlockNumHash> {
        (self.finalized_head != L2BlockInfo::default()).then(|| self.finalized_head.block_info.id())
    }

    /// Creates a `ForkchoiceState`
    ///
    /// - `head_block` = `unsafe_head`
    /// - `safe_block` = `safe_head`
    /// - `finalized_block` = `finalized_head`
    ///
    /// If the block info is not yet available, the default values are used.
    pub const fn create_forkchoice_state(&self) -> ForkchoiceState {
        ForkchoiceState {
            head_block_hash: self.unsafe_head.hash(),
            safe_block_hash: self.safe_head.hash(),
            finalized_block_hash: self.finalized_head.hash(),
        }
    }

    /// Applies the update to the provided sync state, using the current state values if the update
    /// is not specified. Returns the new sync state.
    ///
    /// The safe label follows [`Self::safe_label`]: with [`SafeLabel::LocalSafe`], a local-safe
    /// update without a safe head moves the safe label along; with [`SafeLabel::Verified`] or
    /// [`SafeLabel::Delegated`], only an explicit safe head moves it, and it is held between the
    /// finalized and the local-safe head, except that a verified one is the local-safe head while
    /// that is before the verifier's activation.
    pub fn apply_update(self, sync_state_update: EngineSyncStateUpdate) -> Self {
        if let Some(unsafe_head) = sync_state_update.unsafe_head {
            Self::update_block_label_metric(
                Metrics::UNSAFE_BLOCK_LABEL,
                unsafe_head.block_info.number,
            );
        }
        if let Some(local_safe_head) = sync_state_update.local_safe_head {
            Self::update_block_label_metric(
                Metrics::LOCAL_SAFE_BLOCK_LABEL,
                local_safe_head.block_info.number,
            );
        }
        if let Some(finalized_head) = sync_state_update.finalized_head {
            Self::update_block_label_metric(
                Metrics::FINALIZED_BLOCK_LABEL,
                finalized_head.block_info.number,
            );
        }

        let local_safe_head = sync_state_update.local_safe_head.unwrap_or(self.local_safe_head);
        let finalized_head = sync_state_update.finalized_head.unwrap_or(self.finalized_head);
        let safe_head = match self.safe_label {
            SafeLabel::LocalSafe => sync_state_update
                .safe_head
                .or(sync_state_update.local_safe_head)
                .unwrap_or(self.safe_head),
            SafeLabel::Verified { activation_timestamp }
                if local_safe_head.block_info.timestamp < activation_timestamp =>
            {
                local_safe_head
            }
            SafeLabel::Verified { .. } | SafeLabel::Delegated => Self::bounded_verified_safe_head(
                sync_state_update.safe_head.unwrap_or(self.safe_head),
                local_safe_head,
                finalized_head,
            ),
        };
        if safe_head != self.safe_head || sync_state_update.safe_head.is_some() {
            Self::update_block_label_metric(Metrics::SAFE_BLOCK_LABEL, safe_head.block_info.number);
        }

        Self {
            unsafe_head: sync_state_update.unsafe_head.unwrap_or(self.unsafe_head),
            local_safe_head,
            safe_head,
            finalized_head,
            safe_label: self.safe_label,
        }
    }

    /// A verified or delegated safe head held between `finalized` and `local_safe`. A safe head
    /// ahead of local-safe, or a different block at its height, is not on the derived chain any
    /// more, so the label falls back to the finalized head rather than to anything local-safe. A
    /// safe head below finality, or a different block at its height such as the empty label before
    /// the first reset, is raised to the finalized head, which is safe by definition.
    fn bounded_verified_safe_head(
        safe: L2BlockInfo,
        local_safe: L2BlockInfo,
        finalized: L2BlockInfo,
    ) -> L2BlockInfo {
        let (safe_id, local_safe_id, finalized_id) =
            (safe.block_info.id(), local_safe.block_info.id(), finalized.block_info.id());
        let off_local_safe_chain = safe_id.number > local_safe_id.number ||
            (safe_id.number == local_safe_id.number && safe_id != local_safe_id);
        let below_finalized = safe_id.number < finalized_id.number ||
            (safe_id.number == finalized_id.number && safe_id != finalized_id);
        if off_local_safe_chain || below_finalized {
            return finalized;
        }
        safe
    }

    /// Updates a block label metric, keyed by the label.
    #[inline]
    fn update_block_label_metric(label: &'static str, number: u64) {
        metrics::gauge!(Metrics::BLOCK_LABELS, "label" => label).set(number as f64);
    }
}

/// Specifies how to update the sync state of the engine.
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineSyncStateUpdate {
    /// Most recent block found on the p2p network
    pub unsafe_head: Option<L2BlockInfo>,
    /// Derived from L1, and known to be a completed span-batch,
    /// but not cross-verified yet.
    pub local_safe_head: Option<L2BlockInfo>,
    /// Derived from L1 and cross-verified to have cross-safe dependencies.
    pub safe_head: Option<L2BlockInfo>,
    /// Derived from finalized L1 data,
    /// and cross-verified to only have finalized dependencies.
    pub finalized_head: Option<L2BlockInfo>,
}

/// The chain state viewed by the engine controller.
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub struct EngineState {
    /// Whether the execution layer answered `VALID` to the last forkchoice update the engine sent,
    /// so its canonical chain is the engine's. Unlike `el_sync_finished`, a later `SYNCING` answer
    /// clears it.
    pub el_applied_last_forkchoice: bool,

    /// Whether or not the EL has finished syncing.
    pub el_sync_finished: bool,

    /// Track when the rollup node changes the forkchoice to restore previous
    /// known unsafe chain. e.g. Unsafe Reorg caused by Invalid span batch.
    /// This update does not retry except engine returns non-input error
    /// because engine may forgot backupUnsafeHead or backupUnsafeHead is not part
    /// of the chain.
    pub need_fcu_call_backup_unsafe_reorg: bool,

    /// The sync state of the engine.
    pub sync_state: EngineSyncState,

    /// The epoch of the cross-chain verifier the node derives under. [`crate::UndoTask`] sets it
    /// once the node derives again from its finalized head under it, in the same state as the
    /// labels it moved back. `None` until then since the node started, and on a node that
    /// follows no verifier.
    pub applied_epoch: Option<B256>,
}

impl EngineState {
    /// Returns if consolidation is needed.
    ///
    /// [Consolidation] is only performed by a rollup node when the unsafe head
    /// is ahead of the safe head. When the two are equal, consolidation isn't
    /// required and the [`crate::BuildTask`] can be used to build the block.
    ///
    /// [Consolidation]: https://specs.optimism.io/protocol/derivation.html#l1-consolidation-payload-attributes-matching
    pub fn needs_consolidation(&self) -> bool {
        self.sync_state.local_safe_head() != self.sync_state.unsafe_head()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Metrics;
    use kona_protocol::BlockInfo;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use rstest::rstest;

    impl EngineState {
        /// Set the unsafe head.
        pub fn set_unsafe_head(&mut self, unsafe_head: L2BlockInfo) {
            self.sync_state.apply_update(EngineSyncStateUpdate {
                unsafe_head: Some(unsafe_head),
                ..Default::default()
            });
        }

        /// Set the local safe head.
        pub fn set_local_safe_head(&mut self, local_safe_head: L2BlockInfo) {
            self.sync_state.apply_update(EngineSyncStateUpdate {
                local_safe_head: Some(local_safe_head),
                ..Default::default()
            });
        }

        /// Set the safe head.
        pub fn set_safe_head(&mut self, safe_head: L2BlockInfo) {
            self.sync_state.apply_update(EngineSyncStateUpdate {
                safe_head: Some(safe_head),
                ..Default::default()
            });
        }

        /// Set the finalized head.
        pub fn set_finalized_head(&mut self, finalized_head: L2BlockInfo) {
            self.sync_state.apply_update(EngineSyncStateUpdate {
                finalized_head: Some(finalized_head),
                ..Default::default()
            });
        }
    }

    fn block(number: u64) -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo {
                number,
                hash: alloy_primitives::B256::with_last_byte(number as u8),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A delegate's safe head is held between finality and local-safe: one above the local-safe
    /// head or below finality falls to the finalized head, and a local-safe update alone, as a
    /// reset makes, never raises it.
    #[rstest]
    #[case::between(7, 7)]
    #[case::at_local_safe(10, 10)]
    #[case::above_local_safe(12, 5)]
    #[case::below_finalized(3, 5)]
    fn delegated_safe_label_is_held_between_finality_and_local_safe(
        #[case] safe: u64,
        #[case] expected: u64,
    ) {
        let state =
            EngineSyncState::new(SafeLabel::Delegated).apply_update(EngineSyncStateUpdate {
                unsafe_head: Some(block(20)),
                local_safe_head: Some(block(10)),
                safe_head: Some(block(safe)),
                finalized_head: Some(block(5)),
            });
        assert_eq!(state.safe_head(), block(expected));

        let moved = state.apply_update(EngineSyncStateUpdate {
            local_safe_head: Some(block(15)),
            ..Default::default()
        });
        assert_eq!(moved.safe_head(), block(expected));
    }

    #[rstest]
    #[case::set_unsafe(EngineState::set_unsafe_head, Metrics::UNSAFE_BLOCK_LABEL, 1)]
    #[case::set_local_safe(EngineState::set_local_safe_head, Metrics::LOCAL_SAFE_BLOCK_LABEL, 3)]
    #[case::set_safe_head(EngineState::set_safe_head, Metrics::SAFE_BLOCK_LABEL, 4)]
    #[case::set_finalized_head(EngineState::set_finalized_head, Metrics::FINALIZED_BLOCK_LABEL, 5)]
    fn test_chain_label_metrics(
        #[case] set_fn: impl Fn(&mut EngineState, L2BlockInfo),
        #[case] label_name: &str,
        #[case] number: u64,
    ) {
        let handle = PrometheusBuilder::new().install_recorder().unwrap();
        crate::Metrics::init();

        let mut state = EngineState::default();
        set_fn(
            &mut state,
            L2BlockInfo {
                block_info: BlockInfo { number, ..Default::default() },
                ..Default::default()
            },
        );

        assert!(handle.render().contains(
            format!("kona_node_block_labels{{label=\"{label_name}\"}} {number}").as_str()
        ));
    }
}

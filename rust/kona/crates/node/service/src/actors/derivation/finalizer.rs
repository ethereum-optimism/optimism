//! The [`L2Finalizer`] for the derivation actor.

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use kona_protocol::{BlockInfo, OpAttributesWithParent};
use std::collections::BTreeMap;

/// An internal type alias for L1 block numbers.
type L1BlockNumber = u64;

/// An internal type alias for L2 block numbers.
type L2BlockNumber = u64;

/// The highest L2 block derived from an L1 block.
#[derive(Debug, Clone, Copy)]
struct DerivedL2Block {
    /// The hash of the L1 block that the L2 block was derived from.
    derived_from_hash: B256,
    /// The number of the L2 block.
    number: L2BlockNumber,
}

/// An L2 block that is ready for finalization by L1 block number only.
///
/// It must not be finalized before both of its L1 blocks were found to be canonical: the engine
/// cannot undo the finalization of a block that was derived from an L1 block of another fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FinalizationCandidate {
    /// The number of the L2 block to finalize.
    pub(crate) l2_block_number: L2BlockNumber,
    /// The L1 block that the L2 block was derived from.
    pub(crate) derived_from: BlockNumHash,
    /// The highest finalized L1 block received, at or above `derived_from`.
    pub(crate) finalized_l1: BlockNumHash,
}

/// The [`L2Finalizer`] is responsible for tracking L2 blocks derived from L1 blocks and
/// determining which L2 blocks can be finalized when L1 blocks are finalized.
///
/// It maintains a queue of derived L2 blocks that are awaiting finalization, and returns the next
/// [`FinalizationCandidate`] in it against the highest finalized L1 block it knows. The caller
/// checks the candidate against the canonical L1 chain and reports the outcome.
#[derive(Debug, Default)]
pub(crate) struct L2Finalizer {
    /// A map of `L1 block number -> highest derived L2 block` within the L1 epoch, used to
    /// track derived [`OpAttributesWithParent`] awaiting finalization. When a new finalized L1
    /// block is received, the highest L2 block whose inputs are contained within the finalized
    /// L1 chain is finalized.
    awaiting_finalization: BTreeMap<L1BlockNumber, DerivedL2Block>,
    /// The highest finalized L1 block received.
    finalized_l1: Option<BlockNumHash>,
}

impl L2Finalizer {
    /// Enqueues a derived [`OpAttributesWithParent`] for finalization. When a new finalized L1
    /// block is observed that is `>=` the height of [`OpAttributesWithParent::derived_from`], the
    /// L2 block associated with the payload attributes will be finalized.
    pub(crate) fn enqueue_for_finalization(&mut self, attributes: &OpAttributesWithParent) {
        let derived_from = attributes
            .derived_from
            .expect("Fatal: Cannot enqueue attributes for finalization that weren't derived");
        let derived = DerivedL2Block {
            derived_from_hash: derived_from.hash,
            number: attributes.block_number(),
        };
        self.awaiting_finalization
            .entry(derived_from.number)
            .and_modify(|queued| {
                // A block derived from another L1 block at this height replaces the queued one.
                if queued.derived_from_hash != derived.derived_from_hash ||
                    queued.number < derived.number
                {
                    *queued = derived;
                }
            })
            .or_insert(derived);
    }

    /// Clears the finalization queue. The finalized L1 block is kept, since an L2 reset does not
    /// change L1 finality.
    pub(crate) fn clear(&mut self) {
        self.awaiting_finalization.clear();
    }

    /// Records `finalized_l1` as the highest finalized L1 block, unless a higher one is already
    /// known.
    pub(crate) fn observe_finalized_l1(&mut self, finalized_l1: BlockInfo) {
        match self.finalized_l1 {
            Some(known) if finalized_l1.number < known.number => warn!(
                target: "derivation",
                known = known.number,
                received = finalized_l1.number,
                "Finalized L1 block moved backwards, ignoring it. Is the L1 provider corrupted?"
            ),
            _ => self.finalized_l1 = Some(finalized_l1.id()),
        }
    }

    /// Forgets the highest finalized L1 block, which turned out not to be canonical. Nothing is
    /// finalized until another one is received.
    pub(crate) const fn forget_finalized_l1(&mut self) {
        self.finalized_l1 = None;
    }

    /// The highest derived L2 block whose L1 inputs are at or below the highest finalized L1 block,
    /// or `None` if no blocks are ready for finalization.
    ///
    /// This includes L2 blocks that became safe after that L1 block was received, such as blocks
    /// derived again after a reset, so they do not have to wait for L1 finality to move.
    ///
    /// The candidate stays queued until [`Self::remove_finalized`], so it is returned again when
    /// it could not be checked.
    pub(crate) fn next_candidate(&self) -> Option<FinalizationCandidate> {
        let finalized_l1 = self.finalized_l1?;
        let (&number, derived) =
            self.awaiting_finalization.range(..=finalized_l1.number).next_back()?;
        Some(FinalizationCandidate {
            l2_block_number: derived.number,
            derived_from: BlockNumHash { number, hash: derived.derived_from_hash },
            finalized_l1,
        })
    }

    /// Drains the queue up to the L1 block that the now finalized `candidate` was derived from.
    pub(crate) fn remove_finalized(&mut self, candidate: &FinalizationCandidate) {
        self.awaiting_finalization.retain(|&number, _| number > candidate.derived_from.number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kona_protocol::L2BlockInfo;
    use op_alloy_rpc_types_engine::OpPayloadAttributes;
    use rstest::rstest;

    const DERIVING_L1: u64 = 5;
    const DERIVED_L2: u64 = 100;

    fn l1_block(number: u64) -> BlockInfo {
        BlockInfo { number, hash: B256::with_last_byte(number as u8), ..Default::default() }
    }

    /// Attributes for L2 block `number`, derived from `derived_from`.
    fn attributes(number: u64, derived_from: BlockInfo) -> OpAttributesWithParent {
        let mut parent = L2BlockInfo::default();
        parent.block_info.number = number - 1;
        OpAttributesWithParent {
            attributes: OpPayloadAttributes::default(),
            derived_from: Some(derived_from),
            is_last_in_span: true,
            parent,
        }
    }

    /// Attributes for L2 block [`DERIVED_L2`], derived from L1 block [`DERIVING_L1`].
    fn derived_attributes() -> OpAttributesWithParent {
        attributes(DERIVED_L2, l1_block(DERIVING_L1))
    }

    fn candidate(finalized_l1: u64) -> FinalizationCandidate {
        FinalizationCandidate {
            l2_block_number: DERIVED_L2,
            derived_from: l1_block(DERIVING_L1).id(),
            finalized_l1: l1_block(finalized_l1).id(),
        }
    }

    /// A queued block is ready once L1 finality reaches the block it was derived from.
    #[rstest]
    #[case::before_its_l1_block(DERIVING_L1 - 1, None)]
    #[case::at_its_l1_block(DERIVING_L1, Some(candidate(DERIVING_L1)))]
    #[case::past_its_l1_block(DERIVING_L1 + 1, Some(candidate(DERIVING_L1 + 1)))]
    fn a_queued_block_is_ready_with_the_l1_block_it_was_derived_from(
        #[case] finalized_l1: u64,
        #[case] expected: Option<FinalizationCandidate>,
    ) {
        let mut finalizer = L2Finalizer::default();
        finalizer.enqueue_for_finalization(&derived_attributes());
        finalizer.observe_finalized_l1(l1_block(finalized_l1));

        assert_eq!(finalizer.next_candidate(), expected);
    }

    /// A finalized L1 block below the highest one received does not lower it.
    #[test]
    fn a_lower_finalized_l1_block_keeps_the_highest_one() {
        let mut finalizer = L2Finalizer::default();
        finalizer.observe_finalized_l1(l1_block(DERIVING_L1));
        finalizer.enqueue_for_finalization(&derived_attributes());
        finalizer.observe_finalized_l1(l1_block(DERIVING_L1 - 1));

        assert_eq!(finalizer.next_candidate(), Some(candidate(DERIVING_L1)));
    }

    /// Clearing the queue keeps the finalized L1 block, so a block queued again afterwards is
    /// ready without new L1 finality.
    #[test]
    fn a_block_queued_after_a_clear_is_ready_against_the_kept_l1_block() {
        let mut finalizer = L2Finalizer::default();
        finalizer.enqueue_for_finalization(&derived_attributes());
        finalizer.observe_finalized_l1(l1_block(DERIVING_L1));
        finalizer.clear();
        assert_eq!(finalizer.next_candidate(), None);
        finalizer.enqueue_for_finalization(&derived_attributes());

        assert_eq!(finalizer.next_candidate(), Some(candidate(DERIVING_L1)));
    }

    /// A candidate is returned again until it is removed, and nothing is ready without L1 finality.
    #[test]
    fn a_candidate_stays_queued_until_it_is_removed() {
        let mut finalizer = L2Finalizer::default();
        finalizer.enqueue_for_finalization(&derived_attributes());
        assert_eq!(finalizer.next_candidate(), None);
        finalizer.observe_finalized_l1(l1_block(DERIVING_L1));
        assert_eq!(finalizer.next_candidate(), Some(candidate(DERIVING_L1)));
        assert_eq!(finalizer.next_candidate(), Some(candidate(DERIVING_L1)));

        finalizer.remove_finalized(&candidate(DERIVING_L1));
        assert_eq!(finalizer.next_candidate(), None);
    }

    /// Without a finalized L1 block to compare with, nothing is ready until another is received.
    #[test]
    fn nothing_is_ready_after_the_finalized_l1_block_is_forgotten() {
        let mut finalizer = L2Finalizer::default();
        finalizer.enqueue_for_finalization(&derived_attributes());
        finalizer.observe_finalized_l1(l1_block(DERIVING_L1 + 1));
        finalizer.forget_finalized_l1();
        assert_eq!(finalizer.next_candidate(), None);

        finalizer.observe_finalized_l1(l1_block(DERIVING_L1));
        assert_eq!(finalizer.next_candidate(), Some(candidate(DERIVING_L1)));
    }

    /// The highest L2 block per L1 block is kept, together with the L1 block it was derived from.
    #[test]
    fn the_queue_keeps_the_highest_block_of_the_latest_l1_block_at_a_height() {
        let fork = BlockInfo { hash: B256::repeat_byte(0xff), ..l1_block(DERIVING_L1) };
        let mut finalizer = L2Finalizer::default();
        finalizer.observe_finalized_l1(l1_block(DERIVING_L1));

        finalizer.enqueue_for_finalization(&attributes(DERIVED_L2 + 1, fork));
        finalizer.enqueue_for_finalization(&attributes(DERIVED_L2, fork));
        let queued = finalizer.next_candidate().unwrap();
        assert_eq!((queued.l2_block_number, queued.derived_from), (DERIVED_L2 + 1, fork.id()));

        finalizer.enqueue_for_finalization(&derived_attributes());
        assert_eq!(finalizer.next_candidate(), Some(candidate(DERIVING_L1)));
    }
}

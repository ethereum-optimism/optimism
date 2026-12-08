//! Contains the post-execution refund state of a block in execution, and the containment of
//! the refunds that a [`RefundObserver`](super::RefundObserver) proposes.
use super::{PostExecMode, RefundCorrection};
use crate::OpTxResult;
use alloc::{format, string::String, vec::Vec};
use op_alloy_consensus::{PostExecPayload, SDMGasEntry};

/// Returns the gas that a transaction with the result `gas` would have used had it spent
/// `discount` less gas.
fn gas_used_with_spend_discount(gas: &OpTxResult, discount: u64, max_refund_quotient: u64) -> u64 {
    let spent = gas.total_gas_spent.saturating_sub(discount);
    // `refunded` is already capped at `total_gas_spent / quotient`, and the discounted cap is no
    // larger, so this equals capping the raw refund counter at the discounted spend. The EVM
    // capped the refund with the same quotient, so it is not zero.
    let refunded = gas.refunded.min(spent.checked_div(max_refund_quotient).unwrap_or(0));
    spent.saturating_sub(refunded).max(gas.floor_gas)
}

/// Contains a refund that a [`RefundObserver`](super::RefundObserver) proposes for a transaction
/// with the result `gas`. Returns the refund to apply, and the correction if it is not the proposed
/// one.
pub(crate) fn sanitize_producer_refund(
    refund: u64,
    gas: &OpTxResult,
    max_refund_quotient: u64,
    is_deposit: bool,
) -> (u64, Option<RefundCorrection>) {
    if is_deposit && refund > 0 {
        return (0, Some(RefundCorrection::IneligibleTransaction));
    }
    if refund > gas.total_gas_spent {
        return (0, Some(RefundCorrection::ExceedsGasSpent));
    }
    let net_saving = gas.tx_gas_used().saturating_sub(gas_used_with_spend_discount(
        gas,
        refund,
        max_refund_quotient,
    ));
    if refund > net_saving {
        (net_saving, Some(RefundCorrection::ExceedsNetSaving))
    } else {
        (refund, None)
    }
}

/// Checks the refund entries of a payload to verify: there is one, each refunds gas, and their
/// transaction indexes increase.
fn validate_verifier_entries(entries: &[SDMGasEntry]) -> Result<(), String> {
    if entries.is_empty() {
        return Err(String::from("empty post-exec payload gas refund entries"));
    }

    let mut previous_index = None;
    for entry in entries {
        if entry.gas_refund == 0 {
            return Err(format!("zero post-exec payload refund for tx index {}", entry.index));
        }

        match previous_index {
            Some(previous) if entry.index == previous => {
                return Err(format!(
                    "duplicate post-exec payload entry for tx index {}",
                    entry.index
                ));
            }
            Some(previous) if entry.index < previous => {
                return Err(format!(
                    "post-exec payload entries not strictly increasing: tx index {} follows {}",
                    entry.index, previous,
                ));
            }
            _ => {}
        }
        previous_index = Some(entry.index);
    }

    Ok(())
}

/// The post-execution refund state of a block in execution.
#[derive(Debug)]
pub(crate) enum PostExecState {
    /// See [`PostExecMode::Disabled`].
    Disabled,
    /// See [`PostExecMode::Produce`].
    Producing {
        /// The refund entries of the transactions committed so far.
        entries: Vec<SDMGasEntry>,
    },
    /// See [`PostExecMode::Invalid`].
    Invalid {
        /// Why the payload is invalid.
        reason: String,
    },
    /// See [`PostExecMode::Verify`].
    Verifying {
        /// The payload to verify.
        payload: PostExecPayload,
        /// The index of the first entry that no committed transaction has consumed.
        next_entry: usize,
        /// Why the payload's entries are invalid, if they are.
        invalid_reason: Option<String>,
        /// Whether the block's post-exec transaction is committed.
        saw_post_exec_tx: bool,
    },
}

impl PostExecState {
    pub(crate) fn new(mode: PostExecMode) -> Self {
        match mode {
            PostExecMode::Disabled => Self::Disabled,
            PostExecMode::Produce => Self::Producing { entries: Vec::new() },
            PostExecMode::Verify(payload) => {
                let invalid_reason = validate_verifier_entries(&payload.gas_refund_entries).err();
                Self::Verifying { payload, next_entry: 0, invalid_reason, saw_post_exec_tx: false }
            }
            PostExecMode::Invalid(reason) => Self::Invalid { reason },
        }
    }

    pub(crate) const fn is_producing(&self) -> bool {
        matches!(self, Self::Producing { .. })
    }

    /// Returns why the payload is invalid, if it is known to be before execution.
    pub(crate) const fn invalid_reason(&self) -> Option<&str> {
        match self {
            Self::Invalid { reason } | Self::Verifying { invalid_reason: Some(reason), .. } => {
                Some(reason.as_str())
            }
            _ => None,
        }
    }

    /// Returns the reason if the payload to verify is for another block than `block_number`.
    pub(crate) fn verify_block_number(&self, block_number: u64) -> Option<String> {
        match self {
            Self::Verifying { payload, .. } if payload.block_number != block_number => {
                Some(format!(
                    "payload block number {} does not match block number {}",
                    payload.block_number, block_number,
                ))
            }
            _ => None,
        }
    }

    pub(crate) const fn produced_entries(&self) -> &[SDMGasEntry] {
        match self {
            Self::Producing { entries } => entries.as_slice(),
            _ => &[],
        }
    }

    pub(crate) const fn produced_entries_mut(&mut self) -> Option<&mut Vec<SDMGasEntry>> {
        match self {
            Self::Producing { entries } => Some(entries),
            _ => None,
        }
    }

    pub(crate) fn take_entries(&mut self) -> Vec<SDMGasEntry> {
        match self {
            Self::Producing { entries } => core::mem::take(entries),
            _ => Vec::new(),
        }
    }

    /// Returns the refund of the payload to verify for the transaction `tx_index`, if the next
    /// entry is for it.
    pub(crate) fn verifier_refund(&self, tx_index: u64) -> Option<u64> {
        match self {
            Self::Verifying { payload, next_entry, .. } => payload
                .gas_refund_entries
                .get(*next_entry)
                .filter(|entry| entry.index == tx_index)
                .map(|entry| entry.gas_refund),
            _ => None,
        }
    }

    /// Moves past the next entry of the payload to verify if it is for the transaction
    /// `tx_index`.
    pub(crate) fn consume_verifier_entry(&mut self, tx_index: u64) {
        if let Self::Verifying { payload, next_entry, .. } = self &&
            payload
                .gas_refund_entries
                .get(*next_entry)
                .is_some_and(|entry| entry.index == tx_index)
        {
            *next_entry += 1;
        }
    }

    /// Checks the post-exec transaction at `tx_index` with the payload `payload`. A block has at
    /// most one, which [`Self::commit_post_exec_tx`] marks as committed.
    pub(crate) fn verify_post_exec_tx(
        &self,
        tx_index: u64,
        payload: &PostExecPayload,
    ) -> Result<(), String> {
        match self {
            Self::Verifying { payload: expected, saw_post_exec_tx, .. } => {
                if *saw_post_exec_tx {
                    return Err(format!("duplicate post-exec tx at index {tx_index}"));
                }
                if payload != expected {
                    return Err(format!("post-exec tx payload mismatch at index {tx_index}"));
                }
                Ok(())
            }
            Self::Producing { .. } => Ok(()),
            Self::Disabled => Err(format!(
                "unexpected post-exec tx at index {tx_index}: SDM not active for this block"
            )),
            Self::Invalid { reason } => Err(reason.clone()),
        }
    }

    /// Marks the post-exec transaction at `tx_index` of the payload to verify as committed.
    /// Fails if one is committed already.
    pub(crate) fn commit_post_exec_tx(&mut self, tx_index: u64) -> Result<(), String> {
        if let Self::Verifying { saw_post_exec_tx, .. } = self {
            if *saw_post_exec_tx {
                return Err(format!("duplicate post-exec tx at index {tx_index}"));
            }
            *saw_post_exec_tx = true;
        }
        Ok(())
    }

    /// Moves past the entries of the payload to verify for transactions before
    /// `first_tx_index`.
    pub(crate) fn skip_verifier_entries_before(&mut self, first_tx_index: u64) {
        if let Self::Verifying { payload, next_entry, .. } = self {
            *next_entry =
                payload.gas_refund_entries.partition_point(|entry| entry.index < first_tx_index);
        }
    }

    /// Returns the transaction indexes of the entries of the payload to verify that no
    /// transaction has consumed.
    pub(crate) fn remaining_verifier_indexes(&self) -> Vec<u64> {
        match self {
            Self::Verifying { payload, next_entry, .. } => {
                payload.gas_refund_entries[*next_entry..].iter().map(|entry| entry.index).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Returns whether a payload is verified and its post-exec transaction is not committed.
    pub(crate) const fn missing_post_exec_tx(&self) -> bool {
        matches!(self, Self::Verifying { saw_post_exec_tx: false, .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use rstest::rstest;

    fn entry(index: u64, gas_refund: u64) -> SDMGasEntry {
        SDMGasEntry { index, gas_refund }
    }

    fn payload(entries: Vec<SDMGasEntry>) -> PostExecPayload {
        PostExecPayload { version: 1, block_number: 9, gas_refund_entries: entries }
    }

    fn result(total_gas_spent: u64, refunded: u64, floor_gas: u64) -> OpTxResult {
        OpTxResult { total_gas_spent, refunded, floor_gas, ..Default::default() }
    }

    #[rstest]
    #[case::empty(vec![], Some("empty post-exec payload gas refund entries"))]
    #[case::zero_refund(vec![entry(3, 0)], Some("zero post-exec payload refund for tx index 3"))]
    #[case::duplicate(
        vec![entry(1, 5), entry(1, 6)],
        Some("duplicate post-exec payload entry for tx index 1")
    )]
    #[case::decreasing(
        vec![entry(4, 5), entry(2, 6)],
        Some("post-exec payload entries not strictly increasing: tx index 2 follows 4")
    )]
    #[case::valid(vec![entry(1, 5), entry(2, 6), entry(7, 1)], None)]
    fn verifier_entries_are_validated(
        #[case] entries: Vec<SDMGasEntry>,
        #[case] reason: Option<&str>,
    ) {
        let state = PostExecState::new(PostExecMode::Verify(payload(entries)));

        assert_eq!(state.invalid_reason(), reason);
    }

    #[test]
    fn invalid_mode_carries_its_reason() {
        let mut state = PostExecState::new(PostExecMode::Invalid("bad payload".into()));

        assert_eq!(state.invalid_reason(), Some("bad payload"));
        assert_eq!(state.verify_post_exec_tx(0, &payload(vec![])), Err("bad payload".into()));
    }

    #[test]
    fn verifier_rejects_a_payload_of_another_block() {
        let state = PostExecState::new(PostExecMode::Verify(payload(vec![entry(1, 5)])));

        assert_eq!(state.verify_block_number(9), None);
        assert_eq!(
            state.verify_block_number(10),
            Some("payload block number 9 does not match block number 10".into())
        );
        assert_eq!(PostExecState::new(PostExecMode::Produce).verify_block_number(10), None);
    }

    /// An entry is only offered to, and only consumed by, the transaction it names, in order.
    #[test]
    fn verifier_entries_are_consumed_in_order() {
        let mut state =
            PostExecState::new(PostExecMode::Verify(payload(vec![entry(1, 5), entry(3, 6)])));

        assert_eq!(state.verifier_refund(0), None);
        assert_eq!(state.verifier_refund(3), None);
        assert_eq!(state.verifier_refund(1), Some(5));
        state.consume_verifier_entry(0);
        assert_eq!(state.remaining_verifier_indexes(), [1, 3]);
        state.consume_verifier_entry(1);
        assert_eq!(state.verifier_refund(1), None);
        assert_eq!(state.verifier_refund(3), Some(6));
        state.consume_verifier_entry(3);
        assert!(state.remaining_verifier_indexes().is_empty());
    }

    #[test]
    fn verifier_skips_the_entries_before_a_resume_point() {
        let mut state = PostExecState::new(PostExecMode::Verify(payload(vec![
            entry(1, 5),
            entry(3, 6),
            entry(8, 7),
        ])));

        state.skip_verifier_entries_before(3);

        assert_eq!(state.remaining_verifier_indexes(), [3, 8]);
    }

    /// A verifier accepts its post-exec transaction until one is committed, and no other after.
    #[test]
    fn verifier_accepts_its_post_exec_tx_once() {
        let expected = payload(vec![entry(1, 5)]);
        let mut state = PostExecState::new(PostExecMode::Verify(expected.clone()));
        assert!(state.missing_post_exec_tx());

        assert_eq!(
            state.verify_post_exec_tx(2, &payload(vec![entry(1, 6)])),
            Err("post-exec tx payload mismatch at index 2".into())
        );
        assert!(state.missing_post_exec_tx());
        assert_eq!(state.verify_post_exec_tx(2, &expected), Ok(()));
        assert!(state.missing_post_exec_tx());
        assert_eq!(state.verify_post_exec_tx(2, &expected), Ok(()));
        assert_eq!(state.commit_post_exec_tx(2), Ok(()));
        assert!(!state.missing_post_exec_tx());
        assert_eq!(
            state.verify_post_exec_tx(3, &expected),
            Err("duplicate post-exec tx at index 3".into())
        );
        assert_eq!(state.commit_post_exec_tx(3), Err("duplicate post-exec tx at index 3".into()));
    }

    #[test]
    fn producer_collects_and_hands_out_its_entries() {
        let mut state = PostExecState::new(PostExecMode::Produce);
        assert!(state.is_producing());

        state.produced_entries_mut().expect("a producer has entries").push(entry(2, 9));

        assert_eq!(state.produced_entries(), [entry(2, 9)]);
        assert_eq!(state.take_entries(), [entry(2, 9)]);
        assert!(state.produced_entries().is_empty());
        assert!(PostExecState::new(PostExecMode::Disabled).produced_entries_mut().is_none());
    }

    /// A refund within the gas it saves passes unchanged.
    #[test]
    fn refund_within_its_net_saving_is_kept() {
        assert_eq!(
            sanitize_producer_refund(2_000, &result(50_000, 0, 21_000), 5, false),
            (2_000, None)
        );
        assert_eq!(sanitize_producer_refund(0, &result(50_000, 0, 21_000), 5, true), (0, None));
    }

    #[test]
    fn refund_of_a_deposit_is_discarded() {
        assert_eq!(
            sanitize_producer_refund(1, &result(50_000, 0, 0), 5, true),
            (0, Some(RefundCorrection::IneligibleTransaction))
        );
    }

    #[test]
    fn refund_above_the_gas_spent_is_discarded() {
        assert_eq!(
            sanitize_producer_refund(50_001, &result(50_000, 0, 0), 5, false),
            (0, Some(RefundCorrection::ExceedsGasSpent))
        );
    }

    /// The calldata floor bounds the saving: gas below the floor cannot be refunded.
    #[test]
    fn refund_is_clipped_to_the_calldata_floor() {
        assert_eq!(
            sanitize_producer_refund(10_000, &result(50_000, 0, 45_000), 5, false),
            (5_000, Some(RefundCorrection::ExceedsNetSaving))
        );
    }

    /// A lower spend lowers the EIP-3529 cap of the execution refund, so a refund saves less
    /// than its amount while the execution refund is at the cap.
    #[test]
    fn refund_is_clipped_to_the_saving_under_the_refund_cap() {
        // Spent 50_000 with the execution refund at its cap of 10_000: 40_000 used. Spending
        // 10_000 less caps the execution refund at 8_000: 32_000 used, 8_000 saved.
        assert_eq!(
            sanitize_producer_refund(10_000, &result(50_000, 10_000, 0), 5, false),
            (8_000, Some(RefundCorrection::ExceedsNetSaving))
        );
    }

    /// The refund that a producer applies is the gas that its discount saves after the EIP-3529
    /// refund cap and the EIP-7623 floor, and nothing for a refund above the gas spent.
    #[rstest]
    #[case::whole_spend(result(42, 0, 0), 42, (42, None))]
    #[case::cap_does_not_bind(result(100_000, 1_000, 0), 50_000, (50_000, None))]
    // Without the discount: 131_655 spent, refund capped at 26_331, 105_324 used.
    #[case::cap_binds(
        result(331_655, 66_331, 0),
        200_000,
        (160_000, Some(RefundCorrection::ExceedsNetSaving))
    )]
    // The raw refund of 40_000 is paid in full with the discount and capped at 26_331 without.
    #[case::cap_binds_only_without_the_discount(
        result(331_655, 40_000, 0),
        200_000,
        (186_331, Some(RefundCorrection::ExceedsNetSaving))
    )]
    #[case::floor_binds_with_and_without(
        result(50_000, 0, 60_000),
        20_000,
        (0, Some(RefundCorrection::ExceedsNetSaving))
    )]
    #[case::floor_absorbs_part(
        result(80_000, 0, 60_000),
        30_000,
        (20_000, Some(RefundCorrection::ExceedsNetSaving))
    )]
    // A capped native refund leaves 200_000 used, below the discount. Without the discount:
    // 40_000 spent, refund capped at 8_000, 32_000 used.
    #[case::above_the_gas_used(
        result(250_000, 50_000, 21_000),
        210_000,
        (168_000, Some(RefundCorrection::ExceedsNetSaving))
    )]
    #[case::equal_to_the_gas_spent(
        result(250_000, 50_000, 21_000),
        250_000,
        (179_000, Some(RefundCorrection::ExceedsNetSaving))
    )]
    #[case::above_the_gas_spent(
        result(250_000, 50_000, 21_000),
        250_001,
        (0, Some(RefundCorrection::ExceedsGasSpent))
    )]
    fn producer_refund_is_its_net_saving(
        #[case] gas: OpTxResult,
        #[case] refund: u64,
        #[case] expected: (u64, Option<RefundCorrection>),
    ) {
        assert_eq!(sanitize_producer_refund(refund, &gas, 5, false), expected);
    }

    #[test]
    fn refund_cases_use_the_gas_they_describe() {
        assert_eq!(result(331_655, 66_331, 0).tx_gas_used(), 265_324);
        assert_eq!(result(50_000, 0, 60_000).tx_gas_used(), 60_000);
        assert_eq!(result(250_000, 50_000, 21_000).tx_gas_used(), 200_000);
    }

    /// Each kind of faulty proposal is reported with the reason that metrics label it with.
    #[test]
    fn faulty_refunds_are_reported_by_reason() {
        let gas = result(42, 0, 0);
        let floor_bound = result(50_000, 0, 60_000);
        let corrections = [
            sanitize_producer_refund(u64::MAX, &gas, 5, false),
            sanitize_producer_refund(1, &gas, 5, true),
            sanitize_producer_refund(1, &floor_bound, 5, false),
        ]
        .map(|(refund, correction)| {
            assert_eq!(refund, 0);
            correction.expect("a correction").as_str()
        });

        assert_eq!(
            corrections,
            ["exceeds_gas_spent", "ineligible_transaction", "exceeds_net_saving"]
        );
    }
}

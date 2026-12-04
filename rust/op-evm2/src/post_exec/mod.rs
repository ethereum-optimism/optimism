//! Contains the post-execution gas refunds of a block.
//!
//! A block producer may refund gas to a transaction after executing it. The refunds of a block
//! are carried by its post-exec transaction, which a verifier reads them from. A
//! [`RefundObserver`] proposes the refunds of a producer; verification and settlement never run
//! one.
use crate::{AsOpTx, OpEvmTypes, OpTx};
use alloc::{string::String, vec::Vec};
use alloy_primitives::{Address, B256, U256};
use evm2::{Inspector, block::BlockExecutionError};
use op_alloy_consensus::PostExecPayload;

mod state;
pub(crate) use state::{PostExecState, sanitize_producer_refund};

/// How a block executor treats post-execution gas refunds.
#[derive(Clone, Debug, Default)]
pub enum PostExecMode {
    /// No refunds. A post-exec transaction is invalid.
    #[default]
    Disabled,
    /// The executor produces a block: it takes the refunds from its [`RefundObserver`], or
    /// refunds nothing without one, and collects the entries of the post-exec transaction.
    Produce,
    /// The executor verifies a block that carries this payload in its post-exec transaction, and
    /// applies its refunds.
    Verify(PostExecPayload),
    /// The post-exec payload of the block is invalid for this reason, and so is the block.
    ///
    /// The caller decodes the payload from the block's post-exec transaction before execution.
    /// It hands a payload that does not decode to the executor in this mode, which fails the
    /// block at its first step with
    /// [`OpBlockExecutionError::InvalidPostExecPayload`](crate::OpBlockExecutionError::InvalidPostExecPayload):
    /// the block then fails like a block with any other invalid post-exec payload, as a block
    /// whose transactions are invalid
    /// ([`is_invalid_payload_error`](crate::is_invalid_payload_error)).
    Invalid(String),
}

/// The classification of a transaction for a [`RefundObserver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostExecTxKind {
    /// A user transaction, which can claim refunds.
    Normal,
    /// A deposit, which warms state for later transactions but never claims a refund.
    Deposit,
    /// A post-exec transaction, which never claims a refund.
    PostExec,
}

impl PostExecTxKind {
    /// Returns whether a transaction of this kind may claim refunds.
    pub const fn claims_refunds(self) -> bool {
        matches!(self, Self::Normal)
    }
}

/// What a [`RefundObserver`] learns about a transaction before it executes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PostExecTxContext {
    /// The index of the transaction in the block.
    pub tx_index: u64,
    /// The classification of the transaction.
    pub kind: PostExecTxKind,
}

/// The category that a [`RefundObserver`] attributes a refund to.
///
/// The categories are shared vocabulary for diagnostics. The amount of each is a property of the
/// observer that granted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostExecRefundKind {
    /// A refund for an account that an earlier transaction of the block touched.
    WarmAccount,
    /// A refund for reading a storage slot that an earlier transaction of the block read.
    WarmSload,
    /// A refund for writing a storage slot that an earlier transaction of the block touched.
    WarmSstore,
}

/// The attribution of one refund that a [`RefundObserver`] granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PostExecRefundEvent {
    /// The index of the transaction that claimed the refund.
    pub claiming_tx_index: u64,
    /// The category of the refund.
    pub kind: PostExecRefundKind,
    /// The refunded gas.
    pub amount: u64,
    /// The account that the refund is for.
    pub address: Address,
    /// The storage slot that the refund is for, if any.
    pub slot: Option<B256>,
    /// The index of the transaction that first warmed the account or slot.
    pub first_warmed_by_tx_index: u64,
}

/// What a [`RefundObserver`] proposes for the transaction it last observed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostExecExecutedTx {
    /// The gas to refund to the transaction.
    pub refund_total: u64,
    /// The attribution of the refund, for diagnostics. It may be empty.
    pub refund_events: Vec<PostExecRefundEvent>,
}

/// A refund observer could not undo the block-scoped changes made since its checkpoint, so its
/// block-scoped state is unspecified from then on.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("refund observer cannot revert to its checkpoint: {reason}")]
pub struct RevertToCheckpointError {
    reason: String,
}

impl RevertToCheckpointError {
    /// Creates the error with the observer's explanation.
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }

    /// Returns the observer's explanation.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// Finds this error behind the internal error that a block executor reports a failed revert
    /// with.
    pub fn from_block_execution_error(err: &BlockExecutionError) -> Option<&Self> {
        err.as_internal()?.downcast_other()
    }
}

/// The source of the refunds of a block producer.
///
/// A block executor in [`PostExecMode::Produce`] lends its observer to the EVM as the inspector
/// of each transaction it executes, deposits included, and asks it for the refund afterwards.
///
/// The refund is a proposal, not consensus. The executor discards the refund of a deposit and a
/// refund above the gas that the transaction spent, and clips any other to the gas it saves
/// after the EIP-3529 refund cap and the EIP-7623 floor. A verifier applies the refunds of the
/// block's payload and runs no observer.
///
/// # Implementor contract
///
/// - [`finish_tx`](Self::finish_tx) is called once for each [`begin_tx`](Self::begin_tx), also when
///   the transaction is invalid and never executes.
/// - [`begin_tx`](Self::begin_tx) resets all state of the previous transaction. A checkpoint only
///   covers block-scoped state.
/// - A producer takes a [`checkpoint`](Self::checkpoint) before each candidate transaction, and a
///   new checkpoint invalidates the one before, so an observer keeps undo information only since
///   the latest one. A checkpoint is O(1), and a revert costs no more than undoing the block-scoped
///   changes since the checkpoint. Neither may copy or walk the state that the observer accumulated
///   for the block: that would make block building quadratic in the number of transactions.
/// - The [`Inspector`] hooks only observe: they return no result for a call or a creation, and
///   change neither a message, a result nor EVM state. An observer that changes execution produces
///   a block that verification rejects. Every [`Inspector`] hook has a default that does nothing,
///   so an observer must implement each hook it depends on.
pub trait RefundObserver<X: AsOpTx = OpTx>: Inspector<OpEvmTypes<X>> {
    /// Starts to observe the next transaction.
    fn begin_tx(&mut self, ctx: PostExecTxContext);

    /// Records that the protocol touched an account of the current transaction outside the
    /// interpreter, such as a fee vault. The transaction claims no refund for it, but a later
    /// transaction that accesses the account may.
    fn note_account_touch(&mut self, address: Address);

    /// Ends the current transaction and returns the proposal for it.
    fn finish_tx(&mut self) -> PostExecExecutedTx;

    /// Marks the block-scoped state, and invalidates the checkpoint before.
    fn checkpoint(&mut self);

    /// Undoes every block-scoped change since the latest checkpoint.
    ///
    /// # Errors
    ///
    /// Returns an error if the observer cannot restore its state. The executor stops using the
    /// observer then, which need not leave its state consistent.
    fn revert_to_checkpoint(&mut self) -> Result<(), RevertToCheckpointError>;
}

/// The balance changes that settle the post-execution refund of a transaction, and what led to
/// them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PostExecAdjustment {
    /// The refunded gas.
    pub refund: u64,
    /// The amount returned to the sender.
    pub sender_balance_delta: U256,
    /// The amount taken back from the block's beneficiary.
    pub beneficiary_balance_delta: U256,
    /// The amount taken back from the base fee vault.
    pub base_fee_balance_delta: U256,
    /// The amount taken back from the operator fee vault.
    pub operator_fee_balance_delta: U256,
    /// The attribution of the refund, for diagnostics.
    pub refund_events: Vec<PostExecRefundEvent>,
}

/// Why a block executor did not take the refund of a [`RefundObserver`] as proposed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefundCorrection {
    /// The transaction is a deposit, which gets no refund.
    IneligibleTransaction,
    /// The refund is above the gas that the transaction spent, and is discarded.
    ExceedsGasSpent,
    /// The refund is above the gas that it saves, and is clipped to that.
    ExceedsNetSaving,
}

impl RefundCorrection {
    /// Returns the name of the correction, for metrics and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IneligibleTransaction => "ineligible_transaction",
            Self::ExceedsGasSpent => "exceeds_gas_spent",
            Self::ExceedsNetSaving => "exceeds_net_saving",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::block::BlockValidationError;

    #[test]
    fn revert_error_is_found_behind_an_internal_block_error() {
        let error = RevertToCheckpointError::new("lost the journal");
        assert_eq!(error.reason(), "lost the journal");

        let internal = BlockExecutionError::other(error.clone());
        assert_eq!(RevertToCheckpointError::from_block_execution_error(&internal), Some(&error));

        let validation = BlockExecutionError::Validation(BlockValidationError::other(error));
        assert_eq!(RevertToCheckpointError::from_block_execution_error(&validation), None);
    }
}

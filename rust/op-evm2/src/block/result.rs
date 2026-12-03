//! Contains the result of a transaction that the OP block executor has not committed.
use crate::{
    AsOpTx, OpEvmTypes, OpTx,
    post_exec::{PostExecAdjustment, RefundCorrection},
};
use alloc::vec::Vec;
use alloy_primitives::Address;
use evm2::{TxResultWithState, block::BlockTransactionResult};
use op_alloy_consensus::OpTxType;

/// The result of a transaction that an [`OpBlockExecutor`](super::OpBlockExecutor) executed and has
/// not committed.
#[derive(Debug)]
pub struct OpTransactionResultWithState<X: AsOpTx = OpTx> {
    pub(super) result: TxResultWithState<OpEvmTypes<X>>,
    pub(super) tx_type: OpTxType,
    pub(super) evm_gas_used: u64,
    pub(super) canonical_gas_used: u64,
    pub(super) da_footprint: u64,
    pub(super) depositor_nonce: Option<u64>,
    pub(super) post_exec: Option<PostExecAdjustment>,
    pub(super) refund_correction: Option<RefundCorrection>,
    /// The accounts that the transaction created and the settlement of its refund changed.
    pub(super) settled_created: Vec<Address>,
}

impl<X: AsOpTx> OpTransactionResultWithState<X> {
    /// Returns the type of the transaction.
    pub const fn tx_type(&self) -> OpTxType {
        self.tx_type
    }

    /// Returns whether the transaction is a deposit.
    pub const fn is_deposit(&self) -> bool {
        matches!(self.tx_type, OpTxType::Deposit)
    }

    /// Returns whether the transaction is a post-exec transaction.
    pub const fn is_post_exec(&self) -> bool {
        matches!(self.tx_type, OpTxType::PostExec)
    }

    /// Returns the gas that the EVM used, before a post-execution refund. The block gas limit
    /// bounds the sum of this over the block.
    pub const fn evm_gas_used(&self) -> u64 {
        self.evm_gas_used
    }

    /// Returns the gas that the receipt of the transaction accounts for: the gas that the EVM
    /// used less the post-execution refund.
    pub const fn canonical_gas_used(&self) -> u64 {
        self.canonical_gas_used
    }

    /// Returns the DA footprint that the transaction takes of the block's limit. Zero before
    /// Jovian, for a deposit and for a post-exec transaction.
    pub const fn da_footprint(&self) -> u64 {
        self.da_footprint
    }

    /// Returns the settlement of the post-execution refund of the transaction, if it has a
    /// refund or its refund observer attributed one.
    pub const fn post_exec(&self) -> Option<&PostExecAdjustment> {
        self.post_exec.as_ref()
    }

    /// Returns why the refund is not the one that the refund observer proposed, if it is not.
    pub const fn refund_correction(&self) -> Option<RefundCorrection> {
        self.refund_correction
    }
}

impl<X: AsOpTx> BlockTransactionResult<OpEvmTypes<X>> for OpTransactionResultWithState<X> {
    /// Returns the result of the EVM with the gas that the receipt accounts for, and the state
    /// changes of the transaction with the settlement of its post-execution refund: what
    /// [`BlockExecutor::commit_transaction`](evm2::block::BlockExecutor::commit_transaction)
    /// commits. The gas that the EVM used is the gas of the result plus its
    /// [`post_exec_refund`](crate::OpTxResultExt::post_exec_refund).
    fn result(&self) -> &TxResultWithState<OpEvmTypes<X>> {
        &self.result
    }

    fn into_result(self) -> TxResultWithState<OpEvmTypes<X>> {
        self.result
    }
}

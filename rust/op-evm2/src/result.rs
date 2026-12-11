//! Contains the OP Stack extension of a transaction result.
use alloy_primitives::U256;

/// What the OP EVM reports about a transaction on top of the Ethereum result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpTxResultExt {
    /// Why the deposit failed, if the transaction is a failed deposit.
    ///
    /// A failed deposit mints the deposit's `mint` to the sender and bumps the sender's nonce.
    /// Its execution is reverted like a call that failed, so it changes no other state, except
    /// that an empty account at the address of the RIPEMD-160 precompile is deleted if the
    /// deposit touched it, as after any revert. Its result has a `false` status, and the
    /// result's stop reason only records how execution ended, or out of gas for a deposit that
    /// did not execute: a consumer must read this field to tell a failed deposit from a
    /// transaction that halted.
    pub failed_deposit: Option<DepositFailure>,
    /// The sender's nonce before the transaction, if the transaction is a deposit. A sender that
    /// does not exist has the nonce zero.
    pub deposit_nonce: Option<u64>,
    /// The L1 data fee credited to the L1 fee vault.
    pub l1_fee: U256,
    /// The operator fee credited to the operator fee vault.
    pub operator_fee: U256,
    /// The post-execution gas refund that the gas of this result is lowered by. The EVM reports
    /// zero: only a block executor grants one.
    pub post_exec_refund: u64,
}

/// Why a deposit failed. A deposit is never invalid: the L1 has already included it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DepositFailure {
    /// The deposit is a system transaction although Regolith disabled them.
    #[error("deposit system transactions post regolith hardfork are not supported")]
    SystemTxPostRegolith,
    /// The gas limit does not cover the intrinsic gas or the calldata floor.
    #[error("deposit gas limit is below the intrinsic gas or the calldata floor")]
    GasLimitTooLow,
    /// Execution halted, from Regolith. This includes a sender that cannot fund the value.
    #[error("deposit transaction halted post-regolith")]
    Halted,
}

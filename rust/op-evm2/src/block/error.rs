//! The errors of OP block execution.
use alloc::string::String;
use alloy_primitives::{Address, U256};
use evm2::block::{BlockExecutionError, BlockValidationError, InternalBlockExecutionError};

/// A reason why the transactions of an OP block are invalid, beyond those that
/// [`BlockValidationError`] names.
///
/// Each variant is caused by the block's transactions, see [`is_invalid_payload_error`]. A
/// failure of the node, such as a database read, is a [`BlockExecutionError::other`] instead.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpBlockExecutionError {
    /// The DA footprint of a transaction is above what is left of the block's DA footprint
    /// limit.
    #[error(
        "transaction DA footprint exceeds available block DA footprint. transaction_da_footprint: {transaction_da_footprint}, available_block_da_footprint: {available_block_da_footprint}"
    )]
    TransactionDaFootprintAboveGasLimit {
        /// The DA footprint of the transaction.
        transaction_da_footprint: u64,
        /// The DA footprint that the block has left.
        available_block_da_footprint: u64,
    },

    /// A block that must only contain deposits, the activation block of a fork from Jovian on,
    /// contains another transaction.
    #[error("unexpected non-deposit transactions in fork activation block")]
    UnexpectedNonDepositTxInForkActivationBlock,

    /// The post-exec payload of the block is invalid.
    #[error("invalid post-exec payload: {0}")]
    InvalidPostExecPayload(String),

    /// Settling a post-execution refund would take more from an account than it holds.
    #[error("canonical post-exec settlement underflow for {address}: delta {delta}")]
    PostExecSettlementUnderflow {
        /// The account.
        address: Address,
        /// The amount that the account does not hold.
        delta: U256,
    },
}

impl From<OpBlockExecutionError> for BlockExecutionError {
    fn from(err: OpBlockExecutionError) -> Self {
        BlockValidationError::other(err).into()
    }
}

/// Returns whether `err` shows that the transactions of the block are invalid, rather than a
/// failure of the node that executes it.
///
/// The answer depends only on the block, so every node that executes the block gets the same
/// one: a derived block that fails with such an error is replaced with its deposits-only block,
/// and all who decide with this function replace the same blocks. A node-local failure
/// classified as invalid would derive a wrong deposits-only block, so every other error is not.
pub fn is_invalid_payload_error(err: &BlockExecutionError) -> bool {
    // Exhaustive, so a new variant must be classified: one that defaults to node-local would
    // stall derivation on every node.
    match err {
        BlockExecutionError::Validation(validation) => match validation {
            BlockValidationError::InvalidTx { .. } |
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas { .. } |
            BlockValidationError::BlockGasExceeded => true,
            // The OP executor only puts an `OpBlockExecutionError` into `Other` as the reason
            // of an invalid block. Any other type is unclassified and so node-local.
            BlockValidationError::Other(err) => {
                err.downcast_ref::<OpBlockExecutionError>().is_some_and(|err| match err {
                    OpBlockExecutionError::TransactionDaFootprintAboveGasLimit { .. } |
                    OpBlockExecutionError::UnexpectedNonDepositTxInForkActivationBlock |
                    OpBlockExecutionError::InvalidPostExecPayload(_) |
                    OpBlockExecutionError::PostExecSettlementUnderflow { .. } => true,
                })
            }
            BlockValidationError::EVM { .. } |
            BlockValidationError::IncrementBalanceFailed |
            BlockValidationError::TransactionBlobGasMoreThanAvailableBlockBlobGas { .. } |
            BlockValidationError::MissingParentBeaconBlockRoot |
            BlockValidationError::CancunGenesisParentBeaconBlockRootNotZero { .. } |
            BlockValidationError::BeaconRootContractCall { .. } |
            BlockValidationError::BlockHashContractCall { .. } |
            BlockValidationError::WithdrawalRequestsContractCall { .. } |
            BlockValidationError::ConsolidationRequestsContractCall { .. } |
            BlockValidationError::DepositRequestDecode(_) => false,
        },
        BlockExecutionError::Internal(
            InternalBlockExecutionError::EVM { .. } | InternalBlockExecutionError::Other(_),
        ) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{boxed::Box, string::ToString};
    use alloy_primitives::B256;
    use evm2::{AnyError, block::InvalidTxError, registry::HandlerError};
    use rstest::rstest;

    #[derive(Debug, thiserror::Error)]
    #[error("invalid transaction")]
    struct InvalidTx;

    impl InvalidTxError for InvalidTx {
        fn as_any(&self) -> &(dyn core::any::Any + 'static) {
            self
        }
    }

    fn invalid(err: BlockValidationError) -> BlockExecutionError {
        err.into()
    }

    #[rstest]
    #[case::da_footprint(OpBlockExecutionError::TransactionDaFootprintAboveGasLimit {
        transaction_da_footprint: 2,
        available_block_da_footprint: 1,
    })]
    #[case::activation_block(OpBlockExecutionError::UnexpectedNonDepositTxInForkActivationBlock)]
    #[case::post_exec_payload(OpBlockExecutionError::InvalidPostExecPayload("reason".into()))]
    #[case::settlement(OpBlockExecutionError::PostExecSettlementUnderflow {
        address: Address::ZERO,
        delta: U256::from(1),
    })]
    fn op_errors_invalidate_the_payload(#[case] err: OpBlockExecutionError) {
        assert!(is_invalid_payload_error(&err.into()));
    }

    #[test]
    fn transaction_errors_invalidate_the_payload() {
        assert!(is_invalid_payload_error(&invalid(BlockValidationError::InvalidTx {
            hash: B256::ZERO,
            error: Box::new(InvalidTx),
        })));
        assert!(is_invalid_payload_error(&invalid(
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: 2,
                block_available_gas: 1,
            }
        )));
        assert!(is_invalid_payload_error(&invalid(BlockValidationError::BlockGasExceeded)));
    }

    /// Errors that the node, the block header or the chain configuration cause do not replace
    /// the block.
    #[test]
    fn other_errors_do_not_invalidate_the_payload() {
        let evm_error = || AnyError::new(HandlerError::NonceOverflow);
        for err in [
            invalid(BlockValidationError::EVM { hash: B256::ZERO, error: evm_error() }),
            invalid(BlockValidationError::IncrementBalanceFailed),
            invalid(BlockValidationError::MissingParentBeaconBlockRoot),
            invalid(BlockValidationError::CancunGenesisParentBeaconBlockRootNotZero {
                parent_beacon_block_root: B256::ZERO,
            }),
            invalid(BlockValidationError::BeaconRootContractCall {
                parent_beacon_block_root: Box::new(B256::ZERO),
                message: "failed".to_string(),
            }),
            invalid(BlockValidationError::BlockHashContractCall { message: "failed".to_string() }),
            invalid(BlockValidationError::DepositRequestDecode("failed".to_string())),
            invalid(BlockValidationError::msg("unclassified")),
            invalid(BlockValidationError::other(InvalidTx)),
            InternalBlockExecutionError::EVM { hash: B256::ZERO, error: evm_error() }.into(),
            BlockExecutionError::msg("database"),
            // An OP error is a reason of an invalid block only as a validation error.
            BlockExecutionError::other(OpBlockExecutionError::InvalidPostExecPayload(
                "reason".into(),
            )),
        ] {
            assert!(!is_invalid_payload_error(&err), "{err}");
        }
    }

    #[test]
    fn op_error_messages_are_stable() {
        assert_eq!(
            OpBlockExecutionError::TransactionDaFootprintAboveGasLimit {
                transaction_da_footprint: 2,
                available_block_da_footprint: 1,
            }
            .to_string(),
            "transaction DA footprint exceeds available block DA footprint. \
             transaction_da_footprint: 2, available_block_da_footprint: 1"
        );
        assert_eq!(
            OpBlockExecutionError::InvalidPostExecPayload("reason".into()).to_string(),
            "invalid post-exec payload: reason"
        );
    }
}

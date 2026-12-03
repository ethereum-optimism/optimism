use crate::interop_filter::InteropTxValidatorError;
use reth_transaction_pool::error::PoolTransactionError;
use std::any::Any;

/// Wrapper for [`InteropTxValidatorError`] to implement [`PoolTransactionError`] for it.
#[derive(thiserror::Error, Debug)]
pub enum InvalidCrossTx {
    /// Errors produced by interop filter validation.
    #[error(transparent)]
    ValidationError(#[from] InteropTxValidatorError),
    /// Error caused by a cross chain tx before the Lagoon hardfork (interop activation) is active
    #[error("cross chain tx is invalid before interop")]
    CrossChainTxPreInterop,
    /// Rejected because failsafe mode is active — all interop txs are blocked.
    #[error("interop failsafe is active")]
    FailsafeEnabled,
    /// Declares more accesses than
    /// [`MAX_ACCESS_ENTRIES`](crate::interop_filter::MAX_ACCESS_ENTRIES).
    #[error("more than {} interop access entries", crate::interop_filter::MAX_ACCESS_ENTRIES)]
    TooManyAccessEntries,
    /// Rejected after interop activation because this node has no interop filter
    /// (`--rollup.interop-http`) to check the tx's executing messages with.
    #[error("no interop filter configured to check cross chain txs")]
    NoInteropFilter,
}

impl InvalidCrossTx {
    /// Whether a validation verdict means the tx is definitively invalid and must be evicted.
    ///
    /// Distinct from [`is_bad_transaction`](Self::is_bad_transaction), which decides peer
    /// penalization. Only a decisive invalid verdict is evicted; transient or non-decisive results
    /// (quorum miss, timeout, data-unavailable, disagreement) are retained so an unreachable
    /// interop filter cannot drain the pool. Failsafe is handled by the whole-pool eviction.
    pub const fn is_definitive_invalid(&self) -> bool {
        match self {
            Self::CrossChainTxPreInterop | Self::TooManyAccessEntries | Self::NoInteropFilter => {
                true
            }
            Self::ValidationError(err) => err.is_definitive_invalid(),
            Self::FailsafeEnabled => false,
        }
    }
}

impl PoolTransactionError for InvalidCrossTx {
    fn is_bad_transaction(&self) -> bool {
        match self {
            Self::CrossChainTxPreInterop => true,
            // A local limit or configuration that peers may set differently.
            Self::ValidationError(_) |
            Self::FailsafeEnabled |
            Self::TooManyAccessEntries |
            Self::NoInteropFilter => false,
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The transaction's Jovian DA footprint (`estimated_da_size × daFootprintGasScalar`) exceeds the
/// gas limit of the blocks this node builds. That is the block gas limit, or `miner_setGasLimit` if
/// that is lower.
///
/// See <https://specs.optimism.io/protocol/jovian/exec-engine.html#da-footprint-block-limit>.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
#[error("transaction DA footprint {footprint} exceeds gas limit {gas_limit}")]
pub struct DaFootprintExceedsGasLimit {
    /// The transaction's DA footprint.
    pub footprint: u64,
    /// The gas limit it was checked against.
    pub gas_limit: u64,
}

impl PoolTransactionError for DaFootprintExceedsGasLimit {
    /// The limit may be this node's own `miner_setGasLimit`, which other nodes don't share, so a
    /// peer relaying the transaction isn't necessarily misbehaving. Don't penalize it.
    fn is_bad_transaction(&self) -> bool {
        false
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interop_filter::InteropTxValidatorError;
    use op_alloy_rpc_types::SuperchainDAError;
    use rstest::rstest;

    #[rstest]
    #[case::invalid_entry(
        InvalidCrossTx::ValidationError(InteropTxValidatorError::InvalidEntry(
            SuperchainDAError::ConflictingData,
        )),
        true,
        false
    )]
    #[case::rejected(
        InvalidCrossTx::ValidationError(InteropTxValidatorError::Rejected {
            code: -32602,
            message: "failed to parse access entry".to_string(),
        }),
        true,
        false
    )]
    #[case::pre_interop(InvalidCrossTx::CrossChainTxPreInterop, true, true)]
    #[case::too_many_entries(InvalidCrossTx::TooManyAccessEntries, true, false)]
    #[case::no_interop_filter(InvalidCrossTx::NoInteropFilter, true, false)]
    #[case::outer_failsafe(InvalidCrossTx::FailsafeEnabled, false, false)]
    #[case::quorum_not_reached(
        InvalidCrossTx::ValidationError(InteropTxValidatorError::QuorumNotReached {
            received: 1,
            required: 2,
            cause: crate::interop_filter::NoQuorumCause::FilterUnavailable,
        }),
        false,
        false
    )]
    #[case::data_unavailable(
        InvalidCrossTx::ValidationError(InteropTxValidatorError::DataUnavailable { code: -321401 }),
        false,
        false
    )]
    #[case::timeout(
        InvalidCrossTx::ValidationError(InteropTxValidatorError::Timeout(2)),
        false,
        false
    )]
    #[case::disagreement(
        InvalidCrossTx::ValidationError(InteropTxValidatorError::Disagreement {
            valid: 1,
            invalid: 1,
        }),
        false,
        false
    )]
    #[case::inner_failsafe(
        InvalidCrossTx::ValidationError(InteropTxValidatorError::FailsafeEnabled),
        false,
        false
    )]
    fn invalid_cross_tx_predicates(
        #[case] err: InvalidCrossTx,
        #[case] expected_definitive_invalid: bool,
        #[case] expected_bad_transaction: bool,
    ) {
        assert_eq!(err.is_definitive_invalid(), expected_definitive_invalid);
        assert_eq!(err.is_bad_transaction(), expected_bad_transaction);
    }
}

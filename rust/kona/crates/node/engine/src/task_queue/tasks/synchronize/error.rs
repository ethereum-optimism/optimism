//! Contains the error type for the forkchoice update that synchronizes the execution layer.

use crate::{EngineTaskError, FinalityViolation, task_queue::tasks::task::EngineTaskErrorSeverity};
use alloy_rpc_types_engine::PayloadStatusEnum;
use alloy_transport::{RpcError, TransportErrorKind};
use thiserror::Error;

/// An error that occurs when synchronizing the execution layer's forkchoice with the engine state.
#[derive(Debug, Error)]
pub enum SynchronizeTaskError {
    /// The forkchoice update call to the engine api failed.
    #[error("Forkchoice update engine api call failed due to an RPC error: {0}")]
    ForkchoiceUpdateFailed(RpcError<TransportErrorKind>),
    /// The safe or local-safe head would sit below the finalized head.
    #[error("The {label} head would sit below the finalized head: {violation}")]
    FinalizedAheadOfSafe {
        /// Which head: `local-safe` or `safe`.
        label: &'static str,
        /// How it would sit below the finalized head.
        violation: FinalityViolation,
    },
    /// The unsafe head would sit below the finalized head.
    #[error("Unsafe head {unsafe_head} would sit below finalized head {finalized}")]
    FinalizedAheadOfUnsafe {
        /// The number of the unsafe head.
        unsafe_head: u64,
        /// The number of the finalized head.
        finalized: u64,
    },
    /// The forkchoice state is invalid.
    #[error("Invalid forkchoice state")]
    InvalidForkchoiceState,
    /// The payload status is unexpected.
    #[error("Unexpected payload status: {0}")]
    UnexpectedPayloadStatus(PayloadStatusEnum),
}

impl EngineTaskError for SynchronizeTaskError {
    fn severity(&self) -> EngineTaskErrorSeverity {
        match self {
            Self::FinalizedAheadOfUnsafe { .. } => EngineTaskErrorSeverity::Critical,
            // A reset rebuilds the labels, so a label update that would break finality is
            // recoverable without stopping the node.
            Self::FinalizedAheadOfSafe { .. } |
            Self::InvalidForkchoiceState |
            Self::UnexpectedPayloadStatus(PayloadStatusEnum::Invalid { .. }) => {
                EngineTaskErrorSeverity::Reset
            }
            Self::ForkchoiceUpdateFailed(_) | Self::UnexpectedPayloadStatus(_) => {
                EngineTaskErrorSeverity::Temporary
            }
        }
    }
}

//! The errors of the `interop` namespace. A code of its own marks each error no retry against
//! the same node can fix; every other failure is an internal error or a plain `-32000` error,
//! which a retry may fix.

use crate::local_safe::HistoryError;
use jsonrpsee::types::{ErrorCode, ErrorObject};
use kona_engine::EngineClientError;
use kona_safedb::SafeDbError;

/// The node's execution layer answered data that is not a valid answer for the block asked for:
/// another block, receipts of another block, or a block that does not decode.
pub const INCONSISTENT_EXECUTION_LAYER_CODE: i32 = -32050;

/// The node runs without a safe head database, so it cannot tell which L1 block made a block
/// safe.
pub const SAFE_DB_NOT_ENABLED_CODE: i32 = -32051;

/// The node's safe head database has no record of when the block became safe: its history
/// starts above the block.
pub const HISTORY_UNAVAILABLE_CODE: i32 = -32052;

/// The error answered for a failed read of the execution layer.
pub(super) fn engine_error(error: &EngineClientError) -> ErrorObject<'static> {
    let code = match error {
        EngineClientError::BlockMismatch { .. } |
        EngineClientError::BlockInfoDecodeError(_) |
        EngineClientError::NoWithdrawalsRoot => INCONSISTENT_EXECUTION_LAYER_CODE,
        EngineClientError::RpcError(_) | EngineClientError::NoL2BlockFound(_) => {
            ErrorCode::InternalError.code()
        }
    };
    ErrorObject::owned(code, error.to_string(), None::<()>)
}

/// The error answered for a failed read of the local-safe history.
pub(super) fn history_error(error: HistoryError) -> ErrorObject<'static> {
    match &error {
        HistoryError::Engine { error: engine, .. } => {
            error!(%error, "Failed to read the output of a local-safe block");
            ErrorObject::owned(engine_error(engine).code(), error.to_string(), None::<()>)
        }
        HistoryError::SafeDb { error: database, .. } => {
            let code = match database {
                SafeDbError::NotEnabled => SAFE_DB_NOT_ENABLED_CODE,
                SafeDbError::L1AtSafeHeadUnavailable => HISTORY_UNAVAILABLE_CODE,
                _ => -32000,
            };
            ErrorObject::owned(code, error.to_string(), None::<()>)
        }
    }
}

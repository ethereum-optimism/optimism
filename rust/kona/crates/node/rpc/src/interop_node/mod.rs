//! Serves the `interop` namespace a node following a cross-chain verification authority serves
//! the authority: the node's epoch, its local-safe blocks with their executing messages, and the
//! initiating logs those messages name.

mod errors;
pub use errors::{
    HISTORY_UNAVAILABLE_CODE, INCONSISTENT_EXECUTION_LAYER_CODE, SAFE_DB_NOT_ENABLED_CODE,
};

mod server;
pub use server::InteropNodeRpc;

mod types;
pub use types::{
    BlockAtTimestampResponse, BlockRef, ExecutingMessageAt, ExecutingMessagesAtResponse,
    InitiatingLog, LocalSafeBlock, LogsAtResponse, MAX_EXECUTING_MESSAGES, MAX_LOG_INDEXES,
};

#[cfg(test)]
mod tests;

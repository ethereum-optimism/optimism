//! Serves the `interop` namespace a node following a cross-chain verification authority serves
//! the authority: the node's epoch, its local-safe blocks with their executing messages, and the
//! initiating logs those messages name.

mod server;
pub use server::InteropNodeRpc;

mod types;
pub use types::{
    BlockAtTimestampResponse, BlockRef, ExecutingMessageAt, ExecutingMessagesAtResponse,
    InitiatingLog, LocalSafeBlock, LogsAtResponse, MAX_EXECUTING_MESSAGES, MAX_LOG_INDEXES,
};

#[cfg(test)]
mod tests;

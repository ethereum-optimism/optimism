//! The server of the `interop` namespace a node serves a cross-chain verifier.

use crate::InteropNodeApiServer;
use alloy_primitives::B256;
use async_trait::async_trait;
use jsonrpsee::core::RpcResult;
use kona_engine::EngineState;
use tokio::sync::watch;

/// The server of [`InteropNodeApiServer`].
#[derive(Debug)]
pub struct InteropNodeRpc {
    engine_state: watch::Receiver<EngineState>,
}

impl InteropNodeRpc {
    /// Constructs a new [`InteropNodeRpc`].
    pub const fn new(engine_state: watch::Receiver<EngineState>) -> Self {
        Self { engine_state }
    }
}

#[async_trait]
impl InteropNodeApiServer for InteropNodeRpc {
    async fn applied_epoch(&self) -> RpcResult<Option<B256>> {
        Ok(self.engine_state.borrow().applied_epoch)
    }
}

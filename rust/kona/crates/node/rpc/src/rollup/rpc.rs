//! Implements the rollup client rpc endpoints. These endpoints serve data about the rollup state.
//!
//! Implemented in the op-node in <https://github.com/ethereum-optimism/optimism/blob/174e55f0a1e73b49b80a561fd3fedd4fea5770c6/op-service/sources/rollupclient.go#L16>

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::U64;
use async_trait::async_trait;
use jsonrpsee::{
    core::RpcResult,
    types::{ErrorCode, ErrorObject},
};
use kona_engine::{EngineQueryClient, EngineState};
use kona_genesis::{DependencySet, RollupConfig};
use kona_protocol::SyncStatus;
use kona_safedb::{SafeDb, SafeDbError};
use std::sync::Arc;
use tokio::sync::watch;

use crate::{
    L1StateReceiver, OutputResponse, RollupNodeApiServer, SafeHeadResponse,
    plain_error::plain_error, safe_db_error::safe_db_error,
};

/// `RollupRpc`
///
/// This is a server implementation of [`crate::RollupNodeApiServer`].
#[derive(Debug)]
pub struct RollupRpc {
    /// The application version.
    pub version: String,
    /// The rollup configuration.
    pub config: Arc<RollupConfig>,
    /// The interop dependency set, if the node runs with one.
    pub dependency_set: Option<Arc<DependencySet>>,
    /// The engine state published by the engine task queue.
    pub engine_state: watch::Receiver<EngineState>,
    /// The read-only L2 connection shared with the engine.
    pub l2: EngineQueryClient,
    /// The L1 blocks published by the L1 watcher and the derivation pipeline.
    pub l1_state: L1StateReceiver,
    /// The record of the L2 safe head reached as of each L1 block.
    pub safe_db: Option<Arc<dyn SafeDb>>,
}

impl RollupRpc {
    /// Constructs a new [`RollupRpc`] from the application version, configuration, state, and
    /// clients.
    pub const fn new(
        version: String,
        config: Arc<RollupConfig>,
        dependency_set: Option<Arc<DependencySet>>,
        engine_state: watch::Receiver<EngineState>,
        l2: EngineQueryClient,
        l1_state: L1StateReceiver,
        safe_db: Option<Arc<dyn SafeDb>>,
    ) -> Self {
        Self { version, config, dependency_set, engine_state, l2, l1_state, safe_db }
    }

    /// The latest published engine and L1 state. Like op-node's status tracker, it reads only
    /// what has been published, so it never waits on L1 or the execution layer.
    fn sync_status(&self) -> SyncStatus {
        let l2 = self.engine_state.borrow().sync_state;
        let l1 = &self.l1_state;
        // Zero-out the fields that can't be derived yet to follow op-node's behaviour.
        let finalized_l1 = l1.finalized_l1.borrow().unwrap_or_default();
        SyncStatus {
            current_l1: l1.current_l1.borrow().unwrap_or_default(),
            // A deprecated alias of `finalized_l1`, as in op-node.
            current_l1_finalized: finalized_l1,
            head_l1: l1.head_l1.borrow().unwrap_or_default(),
            safe_l1: l1.safe_l1.borrow().unwrap_or_default(),
            finalized_l1,
            unsafe_l2: l2.unsafe_head(),
            local_safe_l2: l2.local_safe_head(),
            safe_l2: l2.safe_head(),
            finalized_l2: l2.finalized_head(),
        }
    }
}

#[async_trait]
impl RollupNodeApiServer for RollupRpc {
    async fn op_output_at_block(&self, block_num: BlockNumberOrTag) -> RpcResult<OutputResponse> {
        // Read the status before the block, as op-node does, so the response never pairs a block
        // with a status taken after the block was read.
        let sync_status = self.sync_status();
        let (l2_block_info, output_root) = self
            .l2
            .output_at_block(block_num)
            .await
            .map_err(|_| ErrorObject::from(ErrorCode::InternalError))?;

        Ok(OutputResponse::from_v0(output_root, sync_status, l2_block_info))
    }

    async fn op_safe_head_at_l1_block(&self, block_number: U64) -> RpcResult<SafeHeadResponse> {
        let l1_block_number = block_number.to::<u64>();

        let record = self
            .safe_db
            .as_ref()
            .ok_or(SafeDbError::NotEnabled)
            .and_then(|database| database.safe_head_at_l1(l1_block_number))
            .map_err(|e| {
                safe_db_error(
                    e,
                    format_args!("failed to get safe head at l1 block {l1_block_number}"),
                )
            })?;
        Ok(SafeHeadResponse { l1_block: record.l1, safe_head: record.safe_head })
    }

    async fn op_sync_status(&self) -> RpcResult<SyncStatus> {
        Ok(self.sync_status())
    }

    async fn op_rollup_config(&self) -> RpcResult<RollupConfig> {
        Ok((*self.config).clone())
    }

    async fn op_dependency_set(&self) -> RpcResult<DependencySet> {
        // op-node answers ethereum.NotFound, which its server sends as a plain "not found" error.
        self.dependency_set.as_deref().cloned().ok_or_else(|| plain_error("not found"))
    }

    async fn op_version(&self) -> RpcResult<String> {
        Ok(self.version.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{BlockOutput, l2_block, rpc_block, unpublished_l1_state};
    use alloy_primitives::B256;
    use kona_engine::test_utils::{TestEngineStateBuilder, test_engine_client};
    use kona_protocol::{BlockInfo, L2BlockInfo, OutputRoot};
    use std::time::Duration;

    #[tokio::test]
    async fn reads_config_and_published_state() {
        let config = Arc::new(RollupConfig { block_time: 11, ..Default::default() });
        let (client, l1, l2) = test_engine_client(config.clone());
        let (state_tx, state_rx) = watch::channel(EngineState::default());
        let (current_tx, current_l1) = watch::channel(None);
        let (head_tx, head_l1) = watch::channel(None);
        let (safe_tx, safe_l1) = watch::channel(None);
        let (finalized_tx, finalized_l1) = watch::channel(None);
        let rpc = RollupRpc::new(
            "1.2.3-test".to_owned(),
            config.clone(),
            None,
            state_rx,
            client.query_client(),
            L1StateReceiver { current_l1, head_l1, safe_l1, finalized_l1 },
            None,
        );
        assert_eq!(rpc.op_rollup_config().await.unwrap(), *config);
        // Until anything is published, the L1 fields are zero, as in op-node.
        let status = rpc.op_sync_status().await.unwrap();
        assert_eq!(
            [
                status.current_l1,
                status.head_l1,
                status.safe_l1,
                status.finalized_l1,
                status.current_l1_finalized,
            ],
            [BlockInfo::default(); 5]
        );

        let head = L2BlockInfo {
            block_info: BlockInfo { number: 17, ..Default::default() },
            ..Default::default()
        };
        state_tx.send_replace(TestEngineStateBuilder::new().with_unsafe_head(head).build());
        let l1_block = |number| Some(BlockInfo { number, ..Default::default() });
        current_tx.send_replace(l1_block(40));
        head_tx.send_replace(l1_block(42));
        safe_tx.send_replace(l1_block(41));
        finalized_tx.send_replace(l1_block(39));

        let status = rpc.op_sync_status().await.unwrap();
        assert_eq!(status.unsafe_l2, head);
        assert_eq!(
            [
                status.current_l1.number,
                status.head_l1.number,
                status.safe_l1.number,
                status.finalized_l1.number,
                status.current_l1_finalized.number,
            ],
            [40, 42, 41, 39, 39]
        );
        l1.assert_finished();
        l2.assert_finished();
    }

    /// op-node reads the status before the block, so a block is never paired with a status taken
    /// after it was read, for example one whose safe head already covers a block that replaced it.
    #[tokio::test(start_paused = true)]
    async fn output_at_block_reads_the_status_before_the_block() {
        let config = Arc::new(RollupConfig::default());
        let (client, l1, l2) = test_engine_client(config.clone());
        let block = l2_block(3);
        let output = OutputRoot {
            block_hash: block.block_info.hash,
            bridge_storage_root: B256::with_last_byte(0x63),
            state_root: B256::with_last_byte(0x43),
        };
        l2.expect_with_delay(
            "eth_getBlockByNumber",
            rpc_block(BlockOutput { block, output }),
            Duration::from_secs(2),
        );
        l2.expect(
            "eth_getProof",
            alloy_rpc_types_eth::EIP1186AccountProofResponse {
                storage_hash: output.bridge_storage_root,
                ..Default::default()
            },
        );
        let state = |number| {
            TestEngineStateBuilder::new()
                .with_unsafe_head(L2BlockInfo {
                    block_info: BlockInfo { number, ..Default::default() },
                    ..Default::default()
                })
                .build()
        };
        let (state_tx, state_rx) = watch::channel(state(3));
        let rpc = Arc::new(RollupRpc::new(
            "1.2.3-test".to_owned(),
            config,
            None,
            state_rx,
            client.query_client(),
            unpublished_l1_state(),
            None,
        ));

        let call = tokio::spawn({
            let rpc = rpc.clone();
            async move { rpc.op_output_at_block(BlockNumberOrTag::Number(3)).await }
        });
        // The head moves on while the execution layer is still answering.
        tokio::time::sleep(Duration::from_secs(1)).await;
        state_tx.send_replace(state(4));
        let response = call.await.unwrap().unwrap();

        assert_eq!(response.block_ref.block_info.number, 3);
        assert_eq!(response.sync_status.unsafe_l2.block_info.number, 3);
        l1.assert_finished();
        l2.assert_finished();
    }

    #[tokio::test]
    async fn returns_configured_version() {
        let config = Arc::new(RollupConfig::default());
        let (client, l1, l2) = test_engine_client(config.clone());
        let (_, state_rx) = watch::channel(EngineState::default());
        let l1_state = unpublished_l1_state();

        for version in ["1.2.3-test", "0.0.0-dev"] {
            let rpc = RollupRpc::new(
                version.to_owned(),
                config.clone(),
                None,
                state_rx.clone(),
                client.query_client(),
                l1_state.clone(),
                None,
            );
            assert_eq!(rpc.op_version().await.unwrap(), version);
        }

        l1.assert_finished();
        l2.assert_finished();
    }

    /// A node with a dependency set serves it in the JSON op-node's rollup client decodes, with
    /// `null` for an unset expiry override; one without answers op-node's plain "not found".
    #[rstest::rstest]
    #[case::with_override(
        r#"{"dependencies":{"901":{},"902":{}},"overrideMessageExpiryWindow":3600}"#
    )]
    #[case::without_override(r#"{"dependencies":{"901":{}},"overrideMessageExpiryWindow":null}"#)]
    #[tokio::test]
    async fn serves_the_dependency_set_or_not_found(#[case] json: &str) {
        let config = Arc::new(RollupConfig::default());
        let (client, l1, l2) = test_engine_client(config.clone());
        let (_, state_rx) = watch::channel(EngineState::default());
        let l1_state = unpublished_l1_state();
        let dependency_set: DependencySet = serde_json::from_str(json).unwrap();
        let rpc = |dependency_set| {
            RollupRpc::new(
                "1.2.3-test".to_owned(),
                config.clone(),
                dependency_set,
                state_rx.clone(),
                client.query_client(),
                l1_state.clone(),
                None,
            )
        };

        let served = rpc(Some(Arc::new(dependency_set))).op_dependency_set().await.unwrap();
        assert_eq!(
            serde_json::to_value(served).unwrap(),
            serde_json::from_str::<serde_json::Value>(json).unwrap()
        );

        let error = rpc(None).op_dependency_set().await.unwrap_err();
        assert_eq!(
            (error.code(), error.message()),
            (crate::plain_error::PLAIN_ERROR_CODE, "not found")
        );

        l1.assert_finished();
        l2.assert_finished();
    }
}

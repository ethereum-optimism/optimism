//! Scripted RPC expectations over Alloy's mock transport.

use crate::{
    EngineClient,
    test_utils::{TestRpcBlock, test_rpc_block},
};
use alloy_json_rpc::{ErrorPayload, RequestPacket, ResponsePacket};
use alloy_network::Network;
use alloy_primitives::B256;
use alloy_provider::RootProvider;
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_engine::{
    ForkchoiceState, ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum,
};
use alloy_rpc_types_eth::{Block as EthBlock, Transaction as EthTransaction};
use alloy_transport::{
    TransportError, TransportErrorKind, TransportFut,
    mock::{Asserter, MockResponse, MockTransport},
};
use kona_genesis::RollupConfig;
use kona_providers_alloy::AlloyChainProvider;
use op_alloy_consensus::OpBlock;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tower::Service;

/// Builds an L1 provider over `provider` that trusts the RPC and caches a few blocks of each kind.
pub fn trusted_l1_provider(provider: RootProvider) -> AlloyChainProvider {
    const CACHE_SIZE: NonZeroUsize = NonZeroUsize::new(8).unwrap();
    AlloyChainProvider::new(provider, CACHE_SIZE, true)
}

/// Queues replies and checks the method and optional parameters of every outgoing RPC request.
/// Unexpected requests panic rather than silently satisfying a different operation's reply.
#[derive(Clone, Debug, Default)]
pub struct RpcMock {
    requests: Arc<Mutex<VecDeque<ExpectedRequest>>>,
}

#[derive(Debug)]
struct ExpectedRequest {
    method: &'static str,
    response: Option<MockResponse>,
    params: Option<Value>,
    delay: Duration,
}

impl RpcMock {
    /// Builds a real Alloy provider backed by this mock transport.
    pub fn provider<N: Network>(&self) -> RootProvider<N> {
        RootProvider::new(RpcClient::new(self.clone(), true))
    }

    /// Builds a trusting L1 provider backed by this mock transport.
    pub fn l1_provider(&self) -> AlloyChainProvider {
        trusted_l1_provider(self.provider())
    }

    /// Expects one call to `method` and returns the serialized response.
    pub fn expect(&self, method: &'static str, response: impl Serialize) {
        self.expect_with_delay(method, response, Duration::ZERO);
    }

    /// Expects a call with exact JSON parameters.
    pub fn expect_params(&self, method: &'static str, params: Value, response: impl Serialize) {
        self.push(
            method,
            Some(params),
            MockResponse::Success(serde_json::value::to_raw_value(&response).unwrap()),
            Duration::ZERO,
        );
    }

    /// Expects a full-block `eth_getBlockByNumber` call for `number` and answers it with `block`,
    /// or with null for `None`.
    pub fn expect_block_by_number(&self, number: u64, block: Option<TestRpcBlock>) {
        self.expect_params(
            "eth_getBlockByNumber",
            serde_json::json!([format!("{number:#x}"), true]),
            block,
        );
    }

    /// Expects a header-only `eth_getBlockByNumber` call for `number` and answers it with `block`,
    /// or with null for `None`.
    pub fn expect_block_header_by_number(&self, number: u64, block: Option<TestRpcBlock>) {
        self.expect_params(
            "eth_getBlockByNumber",
            serde_json::json!([format!("{number:#x}"), false]),
            block,
        );
    }

    /// Expects an `engine_forkchoiceUpdatedV3` call for `forkchoice` without payload attributes and
    /// answers it with `status`.
    pub fn expect_forkchoice_updated(
        &self,
        forkchoice: ForkchoiceState,
        status: PayloadStatusEnum,
    ) {
        self.expect_params(
            "engine_forkchoiceUpdatedV3",
            serde_json::json!([forkchoice, null]),
            ForkchoiceUpdated::new(PayloadStatus::from_status(status)),
        );
    }

    /// Expects a call and delays its response, for recovery tests using Tokio's paused clock.
    pub fn expect_with_delay(
        &self,
        method: &'static str,
        response: impl Serialize,
        delay: Duration,
    ) {
        self.push(
            method,
            None,
            MockResponse::Success(serde_json::value::to_raw_value(&response).unwrap()),
            delay,
        );
    }

    /// Expects a call that fails with a JSON-RPC error.
    pub fn expect_error(&self, method: &'static str) {
        self.push(
            method,
            None,
            MockResponse::Failure(ErrorPayload::internal_error_message(
                "injected RPC failure".into(),
            )),
            Duration::ZERO,
        );
    }

    /// Expects a call that fails with a specific JSON-RPC error code.
    pub fn expect_error_code(&self, method: &'static str, code: i64) {
        self.push(
            method,
            None,
            MockResponse::Failure(ErrorPayload {
                code,
                message: "injected RPC failure".into(),
                data: None,
            }),
            Duration::ZERO,
        );
    }

    /// Expects a call that fails before receiving a JSON-RPC response.
    pub fn expect_transport_error(&self, method: &'static str) {
        self.requests.lock().unwrap().push_back(ExpectedRequest {
            method,
            params: None,
            response: None,
            delay: Duration::ZERO,
        });
    }

    fn push(
        &self,
        method: &'static str,
        params: Option<Value>,
        response: MockResponse,
        delay: Duration,
    ) {
        self.requests.lock().unwrap().push_back(ExpectedRequest {
            method,
            params,
            response: Some(response),
            delay,
        });
    }

    /// Checks that the operation consumed every expected request.
    pub fn assert_finished(&self) {
        assert!(self.requests.lock().unwrap().is_empty(), "unconsumed RPC expectations");
    }
}

impl Service<RequestPacket> for RpcMock {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        let RequestPacket::Single(ref rpc) = request else {
            panic!("engine tests expect individual RPC requests");
        };
        let expected = self
            .requests
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected RPC request: {}", rpc.method()));
        assert_eq!(rpc.method(), expected.method, "wrong RPC method");
        if let Some(params) = expected.params {
            let actual: Value =
                serde_json::from_str(rpc.params().expect("request has parameters").get()).unwrap();
            assert_eq!(actual, params, "wrong RPC parameters for {}", expected.method);
        }
        let replies = Asserter::new();
        let Some(reply) = expected.response else {
            return Box::pin(async {
                Err(TransportErrorKind::custom_str("injected transport failure"))
            });
        };
        replies.push(reply);
        let response = MockTransport::new(replies).call(request);
        Box::pin(async move {
            if !expected.delay.is_zero() {
                tokio::time::sleep(expected.delay).await;
            }
            response.await
        })
    }
}

/// Creates the production client with separate scripted L1 and L2 transports.
pub fn test_engine_client(cfg: Arc<RollupConfig>) -> (EngineClient, RpcMock, RpcMock) {
    let l1 = RpcMock::default();
    let l2 = RpcMock::default();
    let client = EngineClient::new(l1.l1_provider(), l2.provider(), cfg);
    (client, l1, l2)
}

/// Expects the sync start a reset performs: the execution layer answering `block` for its
/// finalized, safe and latest blocks, the L1 head and canonical L1 lookup of its origin, and
/// `forkchoice` being sent.
///
/// `block` must be the default block at genesis, and the rollup config's L1 genesis hash must be
/// the default header's hash: the L1 genesis, the L2 genesis's origin, is then canonical. It is
/// also the L1 head.
pub fn expect_sync_start(
    l1: &RpcMock,
    l2: &RpcMock,
    block: &TestRpcBlock,
    forkchoice: ForkchoiceState,
) {
    for label in ["finalized", "safe", "latest"] {
        l2.expect_params("eth_getBlockByNumber", serde_json::json!([label, true]), block);
    }
    let mut l1_genesis = EthBlock::<EthTransaction>::default();
    l1_genesis.header.hash = l1_genesis.header.inner.hash_slow();
    for number in ["latest", "0x0"] {
        l1.expect_params("eth_getBlockByNumber", serde_json::json!([number, false]), &l1_genesis);
    }
    l2.expect_forkchoice_updated(forkchoice, PayloadStatusEnum::Valid);
}

/// Expects a sync-start walk: the execution layer answering `finalized` for its finalized block
/// and `latest` for its safe and latest blocks, then the L1 head and the canonical L1 block at the
/// height of `latest`'s L1 origin, and the parent lookups of the walk answered by `parents` in
/// order. The L1 head is at that origin. The canonical L1 block is `latest`'s L1 origin when
/// `l1_origin_is_canonical`, and another block otherwise, which the walk only tolerates when it
/// stops at `latest`, as at the finalized height.
pub fn expect_sync_start_walk(
    l1: &RpcMock,
    l2: &RpcMock,
    finalized: &OpBlock,
    latest: &OpBlock,
    l1_origin_is_canonical: bool,
    parents: &[&OpBlock],
) {
    expect_sync_start_walk_with_safe(
        l1,
        l2,
        finalized,
        latest,
        latest,
        l1_origin_is_canonical,
        parents,
    );
}

/// Like [`expect_sync_start_walk`], but with the execution layer answering `safe` for its safe
/// block.
pub fn expect_sync_start_walk_with_safe(
    l1: &RpcMock,
    l2: &RpcMock,
    finalized: &OpBlock,
    safe: &OpBlock,
    latest: &OpBlock,
    l1_origin_is_canonical: bool,
    parents: &[&OpBlock],
) {
    for (label, block) in [("finalized", finalized), ("safe", safe), ("latest", latest)] {
        l2.expect_params(
            "eth_getBlockByNumber",
            serde_json::json!([label, true]),
            test_rpc_block(block),
        );
    }
    let l1_origin = kona_protocol::L2BlockInfo::from_block_and_genesis(latest, &Default::default())
        .expect("test block carries an L1-info deposit")
        .l1_origin;
    let mut l1_block = EthBlock::<EthTransaction>::default();
    l1_block.header.inner.number = l1_origin.number;
    l1_block.header.hash =
        if l1_origin_is_canonical { l1_origin.hash } else { B256::repeat_byte(0x11) };
    for number in ["latest".to_string(), format!("{:#x}", l1_origin.number)] {
        l1.expect_params("eth_getBlockByNumber", serde_json::json!([number, false]), &l1_block);
    }
    for parent in parents {
        l2.expect("eth_getBlockByHash", test_rpc_block(parent));
    }
}

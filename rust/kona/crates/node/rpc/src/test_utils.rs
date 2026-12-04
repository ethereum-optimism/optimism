//! Doubles shared by the RPC server tests.

use crate::{L1State, L1WatcherQueries, L1WatcherQuerySender};
use alloy_primitives::B256;
use kona_genesis::RollupConfig;
use kona_protocol::{BlockInfo, L2BlockInfo, OutputRoot};
use std::sync::Arc;
use tokio::sync::mpsc;

/// The L2 genesis time of the test chain.
pub(crate) const GENESIS_TIME: u64 = 1_000;
/// The block time of the test chain.
const BLOCK_TIME: u64 = 2;

/// The timestamp of L2 block `number` on the test chain.
pub(crate) const fn timestamp_of(number: u64) -> u64 {
    GENESIS_TIME + BLOCK_TIME * number
}

/// A block and the output root the engine computes for it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockOutput {
    pub(crate) block: L2BlockInfo,
    pub(crate) output: OutputRoot,
}

pub(crate) fn query_client(config: Arc<RollupConfig>) -> kona_engine::EngineQueryClient {
    kona_engine::test_utils::test_engine_client(config).0.query_client()
}

/// A query client whose EL serves `output`'s block on the chain through `record`'s safe head,
/// for one successful read.
pub(crate) fn recorded_query_client(
    config: Arc<RollupConfig>,
    output: Option<BlockOutput>,
    record: Option<kona_safedb::SafeHeadRecord>,
) -> kona_engine::EngineQueryClient {
    recorded_transport(config, output, record).0
}

/// [`recorded_query_client`] with its EL transport, for a test to expect more reads.
pub(crate) fn recorded_transport(
    config: Arc<RollupConfig>,
    output: Option<BlockOutput>,
    record: Option<kona_safedb::SafeHeadRecord>,
) -> (kona_engine::EngineQueryClient, kona_engine::test_utils::RpcMock) {
    let (engine, _, transport) = kona_engine::test_utils::test_engine_client(config);
    expect_output_read(&transport, output, record);
    (engine.query_client(), transport)
}

/// Expects the read of `output`'s block on the chain through `record`'s safe head.
pub(crate) fn expect_output_read(
    transport: &kona_engine::test_utils::RpcMock,
    output: Option<BlockOutput>,
    record: Option<kona_safedb::SafeHeadRecord>,
) {
    expect_slow_output_read(transport, output, record, std::time::Duration::ZERO);
}

/// [`expect_output_read`] whose last request is answered after `delay`.
pub(crate) fn expect_slow_output_read(
    transport: &kona_engine::test_utils::RpcMock,
    output: Option<BlockOutput>,
    record: Option<kona_safedb::SafeHeadRecord>,
    delay: std::time::Duration,
) {
    if let (Some(output), Some(record)) = (output, record) {
        let target = rpc_block(output);
        let last_check = if record.safe_head.number == output.block.block_info.number {
            expect_canonical_check(transport, &target);
            transport.expect_params(
                "eth_getBlockByHash",
                serde_json::json!([record.safe_head.hash, true]),
                &target,
            );
            target.clone()
        } else {
            let recorded_head = fixture_rpc_block(record.safe_head.number);
            expect_canonical_check(transport, &recorded_head);
            transport.expect_params(
                "eth_getBlockByNumber",
                serde_json::json!([format!("0x{:x}", output.block.block_info.number), true]),
                &target,
            );
            recorded_head
        };
        expect_proof(transport, &target, output.output.bridge_storage_root);
        if delay.is_zero() {
            expect_canonical_check(transport, &last_check);
        } else {
            transport.expect_with_delay("eth_getBlockByNumber", &last_check, delay);
        }
    }
}

fn expect_canonical_check(
    transport: &kona_engine::test_utils::RpcMock,
    canonical: &alloy_rpc_types_eth::Block<op_alloy_rpc_types::Transaction>,
) {
    transport.expect_params(
        "eth_getBlockByNumber",
        serde_json::json!([format!("0x{:x}", canonical.header.number), false]),
        canonical,
    );
}

fn expect_proof(
    transport: &kona_engine::test_utils::RpcMock,
    block: &alloy_rpc_types_eth::Block<op_alloy_rpc_types::Transaction>,
    storage_root: B256,
) {
    transport.expect_params(
        "eth_getProof",
        serde_json::json!([
            kona_protocol::Predeploys::L2_TO_L1_MESSAGE_PASSER,
            [],
            block.header.hash
        ]),
        alloy_rpc_types_eth::EIP1186AccountProofResponse {
            storage_hash: storage_root,
            ..Default::default()
        },
    );
}

fn fixture_rpc_block(number: u64) -> alloy_rpc_types_eth::Block<op_alloy_rpc_types::Transaction> {
    rpc_block(BlockOutput {
        block: l2_block(number),
        output: OutputRoot {
            block_hash: l2_block(number).block_info.hash,
            bridge_storage_root: B256::with_last_byte(0x60 + number as u8),
            state_root: B256::with_last_byte(0x40 + number as u8),
        },
    })
}

pub(crate) fn rpc_block(
    output: BlockOutput,
) -> alloy_rpc_types_eth::Block<op_alloy_rpc_types::Transaction> {
    let header = alloy_consensus::Header {
        number: output.block.block_info.number,
        parent_hash: output.block.block_info.parent_hash,
        timestamp: output.block.block_info.timestamp,
        state_root: output.output.state_root,
        ..Default::default()
    };
    kona_engine::test_utils::rpc_l2_block(header, &Default::default())
}

/// A query sender whose L1 watcher reports `current_l1` and nothing else, for as long as the
/// test runtime lives.
pub(crate) fn l1_watcher_at(current_l1: Option<BlockInfo>) -> L1WatcherQuerySender {
    l1_watcher_answering(move || current_l1)
}

/// [`l1_watcher_at`] reporting what `current_l1` returns at each query.
pub(crate) fn l1_watcher_answering(
    mut current_l1: impl FnMut() -> Option<BlockInfo> + Send + 'static,
) -> L1WatcherQuerySender {
    let (sender, mut receiver) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(query) = receiver.recv().await {
            match query {
                L1WatcherQueries::L1State(reply) => {
                    let _ = reply.send(L1State {
                        current_l1: current_l1(),
                        current_l1_finalized: None,
                        head_l1: None,
                        safe_l1: None,
                        finalized_l1: None,
                    });
                }
                L1WatcherQueries::Config(reply) => {
                    let _ = reply.send(RollupConfig::default());
                }
            }
        }
    });
    sender
}

/// An L1 block whose hash encodes its number, so a wrong block is visible in a failure.
pub(crate) fn l1_block(number: u64) -> BlockInfo {
    BlockInfo { hash: B256::with_last_byte(number as u8), number, ..Default::default() }
}

pub(crate) fn l2_block(number: u64) -> L2BlockInfo {
    let header = l2_header(number);
    L2BlockInfo {
        block_info: BlockInfo {
            hash: header.hash_slow(),
            number,
            parent_hash: header.parent_hash,
            timestamp: header.timestamp,
        },
        ..Default::default()
    }
}

/// The header of [`l2_block`] `number`.
pub(crate) fn l2_header(number: u64) -> alloy_consensus::Header {
    let mut parent_hash = B256::ZERO;
    let mut header = alloy_consensus::Header::default();
    for height in 0..=number {
        header = alloy_consensus::Header {
            number: height,
            parent_hash,
            state_root: B256::with_last_byte(0x40 + height as u8),
            timestamp: timestamp_of(height),
            ..Default::default()
        };
        parent_hash = header.hash_slow();
    }
    header
}

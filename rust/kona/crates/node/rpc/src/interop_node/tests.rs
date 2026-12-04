//! Tests for [`InteropNodeRpc`].

use super::*;
use crate::{
    InteropNodeApiServer,
    test_utils::{
        BlockOutput, GENESIS_TIME, expect_output_read, expect_slow_output_read, l1_block,
        l1_watcher_answering, l1_watcher_at, l2_block, l2_header, recorded_transport, timestamp_of,
    },
};
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, Bytes, Log, LogData, U256};
use alloy_sol_types::SolEvent;
use jsonrpsee::types::ErrorCode;
use kona_engine::{
    EngineState, EngineSyncStateUpdate,
    test_utils::{RpcMock, rpc_block_with_hashes, rpc_receipt},
};
use kona_genesis::{Predeploys, RollupConfig};
use kona_interop::{ExecutingMessage, MessageIdentifier};
use kona_protocol::{L2BlockInfo, OutputRoot};
use kona_safedb::{SafeDatabase, SafeDb, SafeDbError, SafeHeadRecord};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::sync::watch;

const CHAIN_ID: u64 = 901;
const LOCAL_SAFE: u64 = 5;
const FINALIZED: u64 = 3;
const CURRENT_L1: u64 = 130;
const EPOCH: B256 = B256::repeat_byte(0xe1);

fn rollup_config() -> Arc<RollupConfig> {
    let mut config = RollupConfig {
        block_time: timestamp_of(1) - GENESIS_TIME,
        l2_chain_id: CHAIN_ID.into(),
        ..Default::default()
    };
    config.genesis.l2 = l2_block(0).block_info.id();
    config.genesis.l2_time = GENESIS_TIME;
    Arc::new(config)
}

/// The output the engine computes for [`l2_block`] `number`.
fn output(number: u64) -> BlockOutput {
    BlockOutput {
        block: l2_block(number),
        output: OutputRoot {
            state_root: B256::with_last_byte(0x40 + number as u8),
            bridge_storage_root: B256::with_last_byte(0x60 + number as u8),
            block_hash: l2_block(number).block_info.hash,
        },
    }
}

/// A block at the height of [`l2_block`] `number`, on its parent, with another state root, as a
/// deposits-only block replacing it is.
fn replacement(number: u64) -> BlockOutput {
    let header =
        alloy_consensus::Header { state_root: B256::repeat_byte(0x99), ..l2_header(number) };
    let block_info = kona_protocol::BlockInfo {
        hash: header.hash_slow(),
        number,
        parent_hash: header.parent_hash,
        timestamp: header.timestamp,
    };
    BlockOutput {
        block: L2BlockInfo { block_info, ..Default::default() },
        output: OutputRoot {
            state_root: header.state_root,
            bridge_storage_root: B256::repeat_byte(0x98),
            block_hash: block_info.hash,
        },
    }
}

fn engine_state(local_safe: L2BlockInfo, applied_epoch: Option<B256>) -> EngineState {
    let sync_state = EngineState::default().sync_state.apply_update(EngineSyncStateUpdate {
        unsafe_head: Some(local_safe),
        local_safe_head: Some(local_safe),
        safe_head: Some(l2_block(FINALIZED)),
        finalized_head: Some(l2_block(FINALIZED)),
    });
    EngineState { sync_state, el_sync_finished: true, applied_epoch, ..Default::default() }
}

/// A log of a block that declares no executing message.
fn plain_log(byte: u8) -> Log {
    Log {
        address: Address::repeat_byte(0x10 + byte),
        data: LogData::new_unchecked(vec![B256::repeat_byte(byte)], Bytes::from(vec![byte])),
    }
}

fn executing_message(log_index: u64) -> ExecutingMessage {
    ExecutingMessage {
        payloadHash: B256::repeat_byte(0x80 + log_index as u8),
        identifier: MessageIdentifier {
            origin: Address::repeat_byte(0x22),
            blockNumber: U256::from(2),
            logIndex: U256::from(log_index),
            timestamp: U256::from(timestamp_of(2)),
            chainId: U256::from(902),
        },
    }
}

fn executing_log(message: &ExecutingMessage) -> Log {
    Log { address: Predeploys::CROSS_L2_INBOX, data: ExecutingMessage::encode_log_data(message) }
}

/// The hash of transaction `index` of every test block.
fn transaction(index: usize) -> B256 {
    B256::with_last_byte(0xf0 + index as u8)
}

/// Expects the read of `block` by `by` and of its receipts, one per transaction, with the logs
/// `receipts`, each receipt of the block with hash `receipts_of`.
fn expect_logs_of(
    transport: &RpcMock,
    block: alloy_consensus::Header,
    by: (&'static str, serde_json::Value),
    receipts_of: B256,
    receipts: Vec<Vec<Log>>,
) {
    let transactions = (0..receipts.len()).map(transaction).collect();
    let hash = block.hash_slow();
    transport.expect_params(by.0, by.1, rpc_block_with_hashes(block, transactions));
    let receipts: Vec<_> = receipts
        .into_iter()
        .enumerate()
        .map(|(index, logs)| rpc_receipt(receipts_of, transaction(index), logs))
        .collect();
    transport.expect_params("eth_getBlockReceipts", json!([hash]), receipts);
}

/// Expects the read of `block`, by hash, and of its receipts with the logs `receipts`.
fn expect_logs(transport: &RpcMock, block: alloy_consensus::Header, receipts: Vec<Vec<Log>>) {
    let hash = block.hash_slow();
    expect_logs_of(transport, block, ("eth_getBlockByHash", json!([hash, false])), hash, receipts);
}

struct Node {
    rpc: InteropNodeRpc,
    transport: RpcMock,
    state: watch::Sender<EngineState>,
    _dir: TempDir,
}

/// A node under [`EPOCH`] whose local-safe head is `local_safe`, whose safe head database
/// recorded `recorded` blocks safe at the paired L1 blocks, and whose execution layer expects
/// the read of `read`'s output.
fn node(
    local_safe: L2BlockInfo,
    recorded: &[(L2BlockInfo, u64)],
    read: Option<BlockOutput>,
) -> Node {
    let dir = TempDir::new().unwrap();
    let database = SafeDatabase::new(dir.path()).unwrap();
    for &(block, l1) in recorded {
        database.safe_head_updated(block, l1_block(l1).id()).unwrap();
    }
    let read =
        read.map(|read| (read, database.l1_at_safe_head(read.block.block_info.number).unwrap()));
    node_with(local_safe, Some(Arc::new(database)), read, dir)
}

/// A node under [`EPOCH`] whose local-safe head is `local_safe`, with the safe head database
/// `safe_db` in `dir`, and whose execution layer expects the read of an output on the chain
/// through a record's safe head.
fn node_with(
    local_safe: L2BlockInfo,
    safe_db: Option<Arc<dyn SafeDb>>,
    read: Option<(BlockOutput, SafeHeadRecord)>,
    dir: TempDir,
) -> Node {
    let config = rollup_config();
    let (read, record) = read.unzip();
    let (query_client, transport) = recorded_transport(config.clone(), read, record);
    let (state, receiver) = watch::channel(engine_state(local_safe, Some(EPOCH)));
    let rpc = InteropNodeRpc::new(
        query_client,
        receiver,
        l1_watcher_at(Some(l1_block(CURRENT_L1))),
        config,
        safe_db,
    );
    Node { rpc, transport, state, _dir: dir }
}

/// Blocks 1, 3 and 5 became safe at L1 blocks 100, 110 and 120.
fn recorded() -> Vec<(L2BlockInfo, u64)> {
    vec![(l2_block(1), 100), (l2_block(3), 110), (l2_block(5), 120)]
}

/// A local-safe block without executing messages is answered with its header and the rest of what
/// its output root is built from, the L1 block that first made it safe, the node's epoch and the
/// L1 block derivation is at.
#[tokio::test]
async fn a_block_without_executing_messages_is_answered_with_its_output() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), Some(output(3)));
    expect_logs(&node.transport, l2_header(3), vec![vec![plain_log(0)]]);

    let response = node.rpc.block_at_timestamp(timestamp_of(3)).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(
        response,
        BlockAtTimestampResponse {
            applied_epoch: Some(EPOCH),
            current_l1: l1_block(CURRENT_L1).id(),
            block: Some(LocalSafeBlock {
                header: l2_header(3),
                message_passer_storage_root: output(3).output.bridge_storage_root,
                required_l1: l1_block(110).id(),
                executing_message_count: 0,
                executing_messages: vec![],
            }),
        }
    );
    assert_eq!(response.block.unwrap().output(), output(3).output);
}

/// Every executing message of a block is answered with the index of its log among all the
/// block's logs, over every receipt.
#[tokio::test]
async fn executing_messages_are_answered_with_their_log_index_in_the_block() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), Some(output(LOCAL_SAFE)));
    let (first, second) = (executing_message(0), executing_message(1));
    expect_logs(
        &node.transport,
        l2_header(LOCAL_SAFE),
        vec![
            vec![plain_log(0), executing_log(&first)],
            vec![],
            vec![plain_log(2), plain_log(3), executing_log(&second)],
        ],
    );

    let block = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap().block.unwrap();

    node.transport.assert_finished();
    assert_eq!(block.executing_message_count, 2);
    assert_eq!(
        block.executing_messages,
        vec![
            ExecutingMessageAt { log_index: 1, message: first },
            ExecutingMessageAt { log_index: 4, message: second },
        ]
    );
}

/// `count` executing messages, each naming another log.
fn many_executing_messages(count: u64) -> Vec<ExecutingMessage> {
    (0..count)
        .map(|log_index| ExecutingMessage {
            payloadHash: B256::left_padding_from(&log_index.to_be_bytes()),
            identifier: MessageIdentifier {
                logIndex: U256::from(log_index),
                ..executing_message(0).identifier
            },
        })
        .collect()
}

/// A block with more executing messages than one answer carries is answered with its first
/// page of them and their total count.
#[tokio::test]
async fn a_block_with_more_executing_messages_than_a_page_is_answered_with_the_first_page() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), Some(output(LOCAL_SAFE)));
    let messages = many_executing_messages(MAX_EXECUTING_MESSAGES as u64 + 1);
    expect_logs(
        &node.transport,
        l2_header(LOCAL_SAFE),
        vec![messages.iter().map(executing_log).collect()],
    );

    let block = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap().block.unwrap();

    node.transport.assert_finished();
    assert_eq!(block.executing_message_count, MAX_EXECUTING_MESSAGES as u64 + 1);
    let first_page: Vec<_> = (0..)
        .zip(&messages[..MAX_EXECUTING_MESSAGES])
        .map(|(log_index, message)| ExecutingMessageAt { log_index, message: message.clone() })
        .collect();
    assert_eq!(block.executing_messages, first_page);
}

/// The block read last is answered again from that read when named by its hash: the rest of its
/// executing messages, the logs its messages name, and the block at its timestamp once more,
/// whose output is still read against the node's view.
#[tokio::test]
async fn the_block_read_last_is_answered_by_its_hash_without_reading_its_receipts_again() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), Some(output(LOCAL_SAFE)));
    let messages = many_executing_messages(MAX_EXECUTING_MESSAGES as u64 + 1);
    let header = l2_header(LOCAL_SAFE);
    let hash = header.hash_slow();
    expect_logs(&node.transport, header, vec![messages.iter().map(executing_log).collect()]);
    let record = kona_safedb::SafeHeadRecord {
        l1: l1_block(120).id(),
        safe_head: l2_block(LOCAL_SAFE).block_info.id(),
    };
    expect_output_read(&node.transport, Some(output(LOCAL_SAFE)), Some(record));
    let last = MAX_EXECUTING_MESSAGES as u32;

    let first = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap();
    let rest = node.rpc.executing_messages_at(hash, last.into(), last.into()).await.unwrap();
    let logs = node.rpc.logs_at(BlockRef::Hash(hash), vec![last]).await.unwrap();
    let again = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(
        rest.executing_messages,
        vec![ExecutingMessageAt { log_index: last, message: messages[last as usize].clone() }]
    );
    assert_eq!(logs.logs.iter().map(|log| log.log_index).collect::<Vec<_>>(), vec![last]);
    assert_eq!(again, first);
}

/// A read whose caller gave up, as a request whose client timed out does, goes on to the end, so
/// the client asking again is answered from that read rather than read the receipts again.
#[tokio::test(start_paused = true)]
async fn a_read_whose_caller_gave_up_answers_the_next_request() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let header = l2_header(3);
    let hash = header.hash_slow();
    node.transport.expect_params(
        "eth_getBlockByHash",
        json!([hash, false]),
        rpc_block_with_hashes(header, vec![transaction(0)]),
    );
    node.transport.expect_with_delay(
        "eth_getBlockReceipts",
        vec![rpc_receipt(hash, transaction(0), vec![plain_log(0)])],
        Duration::from_secs(10),
    );

    let gave_up = tokio::time::timeout(
        Duration::from_secs(1),
        node.rpc.logs_at(BlockRef::Hash(hash), vec![0]),
    )
    .await;
    let logs = node.rpc.logs_at(BlockRef::Hash(hash), vec![0]).await.unwrap();

    node.transport.assert_finished();
    assert!(gave_up.is_err());
    assert_eq!(logs.logs, vec![initiating_log(0)]);
}

/// A block named by number is read again each time, as the execution layer's block at a height
/// can change.
#[tokio::test]
async fn a_block_named_by_number_is_read_again() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let hash = l2_block(3).block_info.hash;
    for _ in 0..2 {
        let by_number = ("eth_getBlockByNumber", json!(["0x3", false]));
        expect_logs_of(&node.transport, l2_header(3), by_number, hash, logs_of_block_3());
    }

    for _ in 0..2 {
        node.rpc.logs_at(BlockRef::Number(3), vec![1]).await.unwrap();
    }

    node.transport.assert_finished();
}

/// A page of a block's executing messages holds at most as many as asked for from the position
/// asked for on, each with its log index in the block, and the block's executing-message count.
#[rstest::rstest]
#[case::the_first_ones(0, 2, &[0, 1])]
#[case::up_to_the_last(1, 5, &[1, 2])]
#[case::none_beyond_the_last(3, 1, &[])]
#[case::none_far_beyond_the_last(u64::MAX, 1, &[])]
#[tokio::test]
async fn executing_messages_are_served_in_pages(
    #[case] from: u64,
    #[case] max: u64,
    #[case] expected: &[usize],
) {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let messages = many_executing_messages(3);
    let logs = vec![
        vec![plain_log(0), executing_log(&messages[0])],
        vec![],
        vec![executing_log(&messages[1]), plain_log(3), executing_log(&messages[2])],
    ];
    let log_indexes = [1, 2, 4];
    let hash = l2_block(3).block_info.hash;
    expect_logs(&node.transport, l2_header(3), logs);

    let response = node.rpc.executing_messages_at(hash, from, max).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(
        response,
        ExecutingMessagesAtResponse {
            number: 3,
            hash,
            executing_message_count: 3,
            executing_messages: expected
                .iter()
                .map(|&position| ExecutingMessageAt {
                    log_index: log_indexes[position],
                    message: messages[position].clone(),
                })
                .collect(),
        }
    );
}

/// A page larger than one answer carries is refused before anything is read.
#[tokio::test]
async fn a_page_larger_than_an_answer_carries_is_refused_without_a_read() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);

    let err = node
        .rpc
        .executing_messages_at(l2_block(3).block_info.hash, 0, MAX_EXECUTING_MESSAGES as u64 + 1)
        .await
        .unwrap_err();

    node.transport.assert_finished();
    assert_eq!(err.code(), ErrorCode::InvalidParams.code());
}

/// A block that replaced a denied one at its height is answered as the local-safe block it is,
/// with its own hash and output, and without the denied block's messages.
#[tokio::test]
async fn a_replacement_block_is_answered_as_the_local_safe_block_at_its_height() {
    let replacement = replacement(LOCAL_SAFE);
    let recorded = [(l2_block(3), 110), (replacement.block, 125)];
    let node = node(replacement.block, &recorded, Some(replacement));
    let header = alloy_consensus::Header {
        state_root: replacement.output.state_root,
        ..l2_header(LOCAL_SAFE)
    };
    expect_logs(&node.transport, header, vec![vec![]]);

    let block = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap().block.unwrap();

    node.transport.assert_finished();
    assert_eq!(block.id(), replacement.block.block_info.id());
    assert_eq!(block.output(), replacement.output);
    assert_eq!(block.required_l1, l1_block(125).id());
    assert_eq!(block.executing_messages, vec![]);
}

/// A timestamp above the local-safe head is answered with the epoch and the L1 block derivation
/// is at, without a block and without reading the execution layer.
#[tokio::test]
async fn a_timestamp_above_the_local_safe_head_has_no_block() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);

    let response = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE + 1)).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(
        response,
        BlockAtTimestampResponse {
            applied_epoch: Some(EPOCH),
            current_l1: l1_block(CURRENT_L1).id(),
            block: None,
        }
    );
}

/// Receipts the execution layer answers that are not the local-safe block's fail the read
/// rather than declare that block's messages, with the error no retry fixes.
#[tokio::test]
async fn receipts_not_of_the_block_are_not_answered() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), Some(output(3)));
    let header = l2_header(3);
    let by_hash = ("eth_getBlockByHash", json!([header.hash_slow(), false]));
    expect_logs_of(&node.transport, header, by_hash, B256::repeat_byte(0xbb), vec![vec![]]);

    let err = node.rpc.block_at_timestamp(timestamp_of(3)).await.unwrap_err();

    node.transport.assert_finished();
    assert_eq!(err.code(), INCONSISTENT_EXECUTION_LAYER_CODE);
}

/// A node without a safe head database cannot tell the L1 block of a block after genesis, and
/// says so with an error of its own.
#[tokio::test]
async fn a_node_without_a_safe_head_database_says_so() {
    let node = node_with(l2_block(LOCAL_SAFE), None, None, TempDir::new().unwrap());

    let err = node.rpc.block_at_timestamp(timestamp_of(3)).await.unwrap_err();

    node.transport.assert_finished();
    assert_eq!(err.code(), SAFE_DB_NOT_ENABLED_CODE);
}

/// A block below the safe head database's first record has no record any more, which the node
/// says with an error of its own.
#[tokio::test]
async fn a_block_below_the_recorded_history_says_so() {
    let node = node(l2_block(LOCAL_SAFE), &recorded()[1..], None);

    let err = node.rpc.block_at_timestamp(timestamp_of(1)).await.unwrap_err();

    node.transport.assert_finished();
    assert_eq!(err.code(), HISTORY_UNAVAILABLE_CODE);
}

/// A safe head database that has not recorded anything yet for its first `misses` lookups, as
/// when the engine has published a local-safe head that derivation has not recorded yet.
#[derive(Debug)]
struct Lagging {
    database: SafeDatabase,
    misses: AtomicUsize,
}

impl SafeDb for Lagging {
    fn safe_head_updated(
        &self,
        safe_head: L2BlockInfo,
        l1_head: BlockNumHash,
    ) -> Result<(), SafeDbError> {
        self.database.safe_head_updated(safe_head, l1_head)
    }

    fn safe_head_reset(&self, safe_head: L2BlockInfo) -> Result<(), SafeDbError> {
        self.database.safe_head_reset(safe_head)
    }

    fn safe_head_at_l1(&self, l1_block_num: u64) -> Result<SafeHeadRecord, SafeDbError> {
        self.database.safe_head_at_l1(l1_block_num)
    }

    fn first_entry(&self) -> Result<SafeHeadRecord, SafeDbError> {
        self.database.first_entry()
    }

    fn last_entry(&self) -> Result<SafeHeadRecord, SafeDbError> {
        self.database.last_entry()
    }

    fn l1_at_safe_head(&self, target_l2_num: u64) -> Result<SafeHeadRecord, SafeDbError> {
        let misses = self.misses.load(Ordering::SeqCst);
        if misses > 0 {
            self.misses.store(misses - 1, Ordering::SeqCst);
            return Err(SafeDbError::L1AtSafeHeadNotFound);
        }
        self.database.l1_at_safe_head(target_l2_num)
    }

    fn clear(&self) -> Result<(), SafeDbError> {
        self.database.clear()
    }
}

/// A local-safe head the safe head database has not recorded yet is read again until it has,
/// rather than answered with the database's error.
#[tokio::test]
async fn a_local_safe_head_not_recorded_yet_is_read_again() {
    let dir = TempDir::new().unwrap();
    let database = SafeDatabase::new(dir.path()).unwrap();
    for (block, l1) in recorded() {
        database.safe_head_updated(block, l1_block(l1).id()).unwrap();
    }
    let record = database.l1_at_safe_head(LOCAL_SAFE).unwrap();
    let lagging = Lagging { database, misses: AtomicUsize::new(server::MAX_READ_ATTEMPTS - 1) };
    let node = node_with(
        l2_block(LOCAL_SAFE),
        Some(Arc::new(lagging)),
        Some((output(LOCAL_SAFE), record)),
        dir,
    );
    expect_logs(&node.transport, l2_header(LOCAL_SAFE), vec![vec![]]);

    let response = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(response.block.unwrap().header, l2_header(LOCAL_SAFE));
}

/// An undo during the read moves the epoch and the local-safe head together, so the read is
/// done again against the new view: the answer never pairs the block read under the old epoch
/// with the new one. Here the undo moved local-safe below the block, which then has none.
#[tokio::test(start_paused = true)]
async fn an_undo_during_the_read_is_answered_from_the_view_after_it() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), Some(output(LOCAL_SAFE)));
    let header = l2_header(LOCAL_SAFE);
    let hash = header.hash_slow();
    node.transport.expect_params(
        "eth_getBlockByHash",
        json!([hash, false]),
        rpc_block_with_hashes(header, vec![transaction(0)]),
    );
    node.transport.expect_with_delay(
        "eth_getBlockReceipts",
        vec![rpc_receipt(hash, transaction(0), vec![])],
        Duration::from_secs(1),
    );
    let undone_epoch = B256::repeat_byte(0xe2);
    let state = node.state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        state.send_replace(engine_state(l2_block(FINALIZED), Some(undone_epoch)));
    });

    let response = node.rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(
        response,
        BlockAtTimestampResponse {
            applied_epoch: Some(undone_epoch),
            current_l1: l1_block(CURRENT_L1).id(),
            block: None,
        }
    );
}

/// An undo right after the read of derivation's L1 block, and before the view, clears that L1
/// block as it publishes the undone view. The read is done again, so the answer never pairs the
/// new epoch with derivation's L1 block from before the undo.
#[tokio::test]
async fn an_undo_after_reading_derivations_l1_block_is_not_answered_with_it() {
    let undone_epoch = B256::repeat_byte(0xe2);
    let (state, receiver) = watch::channel(engine_state(l2_block(LOCAL_SAFE), Some(EPOCH)));
    let mut origin = Some(l1_block(CURRENT_L1));
    // The undo lands as the first answer is on its way.
    let l1_watcher = l1_watcher_answering(move || {
        let current_l1 = origin;
        if origin.take().is_some() {
            state.send_replace(engine_state(l2_block(FINALIZED), Some(undone_epoch)));
        }
        current_l1
    });
    let config = rollup_config();
    let (query_client, transport) = recorded_transport(config.clone(), None, None);
    let rpc = InteropNodeRpc::new(query_client, receiver, l1_watcher, config, None);

    let response = rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE)).await.unwrap();

    transport.assert_finished();
    assert_eq!(
        response,
        BlockAtTimestampResponse {
            applied_epoch: Some(undone_epoch),
            current_l1: BlockNumHash::default(),
            block: None,
        }
    );
}

/// Derivation's L1 block moving on during the read, as while a node catches up through L1 blocks
/// without batches, leaves the claim of the first read true, so that read is answered. One moving
/// back has the read done again.
#[rstest::rstest]
#[case::moving_on(CURRENT_L1 + 5, CURRENT_L1)]
#[case::moving_back(CURRENT_L1 - 5, CURRENT_L1 - 5)]
#[tokio::test]
async fn derivations_l1_block_moving_during_the_read(#[case] moved_to: u64, #[case] answered: u64) {
    let (_state, receiver) = watch::channel(engine_state(l2_block(LOCAL_SAFE), Some(EPOCH)));
    let mut reads = 0;
    let l1_watcher = l1_watcher_answering(move || {
        reads += 1;
        Some(l1_block(if reads == 1 { CURRENT_L1 } else { moved_to }))
    });
    let config = rollup_config();
    let (query_client, transport) = recorded_transport(config.clone(), None, None);
    let rpc = InteropNodeRpc::new(query_client, receiver, l1_watcher, config, None);

    let response = rpc.block_at_timestamp(timestamp_of(LOCAL_SAFE + 1)).await.unwrap();

    transport.assert_finished();
    assert_eq!(
        response,
        BlockAtTimestampResponse {
            applied_epoch: Some(EPOCH),
            current_l1: l1_block(answered).id(),
            block: None,
        }
    );
}

/// A node whose epoch changes during every read answers an error to retry, never an answer
/// mixing two views.
#[tokio::test(start_paused = true)]
async fn a_view_that_keeps_changing_is_answered_with_an_error_to_retry() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let record = kona_safedb::SafeHeadRecord {
        l1: l1_block(110).id(),
        safe_head: l2_block(3).block_info.id(),
    };
    let header = l2_header(3);
    let hash = header.hash_slow();
    // Every read takes a second: the first one to read the block's receipts, the later ones to
    // read its output, as the block read last is not read again.
    expect_output_read(&node.transport, Some(output(3)), Some(record));
    node.transport.expect_params(
        "eth_getBlockByHash",
        json!([hash, false]),
        rpc_block_with_hashes(header, vec![]),
    );
    node.transport.expect_with_delay(
        "eth_getBlockReceipts",
        Vec::<op_alloy_rpc_types::OpTransactionReceipt>::new(),
        Duration::from_secs(1),
    );
    for _ in 0..2 {
        expect_slow_output_read(
            &node.transport,
            Some(output(3)),
            Some(record),
            Duration::from_secs(1),
        );
    }
    // A new epoch half way through each read.
    let state = node.state.clone();
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + Duration::from_millis(500);
        let mut ticks = tokio::time::interval_at(start, Duration::from_secs(1));
        for byte in 1..=3 {
            ticks.tick().await;
            state.send_modify(|state| state.applied_epoch = Some(B256::repeat_byte(byte)));
        }
    });

    let err = node.rpc.block_at_timestamp(timestamp_of(3)).await.unwrap_err();

    node.transport.assert_finished();
    assert_eq!(err.code(), -32000);
}

/// The record of block 3 in [`recorded`].
fn record_of_block_3() -> SafeHeadRecord {
    SafeHeadRecord { l1: l1_block(110).id(), safe_head: l2_block(3).block_info.id() }
}

/// A local-safe head that moves during the read under the same epoch, as derivation goes on, has
/// the read done again against the new view: the block's output is read again, its logs come
/// from the read before.
#[tokio::test(start_paused = true)]
async fn a_local_safe_head_moving_during_the_read_has_it_done_again() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let header = l2_header(3);
    let hash = header.hash_slow();
    expect_output_read(&node.transport, Some(output(3)), Some(record_of_block_3()));
    node.transport.expect_params(
        "eth_getBlockByHash",
        json!([hash, false]),
        rpc_block_with_hashes(header, vec![transaction(0)]),
    );
    node.transport.expect_with_delay(
        "eth_getBlockReceipts",
        vec![rpc_receipt(hash, transaction(0), vec![])],
        Duration::from_secs(1),
    );
    expect_output_read(&node.transport, Some(output(3)), Some(record_of_block_3()));
    let state = node.state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        state.send_modify(|state| {
            state.sync_state = state.sync_state.apply_update(EngineSyncStateUpdate {
                local_safe_head: Some(l2_block(LOCAL_SAFE + 1)),
                ..Default::default()
            });
        });
    });

    let response = node.rpc.block_at_timestamp(timestamp_of(3)).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(response.applied_epoch, Some(EPOCH));
    assert_eq!(response.block.unwrap().header, l2_header(3));
}

/// A local-safe block the execution layer no longer has, as after a reorg of its chain during
/// the read, has the read done again.
#[tokio::test]
async fn a_local_safe_block_the_execution_layer_lost_is_read_again() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), Some(output(3)));
    node.transport.expect_params(
        "eth_getBlockByHash",
        json!([l2_block(3).block_info.hash, false]),
        None::<kona_engine::test_utils::TestRpcBlock>,
    );
    expect_output_read(&node.transport, Some(output(3)), Some(record_of_block_3()));
    expect_logs(&node.transport, l2_header(3), vec![vec![]]);

    let response = node.rpc.block_at_timestamp(timestamp_of(3)).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(response.block.unwrap().header, l2_header(3));
}

/// A timestamp before genesis names no block.
#[tokio::test]
async fn a_timestamp_before_genesis_is_refused() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);

    let err = node.rpc.block_at_timestamp(GENESIS_TIME - 1).await.unwrap_err();

    assert_eq!(err.code(), ErrorCode::InvalidParams.code());
}

fn logs_of_block_3() -> Vec<Vec<Log>> {
    vec![vec![plain_log(0), plain_log(1)], vec![], vec![plain_log(2), plain_log(3), plain_log(4)]]
}

fn initiating_log(log_index: u32) -> InitiatingLog {
    let log = plain_log(log_index as u8);
    InitiatingLog { log_index, origin: log.address, payload_hash: kona_interop::payload_hash(&log) }
}

/// The logs asked for are answered by ascending index, each once, with the block that was read
/// and its log count. An index at or beyond the log count names no log and is left out.
#[rstest::rstest]
#[case::by_hash(BlockRef::Hash(l2_block(3).block_info.hash), ("eth_getBlockByHash", json!([l2_block(3).block_info.hash, false])))]
#[case::by_number(BlockRef::Number(3), ("eth_getBlockByNumber", json!(["0x3", false])))]
#[tokio::test]
async fn the_logs_asked_for_are_answered_with_the_block_and_its_log_count(
    #[case] block: BlockRef,
    #[case] by: (&'static str, serde_json::Value),
) {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let hash = l2_block(3).block_info.hash;
    expect_logs_of(&node.transport, l2_header(3), by, hash, logs_of_block_3());

    let response = node.rpc.logs_at(block, vec![4, 1, 5, 1, u32::MAX]).await.unwrap();

    node.transport.assert_finished();
    assert_eq!(
        response,
        LogsAtResponse {
            header: l2_header(3),
            log_count: 5,
            logs: vec![initiating_log(1), initiating_log(4)],
        }
    );
}

/// More indexes than a request may name are refused before anything is read.
#[tokio::test]
async fn too_many_indexes_are_refused_without_a_read() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);

    let err = node
        .rpc
        .logs_at(BlockRef::Number(3), (0..=MAX_LOG_INDEXES as u32).collect())
        .await
        .unwrap_err();

    node.transport.assert_finished();
    assert_eq!(err.code(), ErrorCode::InvalidParams.code());
}

/// Receipts that are not the block's fail the lookup rather than answer another block's logs.
#[tokio::test]
async fn receipts_not_of_the_looked_up_block_fail_the_lookup() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let hash = l2_block(3).block_info.hash;
    let by_hash = ("eth_getBlockByHash", json!([hash, false]));
    expect_logs_of(
        &node.transport,
        l2_header(3),
        by_hash,
        B256::repeat_byte(0xbb),
        logs_of_block_3(),
    );

    let err = node.rpc.logs_at(BlockRef::Hash(hash), vec![1]).await.unwrap_err();

    node.transport.assert_finished();
    assert_eq!(err.code(), INCONSISTENT_EXECUTION_LAYER_CODE);
}

/// A block the execution layer does not have is answered as not found, for its logs and for its
/// executing messages.
#[tokio::test]
async fn an_unknown_block_is_not_found() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    let hash = B256::repeat_byte(0xcc);
    for _ in 0..2 {
        node.transport.expect_params(
            "eth_getBlockByHash",
            json!([hash, false]),
            None::<kona_engine::test_utils::TestRpcBlock>,
        );
    }

    let logs = node.rpc.logs_at(BlockRef::Hash(hash), vec![1]).await.unwrap_err();
    let messages = node.rpc.executing_messages_at(hash, 0, 1).await.unwrap_err();

    node.transport.assert_finished();
    assert_eq!((logs.code(), messages.code()), (-32000, -32000));
}

/// The epoch the engine published is the one served.
#[tokio::test]
async fn the_applied_epoch_is_the_engines() {
    let node = node(l2_block(LOCAL_SAFE), &recorded(), None);
    assert_eq!(node.rpc.applied_epoch().await.unwrap(), Some(EPOCH));

    node.state.send_modify(|state| state.applied_epoch = None);

    assert_eq!(node.rpc.applied_epoch().await.unwrap(), None);
}

//! The server of the `interop` namespace a node serves a cross-chain verifier.

use super::{
    BlockAtTimestampResponse, BlockRef, ExecutingMessageAt, ExecutingMessagesAtResponse,
    InitiatingLog, LocalSafeBlock, LogsAtResponse, MAX_EXECUTING_MESSAGES, MAX_LOG_INDEXES,
    errors::{engine_error, history_error},
};
use crate::{
    InteropNodeApiServer, L1State, L1WatcherQuerySender,
    local_safe::{LocalSafeHistory, LocalSafeOutput},
};
use alloy_consensus::{Header, Sealed};
use alloy_eips::{BlockId, BlockNumHash};
use alloy_primitives::{B256, Log};
use async_trait::async_trait;
use jsonrpsee::{
    core::RpcResult,
    types::{ErrorCode, ErrorObject},
};
use kona_engine::{BlockLogs, EngineClientError, EngineQueryClient, EngineState, EngineSyncState};
use kona_genesis::RollupConfig;
use kona_safedb::SafeDb;
use std::sync::Arc;
use tokio::sync::{Mutex, watch};

/// How often a read is tried before the node answers that its view kept changing.
pub(super) const MAX_READ_ATTEMPTS: usize = 3;

/// The server of [`InteropNodeApiServer`].
#[derive(Debug)]
pub struct InteropNodeRpc {
    engine_state: watch::Receiver<EngineState>,
    l1_watcher_sender: L1WatcherQuerySender,
    rollup_config: Arc<RollupConfig>,
    history: LocalSafeHistory,
    /// The block read last. A verifier reads a block's further pages of executing messages, or
    /// of the logs its messages name, right after the block's first read; they are answered from
    /// it rather than from the block's receipts again. The lock is held during a read, so a
    /// request for the block being read waits for that read.
    last_read: Arc<Mutex<Option<Arc<ReadBlock>>>>,
}

/// A block's header with the logs of its receipts and the executing messages they declare.
#[derive(Debug)]
struct ReadBlock {
    header: Sealed<Header>,
    logs: Vec<Log>,
    executing_messages: Vec<ExecutingMessageAt>,
}

impl InteropNodeRpc {
    /// Constructs a new [`InteropNodeRpc`].
    pub fn new(
        engine_client: EngineQueryClient,
        engine_state: watch::Receiver<EngineState>,
        l1_watcher_sender: L1WatcherQuerySender,
        rollup_config: Arc<RollupConfig>,
        safe_db: Option<Arc<dyn SafeDb>>,
    ) -> Self {
        let history = LocalSafeHistory::new(engine_client, rollup_config.clone(), safe_db);
        Self { engine_state, l1_watcher_sender, rollup_config, history, last_read: Arc::default() }
    }

    async fn current_l1(&self) -> RpcResult<BlockNumHash> {
        let l1_state = L1State::query(&self.l1_watcher_sender).await?;
        Ok(l1_state.current_l1.map(|block| block.id()).unwrap_or_default())
    }

    /// Local-safe block `number` with its executing messages, read once against `sync`. `None`
    /// when the read does not hold together, see [`LocalSafeHistory::read`].
    async fn local_safe_block(
        &self,
        number: u64,
        sync: &EngineSyncState,
    ) -> RpcResult<Option<LocalSafeBlock>> {
        let Some(LocalSafeOutput { block, output, required_l1 }) =
            self.history.read(number, sync).await.map_err(history_error)?
        else {
            return Ok(None);
        };
        let Some(read) = self.read_block(BlockRef::Hash(block.block_info.hash)).await? else {
            warn!(block = ?block.block_info.id(), "Execution layer no longer has a local-safe block");
            return Ok(None);
        };
        let first_page = read.executing_messages.len().min(MAX_EXECUTING_MESSAGES);
        Ok(Some(LocalSafeBlock {
            header: read.header.inner().clone(),
            message_passer_storage_root: output.bridge_storage_root,
            required_l1,
            executing_message_count: read.executing_messages.len() as u64,
            executing_messages: read.executing_messages[..first_page].to_vec(),
        }))
    }

    /// Block `block` with its logs and executing messages, or `None` if the execution layer does
    /// not have it. A block named by the hash of the block read last is answered from that read,
    /// as a block's logs never change.
    ///
    /// The read runs in a task of its own and goes on when the caller gives up, as a request
    /// whose client timed out does: a block whose receipts take longer to read than the client
    /// waits is read once, and answered from that read when the client asks again.
    async fn read_block(&self, block: BlockRef) -> RpcResult<Option<Arc<ReadBlock>>> {
        let mut last_read = self.last_read.clone().lock_owned().await;
        let id = match block {
            BlockRef::Hash(hash) => {
                if let Some(last) = last_read.as_ref().filter(|last| last.header.hash() == hash) {
                    return Ok(Some(last.clone()));
                }
                BlockId::hash(hash)
            }
            BlockRef::Number(number) => BlockId::number(number),
        };
        let engine_client = self.history.engine_client().clone();
        let read = tokio::spawn(async move {
            let Some(BlockLogs { header, logs }) =
                engine_client.block_logs(id).await.map_err(|error| read_error(block, error))?
            else {
                return Ok(None);
            };
            let executing_messages = executing_messages(&logs);
            let read = Arc::new(ReadBlock { header, logs, executing_messages });
            *last_read = Some(read.clone());
            Ok(Some(read))
        });
        read.await.map_err(|error| {
            error!(?block, %error, "The read of a block and its receipts failed");
            ErrorObject::from(ErrorCode::InternalError)
        })?
    }

    /// [`Self::read_block`] of a block the execution layer must have.
    async fn existing_block(&self, block: BlockRef) -> RpcResult<Arc<ReadBlock>> {
        self.read_block(block).await?.ok_or_else(|| {
            ErrorObject::owned(-32000, format!("block {block:?} not found"), None::<()>)
        })
    }
}

/// The executing messages `logs` declare, in log order.
fn executing_messages(logs: &[Log]) -> Vec<ExecutingMessageAt> {
    kona_interop::indexed_executing_messages(logs)
        .map(|(log_index, message)| ExecutingMessageAt { log_index, message })
        .collect()
}

/// The error answered for a failed read of `block`.
fn read_error(block: BlockRef, error: EngineClientError) -> ErrorObject<'static> {
    error!(?block, %error, "Failed to read a block and its receipts");
    engine_error(&error)
}

#[async_trait]
impl InteropNodeApiServer for InteropNodeRpc {
    async fn applied_epoch(&self) -> RpcResult<Option<B256>> {
        Ok(self.engine_state.borrow().applied_epoch)
    }

    async fn block_at_timestamp(&self, timestamp: u64) -> RpcResult<BlockAtTimestampResponse> {
        let config = &self.rollup_config;
        if timestamp < config.genesis.l2_time {
            return Err(ErrorObject::owned(
                ErrorCode::InvalidParams.code(),
                format!(
                    "timestamp {timestamp} precedes the L2 genesis time {}",
                    config.genesis.l2_time
                ),
                None::<()>,
            ));
        }
        let number = config.block_number_from_timestamp(timestamp);
        for attempt in 1..=MAX_READ_ATTEMPTS {
            // Derivation is at the L1 block before the view is taken, so a block not local-safe
            // in the view was not derived from the L1 blocks below it, as long as derivation only
            // moved forward since. An undo moves it back: the engine clears derivation's L1 block
            // as it publishes the undone view, and derivation sets it again once reset to that
            // view. So the L1 block is read again after the view, and an answer needs both reads
            // to agree.
            let current_l1 = self.current_l1().await?;
            let view = *self.engine_state.borrow();
            let block = if number > view.sync_state.local_safe_head().block_info.number {
                None
            } else if let Some(block) = self.local_safe_block(number, &view.sync_state).await? {
                Some(block)
            } else {
                warn!(attempt, timestamp, "Local-safe history changed during the read; retrying");
                continue;
            };
            // An undo moves the epoch and the local-safe head in one engine state update, so an
            // unchanged pair means the whole answer is of one view.
            let now = *self.engine_state.borrow();
            if now.applied_epoch == view.applied_epoch &&
                now.sync_state.local_safe_head() == view.sync_state.local_safe_head() &&
                self.current_l1().await? == current_l1
            {
                return Ok(BlockAtTimestampResponse {
                    applied_epoch: view.applied_epoch,
                    current_l1,
                    block,
                });
            }
            warn!(
                attempt,
                timestamp,
                "The epoch, the local-safe head or derivation's L1 block changed during the read; retrying"
            );
        }
        error!(
            attempts = MAX_READ_ATTEMPTS,
            timestamp, "Unable to read the block at a timestamp from one view"
        );
        Err(ErrorObject::owned(
            -32000,
            "the node's view changed during the query; retry",
            None::<()>,
        ))
    }

    async fn executing_messages_at(
        &self,
        block_hash: B256,
        from: u64,
        max: u64,
    ) -> RpcResult<ExecutingMessagesAtResponse> {
        if max > MAX_EXECUTING_MESSAGES as u64 {
            return Err(ErrorObject::owned(
                ErrorCode::InvalidParams.code(),
                format!("{max} executing messages, at most {MAX_EXECUTING_MESSAGES} are served"),
                None::<()>,
            ));
        }
        let read = self.existing_block(BlockRef::Hash(block_hash)).await?;
        let executing_messages = read
            .executing_messages
            .iter()
            .skip(usize::try_from(from).unwrap_or(usize::MAX))
            .take(max as usize)
            .cloned()
            .collect();
        Ok(ExecutingMessagesAtResponse {
            number: read.header.number,
            hash: read.header.hash(),
            executing_message_count: read.executing_messages.len() as u64,
            executing_messages,
        })
    }

    async fn logs_at(&self, block: BlockRef, mut indexes: Vec<u32>) -> RpcResult<LogsAtResponse> {
        if indexes.len() > MAX_LOG_INDEXES {
            return Err(ErrorObject::owned(
                ErrorCode::InvalidParams.code(),
                format!("{} log indexes, at most {MAX_LOG_INDEXES} are served", indexes.len()),
                None::<()>,
            ));
        }
        let read = self.existing_block(block).await?;
        indexes.sort_unstable();
        indexes.dedup();
        let logs = indexes
            .into_iter()
            .filter_map(|log_index| {
                let log = read.logs.get(usize::try_from(log_index).ok()?)?;
                Some(InitiatingLog {
                    log_index,
                    origin: log.address,
                    payload_hash: kona_interop::payload_hash(log),
                })
            })
            .collect();
        Ok(LogsAtResponse {
            header: read.header.inner().clone(),
            log_count: read.logs.len() as u64,
            logs,
        })
    }
}

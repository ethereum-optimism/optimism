//! The source node of one chain: where the verifier reads its local-safe blocks and their data.
//!
//! The verifier checks a source's answers against what it knows itself: every header hashes to
//! the block asked for, or is the one whose hash it records, and has the chain's timestamp at its
//! height; every page of executing messages and every set of logs is of that block, and holds what
//! was asked for and what the block's counts say. What it cannot check without the block's
//! receipts and state it takes on the source's word: the executing messages and logs themselves,
//! and the storage root of the message passer of a block from before Isthmus. From Isthmus on
//! that root is the header's withdrawals root. The L1 block a source names for a block is checked
//! to be canonical on L1.

use crate::{state::Verified, store::StoreError};
use alloy_consensus::{Header, Sealable, Sealed};
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, U64, map::HashMap};
use async_trait::async_trait;
use jsonrpsee::{
    core::{ClientError, client::ClientT},
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
    types::error::{METHOD_NOT_FOUND_CODE, OVERSIZED_RESPONSE_CODE},
};
use kona_genesis::RollupConfig;
use kona_interop::{EnrichedExecutingMessage, InitiatingLogs, InteropProvider, LogCommitment};
use kona_protocol::{OutputRoot, SyncStatus};
use kona_rpc::{
    BlockRef, DecimalChainId, ExecutingMessageAt, HISTORY_UNAVAILABLE_CODE,
    INCONSISTENT_EXECUTION_LAYER_CODE, InitiatingLog, InteropNodeApiClient, MAX_EXECUTING_MESSAGES,
    MAX_LOG_INDEXES, SAFE_DB_NOT_ENABLED_CODE, SuperRootApiClient,
};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, RwLock},
    time::Duration,
};
use thiserror::Error;
use url::Url;

/// Timeout of each request to a source node.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The highest L2 gas limit the `SystemConfig` contract accepts: its `MAX_GAS_LIMIT`, which
/// `maximumGasLimit()` returns. Keep the two equal.
const MAX_L2_GAS_LIMIT: u64 = 500_000_000;

/// The least gas the log declaring an executing message costs: a `LOG2` of the message hash and
/// an identifier of five words.
const EXECUTING_MESSAGE_LOG_GAS: u64 = 375 + 2 * 375 + 8 * 5 * 32;

/// The most executing messages a valid block declares.
const MAX_BLOCK_EXECUTING_MESSAGES: u64 = MAX_L2_GAS_LIMIT / EXECUTING_MESSAGE_LOG_GAS;

/// A failed read from a source node. Every one is retried, as a source that is down or behind only
/// holds the verifier back, except the ones no retry can fix, see [`SourceError::is_fatal`].
#[derive(Debug, Error)]
pub(crate) enum SourceError {
    /// The source's RPC failed.
    #[error("source RPC: {0}")]
    Rpc(ClientError),
    /// The source does not serve a method the verifier calls.
    #[error("the source does not serve the verifier's API, which its node must enable: {0}")]
    MethodNotFound(String),
    /// The source runs without a safe head database, so it cannot tell which L1 block made a
    /// block safe.
    #[error("the source runs without the safe head database the verifier needs: {0}")]
    SafeDbNotEnabled(String),
    /// The source's safe head database has no record of when a block the verifier needs became
    /// safe.
    #[error(
        "the source's safe head database has no record of a block the verifier needs, which only a resync of the source with its database enabled restores: {0}"
    )]
    HistoryUnavailable(String),
    /// The source's execution layer answered data that is not a valid answer for the block
    /// asked for.
    #[error("the source's execution layer answered inconsistent data: {0}")]
    InconsistentExecutionLayer(String),
    /// A lookup failed because a source answered faulty data during the check, which
    /// [`SourceProvider::take_faulty`] holds the error of.
    #[error("a source answered faulty data during the check")]
    Faulty,
    /// The source answered another block than the one asked for.
    #[error("asked for block {requested:?}, got {actual:?}")]
    WrongBlock {
        /// The block asked for.
        requested: BlockRef,
        /// The block answered.
        actual: BlockNumHash,
    },
    /// A message names a chain the verifier has no source for.
    #[error("no source for chain {0}")]
    UnknownChain(u64),
    /// A message names a block above the frontier being verified, which is not local-safe.
    #[error("block {number} of chain {chain_id} is above the verified frontier {frontier:?}")]
    BeyondFrontier {
        /// The chain.
        chain_id: u64,
        /// The block named.
        number: u64,
        /// The chain's block at the timestamp being verified.
        frontier: BlockNumHash,
    },
    /// A block below the frontier that the verifier has no verified result for.
    #[error("block {number} of chain {chain_id} is below the frontier but not verified")]
    Unverified {
        /// The chain.
        chain_id: u64,
        /// The block named.
        number: u64,
    },
    /// The verifier's store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The source answered a sync status that does not decode.
    #[error("sync status: {0}")]
    SyncStatus(#[from] serde_json::Error),
    /// The source answered data about block `block` that contradicts itself, the question or the
    /// chain's rollup config: a header that does not hash to the block asked for, a block at
    /// another height than the timestamp's or with another timestamp than its height's, an output
    /// that is not the block's, logs other than the ones asked for, or executing messages other
    /// than the block's count says.
    #[error("block {block}: {reason}")]
    Inconsistent {
        /// The block.
        block: B256,
        /// What contradicts what.
        reason: String,
    },
    /// The source's answer for its block at `timestamp` exceeds the response size its RPC server
    /// sends, which is configured below a full page of executing messages.
    #[error(
        "the source cannot send its block at {timestamp}: the answer exceeds its RPC server's response size limit, which must hold a full page of executing messages: {reason}"
    )]
    TooLarge {
        /// The timestamp of the block.
        timestamp: u64,
        /// The source's error.
        reason: String,
    },
}

impl SourceError {
    /// Whether no retry can help: the source answers data that contradicts itself, an answer it
    /// cannot send, or an error that says it cannot serve the verifier.
    pub(crate) const fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::Inconsistent { .. } |
                Self::TooLarge { .. } |
                Self::MethodNotFound(_) |
                Self::SafeDbNotEnabled(_) |
                Self::HistoryUnavailable(_) |
                Self::InconsistentExecutionLayer(_) |
                Self::Faulty
        )
    }
}

impl From<ClientError> for SourceError {
    fn from(err: ClientError) -> Self {
        let ClientError::Call(call) = &err else { return Self::Rpc(err) };
        let message = call.message().to_owned();
        match call.code() {
            METHOD_NOT_FOUND_CODE => Self::MethodNotFound(message),
            SAFE_DB_NOT_ENABLED_CODE => Self::SafeDbNotEnabled(message),
            HISTORY_UNAVAILABLE_CODE => Self::HistoryUnavailable(message),
            INCONSISTENT_EXECUTION_LAYER_CODE => Self::InconsistentExecutionLayer(message),
            _ => Self::Rpc(err),
        }
    }
}

/// The source of each chain, by chain ID.
pub(crate) type Sources = BTreeMap<u64, ChainSource>;

/// The sources of `sources` by chain ID.
pub(crate) fn by_chain(sources: Vec<ChainSource>) -> Sources {
    sources.into_iter().map(|source| (source.chain_id(), source)).collect()
}

/// A chain's local-safe block at a timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalSafeAt {
    /// The block.
    pub block: BlockNumHash,
    /// The L1 block that made it local-safe, from the source's safe head database.
    pub l1_inclusion: BlockNumHash,
    /// The block's output root preimage.
    pub output: OutputRoot,
}

/// What a source reports for a timestamp in `superroot_atTimestamp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceProgress {
    /// The block at the timestamp, once it is local-safe.
    pub at_timestamp: Option<LocalSafeAt>,
    /// The L1 block the source's derivation is at: it derived every L1 block strictly below it.
    pub current_l1: BlockNumHash,
    /// The timestamp of the source's safe head.
    pub safe_timestamp: u64,
    /// The timestamp of the source's local-safe head.
    pub local_safe_timestamp: u64,
    /// The timestamp of the source's finalized head.
    pub finalized_timestamp: u64,
}

/// What a source reports for a timestamp the verifier verifies, from one view of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtTimestamp {
    /// The authority epoch the source derives under.
    pub applied_epoch: Option<B256>,
    /// The L1 block the source's derivation is at: it derived every L1 block strictly below it.
    pub current_l1: BlockNumHash,
    /// The block at the timestamp, once it is local-safe.
    pub block: Option<FrontierBlock>,
}

/// A chain's local-safe block at a timestamp the verifier verifies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrontierBlock {
    /// The block, its L1 inclusion and its output.
    pub local_safe: LocalSafeAt,
    /// The hash of the block's parent.
    pub parent_hash: B256,
    /// The executing messages of the block, each with the index of its log in the block.
    pub executing_messages: Vec<ExecutingMessageAt>,
}

/// The logs of one block that executing messages name, as its source answered them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockLogs {
    /// The block's header, sealed with its hash.
    header: Sealed<Header>,
    /// The number of logs in the block.
    log_count: u64,
    /// The emitter and payload hash of every log asked for below `log_count`, by index.
    logs: HashMap<u64, (Address, B256)>,
}

impl BlockLogs {
    /// Takes in the `answered` logs of a request for the logs `asked`, ascending: each one must
    /// be asked for and below the log count, answered once, and every one asked for below the log
    /// count must be answered. An index asked for at or beyond the log count names no log, which
    /// makes a message naming it invalid, not the answer.
    fn insert(&mut self, asked: &[u32], answered: Vec<InitiatingLog>) -> Result<(), SourceError> {
        let (block, log_count) = (self.header.hash(), self.log_count);
        let inconsistent = |reason: String| SourceError::Inconsistent { block, reason };
        for log in answered {
            let index = u64::from(log.log_index);
            if index >= log_count || asked.binary_search(&log.log_index).is_err() {
                return Err(inconsistent(format!(
                    "answered log {index} of {log_count}, which was not asked for"
                )));
            }
            if self.logs.insert(index, (log.origin, log.payload_hash)).is_some() {
                return Err(inconsistent(format!("answered log {index} twice")));
            }
        }
        if let Some(missing) = asked
            .iter()
            .map(|&index| u64::from(index))
            .find(|index| *index < log_count && !self.logs.contains_key(index))
        {
            return Err(inconsistent(format!(
                "did not answer log {missing} of {log_count}, which was asked for"
            )));
        }
        Ok(())
    }
}

impl LogCommitment for BlockLogs {
    fn log_count(&self) -> u64 {
        self.log_count
    }

    /// Every index [`kona_interop::MessageGraph`] checks here was asked for, since it is below the
    /// log count, and [`BlockLogs::insert`] checked that the answer holds it: a log the map lacks
    /// cannot reject a message.
    fn log_matches(&self, index: u64, origin: &Address, payload_hash: &B256) -> bool {
        self.logs.get(&index).is_some_and(|(log_origin, log_payload_hash)| {
            log_origin == origin && log_payload_hash == payload_hash
        })
    }
}

/// Appends `page` to the `messages` read so far of a block with `count` executing messages: the
/// page must hold the next ones, a full page or the rest, with log indexes ascending from the
/// last one read.
fn append_page(
    messages: &mut Vec<ExecutingMessageAt>,
    page: Vec<ExecutingMessageAt>,
    count: u64,
) -> Result<(), String> {
    let from = messages.len() as u64;
    let expected = (count - from).min(MAX_EXECUTING_MESSAGES as u64);
    if page.len() as u64 != expected {
        return Err(format!(
            "answered {} executing messages from position {from} of {count}, not {expected}",
            page.len()
        ));
    }
    for message in page {
        if let Some(last) = messages.last() &&
            message.log_index <= last.log_index
        {
            return Err(format!(
                "answered the executing message of log {} after the one of log {}",
                message.log_index, last.log_index
            ));
        }
        messages.push(message);
    }
    Ok(())
}

/// The error of a failed call for the source's block at `timestamp`: [`SourceError::TooLarge`]
/// if the source's server refused to send an answer that large.
fn oversized_or_rpc(timestamp: u64, err: ClientError) -> SourceError {
    match err {
        ClientError::Call(call) if call.code() == OVERSIZED_RESPONSE_CODE => {
            SourceError::TooLarge { timestamp, reason: call.to_string() }
        }
        err => err.into(),
    }
}

/// The source node of one chain.
#[derive(Debug)]
pub(crate) struct ChainSource {
    pub rollup_config: RollupConfig,
    rpc: HttpClient,
}

impl ChainSource {
    /// Connects to the source node's RPC, over HTTP.
    pub(crate) fn connect(rollup_config: RollupConfig, rpc: &Url) -> eyre::Result<Self> {
        let rpc = HttpClientBuilder::default().request_timeout(REQUEST_TIMEOUT).build(rpc)?;
        Ok(Self { rollup_config, rpc })
    }

    pub(crate) const fn chain_id(&self) -> u64 {
        self.rollup_config.l2_chain_id.id()
    }

    /// Whether the chain produced a block at exactly `timestamp`, rather than carrying an older
    /// one over it.
    pub(crate) const fn has_block_at(&self, timestamp: u64) -> bool {
        let genesis = self.rollup_config.genesis.l2_time;
        timestamp >= genesis && (timestamp - genesis).is_multiple_of(self.rollup_config.block_time)
    }

    /// The timestamp of block `number`.
    pub(crate) const fn block_timestamp(&self, number: u64) -> u64 {
        let genesis = &self.rollup_config.genesis;
        genesis.l2_time +
            number.saturating_sub(genesis.l2.number).saturating_mul(self.rollup_config.block_time)
    }

    /// Checks that `header` has the chain's timestamp at its height.
    fn check_timestamp(&self, header: &Sealed<Header>) -> Result<(), SourceError> {
        let expected = self.block_timestamp(header.number);
        if header.timestamp == expected {
            return Ok(());
        }
        Err(SourceError::Inconsistent {
            block: header.hash(),
            reason: format!(
                "answered block {} with timestamp {}, the chain's is {expected}",
                header.number, header.timestamp
            ),
        })
    }

    /// Checks `root`, the message passer storage root a source answered for the block of `header`,
    /// against the header's withdrawals root, which is that root from Isthmus on.
    fn check_message_passer_storage_root(
        &self,
        header: &Sealed<Header>,
        root: B256,
    ) -> Result<(), SourceError> {
        if !self.rollup_config.is_isthmus_active(header.timestamp) {
            return Ok(());
        }
        let reason = match header.withdrawals_root {
            Some(withdrawals_root) if withdrawals_root == root => return Ok(()),
            Some(withdrawals_root) => format!(
                "answered message passer storage root {root}, the header's withdrawals root is {withdrawals_root}"
            ),
            None => "answered an Isthmus header without a withdrawals root".to_string(),
        };
        Err(SourceError::Inconsistent { block: header.hash(), reason })
    }

    /// The source's epoch, derivation progress and local-safe block at `timestamp`, from one view
    /// of the source, in one `interop_blockAtTimestamp` call, and the block's executing messages
    /// that call does not carry, see [`Self::executing_messages`].
    ///
    /// The block is at or below the source's local-safe head, and its L1 block is the earliest at
    /// which the local-safe head reached it. Its id, parent and state root are those of its
    /// header: a header at another height than the timestamp's, or with another timestamp than
    /// its height's, is an answer that contradicts itself, as is, from Isthmus on, a message
    /// passer storage root other than the header's withdrawals root.
    ///
    /// The block at a timestamp can predate the forks active at that timestamp: interop's first
    /// timestamp names the last block before interop when interop activates between two blocks,
    /// and Isthmus may activate in that block's interval too.
    pub(crate) async fn block_at_timestamp(
        &self,
        timestamp: u64,
    ) -> Result<AtTimestamp, SourceError> {
        let response = self
            .rpc
            .block_at_timestamp(timestamp)
            .await
            .map_err(|err| oversized_or_rpc(timestamp, err))?;
        let number = self.rollup_config.block_number_from_timestamp(timestamp);
        let block = match response.block {
            None => None,
            Some(block) => {
                let header = block.header.seal_slow();
                if header.number != number {
                    return Err(SourceError::Inconsistent {
                        block: header.hash(),
                        reason: format!(
                            "answered block {} at timestamp {timestamp}, which is block {number}",
                            header.number
                        ),
                    });
                }
                self.check_timestamp(&header)?;
                self.check_message_passer_storage_root(&header, block.message_passer_storage_root)?;
                let id = BlockNumHash { number, hash: header.hash() };
                let executing_messages = self
                    .executing_messages(
                        timestamp,
                        id,
                        block.executing_message_count,
                        block.executing_messages,
                    )
                    .await?;
                Some(FrontierBlock {
                    local_safe: LocalSafeAt {
                        block: id,
                        l1_inclusion: block.required_l1,
                        output: OutputRoot::from_parts(
                            header.state_root,
                            block.message_passer_storage_root,
                            id.hash,
                        ),
                    },
                    parent_hash: header.parent_hash,
                    executing_messages,
                })
            }
        };
        Ok(AtTimestamp {
            applied_epoch: response.applied_epoch,
            current_l1: response.current_l1,
            block,
        })
    }

    /// All `count` executing messages of block `id`, the source's block at `timestamp`: the
    /// `first` ones its answer carries and the rest, read by the block's hash in pages of
    /// `interop_executingMessagesAt`.
    ///
    /// Each answer must carry a full page, or the rest of the block's count, with log indexes
    /// ascending from one answer to the next, and the count must stay the same and possible for a
    /// valid block. A page of another block is retried; any other contradiction stops the
    /// verifier.
    async fn executing_messages(
        &self,
        timestamp: u64,
        id: BlockNumHash,
        count: u64,
        first: Vec<ExecutingMessageAt>,
    ) -> Result<Vec<ExecutingMessageAt>, SourceError> {
        let inconsistent = |reason: String| SourceError::Inconsistent { block: id.hash, reason };
        if count > MAX_BLOCK_EXECUTING_MESSAGES {
            return Err(inconsistent(format!(
                "counted {count} executing messages, a valid block declares at most {MAX_BLOCK_EXECUTING_MESSAGES}"
            )));
        }
        let mut messages = Vec::new();
        append_page(&mut messages, first, count).map_err(inconsistent)?;
        while (messages.len() as u64) < count {
            let page = self
                .rpc
                .executing_messages_at(
                    id.hash,
                    messages.len() as u64,
                    MAX_EXECUTING_MESSAGES as u64,
                )
                .await
                .map_err(|err| oversized_or_rpc(timestamp, err))?;
            let actual = BlockNumHash { number: page.number, hash: page.hash };
            if actual != id {
                return Err(SourceError::WrongBlock { requested: BlockRef::Hash(id.hash), actual });
            }
            if page.executing_message_count != count {
                return Err(inconsistent(format!(
                    "counted {count} executing messages, then {}",
                    page.executing_message_count
                )));
            }
            append_page(&mut messages, page.executing_messages, count).map_err(inconsistent)?;
        }
        Ok(messages)
    }

    /// The logs `indexes` of block `number`, read by `hash` where given and else as the source's
    /// canonical block at `number`, in as few `interop_logsAt` calls as the request bound allows.
    ///
    /// Every answer must be of the block asked for, and hold every index asked for below the
    /// block's log count and no other. A header that does not hash to the block hash asked for,
    /// or that has another timestamp than the chain's at its height, stops the verifier, as do an
    /// answer with other logs than asked for and a block's log count that changes between
    /// requests. An answer of another height than asked for by number, or of another block than
    /// an earlier request's, is retried.
    pub(crate) async fn logs_at(
        &self,
        number: u64,
        hash: Option<B256>,
        indexes: &BTreeSet<u32>,
    ) -> Result<BlockLogs, SourceError> {
        let requested = hash.map_or(BlockRef::Number(number), BlockRef::Hash);
        let indexes: Vec<u32> = indexes.iter().copied().collect();
        // A block whose messages name no log below `u32` is still read, for its header.
        let chunks: Vec<&[u32]> =
            if indexes.is_empty() { vec![&[]] } else { indexes.chunks(MAX_LOG_INDEXES).collect() };
        let mut logs: Option<BlockLogs> = None;
        for chunk in chunks {
            let response = self.rpc.logs_at(requested, chunk.to_vec()).await?;
            let header = response.header.seal_slow();
            let actual = BlockNumHash { number: header.number, hash: header.hash() };
            if let Some(hash) = hash &&
                hash != actual.hash
            {
                return Err(SourceError::Inconsistent {
                    block: hash,
                    reason: format!("answered a header that hashes to {}", actual.hash),
                });
            }
            if actual.number != number {
                return Err(SourceError::WrongBlock { requested, actual });
            }
            self.check_timestamp(&header)?;
            let block_logs = logs.get_or_insert_with(|| BlockLogs {
                header,
                log_count: response.log_count,
                logs: HashMap::default(),
            });
            if block_logs.header.hash() != actual.hash {
                return Err(SourceError::WrongBlock { requested, actual });
            }
            if block_logs.log_count != response.log_count {
                return Err(SourceError::Inconsistent {
                    block: actual.hash,
                    reason: format!(
                        "counted {} logs, then {}",
                        block_logs.log_count, response.log_count
                    ),
                });
            }
            block_logs.insert(chunk, response.logs)?;
        }
        Ok(logs.expect("at least one request"))
    }

    /// The source's `superroot_atTimestamp` at `timestamp`: its local-safe block and the L1 block
    /// it became safe at, and its progress.
    ///
    /// `superroot_atTimestamp` answers from the local-safe head and the safe head database: the
    /// block is at or below local-safe, and its L1 block is the earliest at which the local-safe
    /// head reached it, which later records at the same L1 block cannot change.
    pub(crate) async fn progress_at(&self, timestamp: u64) -> Result<SourceProgress, SourceError> {
        let response = self.rpc.superroot_at_timestamp(U64::from(timestamp)).await?;
        let at_timestamp = response
            .optimistic_at_timestamp
            .get(&DecimalChainId(self.chain_id()))
            .map(|output| {
                let preimage = OutputRoot::from_parts(
                    output.output.state_root,
                    output.output.message_passer_storage_root,
                    output.output.block_hash,
                );
                if preimage.hash() != output.output_root {
                    return Err(SourceError::Inconsistent {
                        block: output.output.block_hash,
                        reason: format!(
                            "output root {} is not the hash {} of its preimage",
                            output.output_root,
                            preimage.hash()
                        ),
                    });
                }
                Ok(LocalSafeAt {
                    block: BlockNumHash {
                        number: self.rollup_config.block_number_from_timestamp(timestamp),
                        hash: output.output.block_hash,
                    },
                    l1_inclusion: output.required_l1,
                    output: preimage,
                })
            })
            .transpose()?;
        Ok(SourceProgress {
            at_timestamp,
            current_l1: response.current_l1,
            safe_timestamp: response.current_safe_timestamp,
            local_safe_timestamp: response.current_local_safe_timestamp,
            finalized_timestamp: response.current_finalized_timestamp,
        })
    }

    /// The source's `optimism_syncStatus`, as it answered it and decoded.
    pub(crate) async fn sync_status(&self) -> Result<(serde_json::Value, SyncStatus), SourceError> {
        let raw: serde_json::Value = self.rpc.request("optimism_syncStatus", rpc_params![]).await?;
        let status = serde_json::from_value(raw.clone())?;
        Ok((raw, status))
    }
}

/// Serves [`kona_interop::MessageGraph`] the initiating blocks of the messages it checks, from
/// the chains' source nodes, with one `interop_logsAt` lookup per block for every log the
/// messages name in it. A block is read by hash: a block at a chain's frontier by the frontier's
/// hash, one below it by the hash the verifier verified at its height. A block before activation,
/// which the verifier verified no timestamp of, is the source's canonical block at its number.
#[derive(Debug)]
pub(crate) struct SourceProvider<'a> {
    sources: &'a Sources,
    /// Each chain's block at the timestamp being verified.
    frontier: &'a HashMap<u64, BlockNumHash>,
    /// The verifier's state, with the blocks verified below the frontier.
    verified: &'a RwLock<Verified>,
    /// The log indexes the messages name, by initiating chain and block number.
    indexes: HashMap<(u64, u64), BTreeSet<u32>>,
    /// The blocks looked up so far, by chain and block number.
    looked_up: Mutex<HashMap<(u64, u64), BlockLogs>>,
    /// The first error no retry fixes of a lookup.
    faulty: Mutex<Option<SourceError>>,
}

impl<'a> SourceProvider<'a> {
    /// The provider for checking `messages` against the blocks of `frontier` and the ones
    /// verified below it.
    pub(crate) fn new(
        sources: &'a Sources,
        frontier: &'a HashMap<u64, BlockNumHash>,
        verified: &'a RwLock<Verified>,
        messages: &[EnrichedExecutingMessage],
    ) -> Self {
        let mut indexes: HashMap<(u64, u64), BTreeSet<u32>> = HashMap::default();
        for message in messages {
            let id = &message.inner.identifier;
            // The message graph looks a block up by these saturated numbers, and rejects a log
            // index beyond the log count, so beyond `u32`, without its log.
            let block = (id.chainId.saturating_to(), id.blockNumber.saturating_to());
            let block_indexes = indexes.entry(block).or_default();
            if let Ok(index) = u32::try_from(id.logIndex) {
                block_indexes.insert(index);
            }
        }
        Self {
            sources,
            frontier,
            verified,
            indexes,
            looked_up: Mutex::default(),
            faulty: Mutex::default(),
        }
    }

    /// The first error no retry fixes that a lookup met. The message graph sees such a lookup
    /// fail with [`SourceError::Faulty`], as it sees every later one, and may report another
    /// message of the same chain instead; a caller checks this before it trusts what the graph
    /// decided.
    pub(crate) fn take_faulty(&self) -> Option<SourceError> {
        self.faulty.lock().expect("faulty lock").take()
    }

    /// The hash of block `number` of `chain_id` in the verified result at its timestamp, or
    /// `None` for a block before activation.
    fn verified_hash(
        &self,
        source: &ChainSource,
        chain_id: u64,
        number: u64,
    ) -> Result<Option<B256>, SourceError> {
        let timestamp = source.block_timestamp(number);
        let verified = self.verified.read().expect("state lock");
        if !verified.is_active_at(timestamp) {
            return Ok(None);
        }
        let block = verified
            .result_at(timestamp)?
            .and_then(|result| result.chains.get(&chain_id).map(|chain| chain.block))
            .filter(|block| block.number == number)
            .ok_or(SourceError::Unverified { chain_id, number })?;
        Ok(Some(block.hash))
    }

    /// The logs of block `number` of `chain_id` the messages name, looked up once.
    async fn lookup(&self, chain_id: u64, number: u64) -> Result<BlockLogs, SourceError> {
        if let Some(logs) = self.looked_up.lock().expect("lookup lock").get(&(chain_id, number)) {
            return Ok(logs.clone());
        }
        if self.faulty.lock().expect("faulty lock").is_some() {
            return Err(SourceError::Faulty);
        }
        let source = self.sources.get(&chain_id).ok_or(SourceError::UnknownChain(chain_id))?;
        let frontier = *self.frontier.get(&chain_id).ok_or(SourceError::UnknownChain(chain_id))?;
        let hash = match number.cmp(&frontier.number) {
            Ordering::Greater => {
                return Err(SourceError::BeyondFrontier { chain_id, number, frontier });
            }
            Ordering::Equal => Some(frontier.hash),
            Ordering::Less => self.verified_hash(source, chain_id, number)?,
        };
        let indexes = self.indexes.get(&(chain_id, number)).cloned().unwrap_or_default();
        let logs = match source.logs_at(number, hash, &indexes).await {
            Ok(logs) => logs,
            Err(err) if err.is_fatal() => {
                self.faulty.lock().expect("faulty lock").get_or_insert(err);
                return Err(SourceError::Faulty);
            }
            Err(err) => return Err(err),
        };
        self.looked_up.lock().expect("lookup lock").insert((chain_id, number), logs.clone());
        Ok(logs)
    }
}

#[async_trait]
impl InteropProvider for SourceProvider<'_> {
    type Error = SourceError;

    /// The header of the block the source looked up, checked against the block's hash and the
    /// chain's timestamp at its height.
    async fn header_by_number(&self, chain_id: u64, number: u64) -> Result<Header, SourceError> {
        Ok(self.lookup(chain_id, number).await?.header.into_inner())
    }

    async fn initiating_logs(
        &self,
        chain_id: u64,
        header: &Header,
    ) -> Result<InitiatingLogs, SourceError> {
        Ok(InitiatingLogs::Committed(Box::new(self.lookup(chain_id, header.number).await?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        VerifiedResult,
        tests::{chain_result, open_state},
    };
    use alloy_primitives::U256;
    use jsonrpsee::{
        RpcModule,
        server::{Server, ServerConfig, ServerHandle},
        types::ErrorObjectOwned,
    };
    use kona_genesis::ChainGenesis;
    use kona_interop::{ExecutingMessage, MessageIdentifier};
    use kona_rpc::{
        BlockAtTimestampResponse, ExecutingMessagesAtResponse, LocalSafeBlock, LogsAtResponse,
    };
    use std::sync::Arc;

    const CHAIN: u64 = 901;
    const GENESIS_TIME: u64 = 1000;
    /// Later than genesis, so that blocks 0 and 1 are before activation.
    const ACTIVATION: u64 = 1004;
    /// The number of logs of every block the stubbed source has.
    const LOG_COUNT: u32 = 5;

    /// The tag of the block lokahi verified at height 3.
    const VERIFIED: u8 = 0xaa;
    /// The tag of the source's canonical blocks: below the frontier not the verified ones.
    const CANONICAL: u8 = 0xcc;
    /// The storage root of the message passer of every block the stubbed source has.
    const MESSAGE_PASSER_STORAGE_ROOT: B256 = B256::repeat_byte(0x3e);

    /// The header of the block at `number` the stubbed source tells apart by `tag`, with the
    /// chain's timestamp at its height.
    fn header(number: u64, tag: u8) -> Header {
        Header {
            number,
            timestamp: GENESIS_TIME + 2 * number,
            extra_data: vec![tag].into(),
            withdrawals_root: Some(MESSAGE_PASSER_STORAGE_ROOT),
            ..Default::default()
        }
    }

    /// The block of [`header`].
    fn block(number: u64, tag: u8) -> BlockNumHash {
        BlockNumHash { number, hash: header(number, tag).hash_slow() }
    }

    /// The block lokahi verified at height 3.
    fn verified() -> BlockNumHash {
        block(3, VERIFIED)
    }

    /// The source's canonical block at a height.
    fn canonical(number: u64) -> BlockNumHash {
        block(number, CANONICAL)
    }

    fn log(log_index: u32) -> InitiatingLog {
        InitiatingLog {
            log_index,
            origin: Address::with_last_byte(log_index as u8),
            payload_hash: B256::with_last_byte(log_index as u8),
        }
    }

    /// The answer of an honest source for the logs `indexes` of the block of `header`.
    fn honest(header: Header, mut indexes: Vec<u32>) -> LogsAtResponse {
        indexes.sort_unstable();
        indexes.dedup();
        LogsAtResponse {
            header,
            log_count: LOG_COUNT.into(),
            logs: indexes.into_iter().filter(|&index| index < LOG_COUNT).map(log).collect(),
        }
    }

    /// The `interop_logsAt` requests a stubbed source received.
    type Requests = Arc<Mutex<Vec<(BlockRef, Vec<u32>)>>>;

    fn rollup_config() -> RollupConfig {
        let mut rollup_config = RollupConfig {
            l2_chain_id: CHAIN.into(),
            block_time: 2,
            genesis: ChainGenesis { l2_time: GENESIS_TIME, ..Default::default() },
            ..Default::default()
        };
        rollup_config.hardforks.lagoon_time = Some(0);
        rollup_config
    }

    async fn serve(module: RpcModule<()>, config: ServerConfig) -> (ChainSource, ServerHandle) {
        serve_chain(rollup_config(), module, config).await
    }

    /// [`serve`] for a chain of `rollup_config`.
    async fn serve_chain(
        rollup_config: RollupConfig,
        module: RpcModule<()>,
        config: ServerConfig,
    ) -> (ChainSource, ServerHandle) {
        let server = Server::builder().set_config(config).build("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap()).parse().unwrap();
        (ChainSource::connect(rollup_config, &url).unwrap(), server.start(module))
    }

    /// A source module answering `interop_blockAtTimestamp` with `block`.
    fn answering_block(block: LocalSafeBlock) -> RpcModule<()> {
        let mut module = RpcModule::new(());
        module
            .register_method("interop_blockAtTimestamp", move |_, _, _| {
                Ok::<_, ErrorObjectOwned>(BlockAtTimestampResponse {
                    applied_epoch: None,
                    current_l1: BlockNumHash::default(),
                    block: Some(block.clone()),
                })
            })
            .unwrap();
        module
    }

    /// A source answering `interop_logsAt` with `answer`, recording the requests.
    async fn source_answering(
        answer: impl Fn(BlockRef, Vec<u32>) -> Result<LogsAtResponse, ErrorObjectOwned>
        + Send
        + Sync
        + 'static,
    ) -> (ChainSource, ServerHandle, Requests) {
        let requests = Requests::default();
        let mut module = RpcModule::new(());
        let recorded = requests.clone();
        module
            .register_method("interop_logsAt", move |params, _, _| {
                let (block, indexes): (BlockRef, Vec<u32>) = params.parse().unwrap();
                recorded.lock().unwrap().push((block, indexes.clone()));
                answer(block, indexes)
            })
            .unwrap();
        let (source, handle) = serve(module, ServerConfig::default()).await;
        (source, handle, requests)
    }

    /// A source honestly answering the logs of [`verified`] by hash and of [`canonical`] blocks by
    /// hash and by number, and nothing else.
    async fn honest_source() -> (ChainSource, ServerHandle, Requests) {
        source_answering(|block, indexes| match block {
            BlockRef::Hash(hash) if hash == verified().hash => {
                Ok(honest(header(3, VERIFIED), indexes))
            }
            BlockRef::Hash(hash) => (0..10)
                .find(|&number| canonical(number).hash == hash)
                .map(|number| honest(header(number, CANONICAL), indexes))
                .ok_or_else(|| ErrorObjectOwned::owned(-32000, "not found", None::<()>)),
            BlockRef::Number(number) => Ok(honest(header(number, CANONICAL), indexes)),
        })
        .await
    }

    /// The state with every timestamp from activation to the one of block 4 verified, block 3
    /// being [`verified`].
    fn state(dir: &std::path::Path) -> RwLock<Verified> {
        let mut state = open_state(dir, ACTIVATION, BTreeMap::from([(CHAIN, GENESIS_TIME)]));
        for timestamp in ACTIVATION..GENESIS_TIME + 8 {
            let number = (timestamp - GENESIS_TIME) / 2;
            let block = if number == 3 { verified() } else { block(number, 0x11) };
            let result = VerifiedResult {
                l1_inclusion: BlockNumHash::default(),
                chains: BTreeMap::from([(CHAIN, chain_result(block))]),
            };
            state.commit(timestamp, result).unwrap();
        }
        RwLock::new(state)
    }

    /// A message executing log `log_index` of block `number` of [`CHAIN`].
    fn message(number: u64, log_index: u32) -> EnrichedExecutingMessage {
        let identifier = MessageIdentifier {
            origin: log(log_index).origin,
            blockNumber: U256::from(number),
            logIndex: U256::from(log_index),
            timestamp: U256::from(GENESIS_TIME + 2 * number),
            chainId: U256::from(CHAIN),
        };
        let message = ExecutingMessage { payloadHash: log(log_index).payload_hash, identifier };
        EnrichedExecutingMessage::new(message, CHAIN, GENESIS_TIME + 8, 0)
    }

    /// Looks up block `number` through a provider at frontier block 4, for `messages`. A lookup
    /// that showed the source faulty fails with the error the provider kept, as the verifier
    /// takes it.
    async fn look_up(
        source: ChainSource,
        number: u64,
        messages: &[EnrichedExecutingMessage],
    ) -> Result<(Header, InitiatingLogs), SourceError> {
        let dir = tempfile::tempdir().unwrap();
        let sources = BTreeMap::from([(CHAIN, source)]);
        let frontier = HashMap::from_iter([(CHAIN, block(4, 0x44))]);
        let verified = state(dir.path());
        let provider = SourceProvider::new(&sources, &frontier, &verified, messages);
        let looked_up = async {
            let header = provider.header_by_number(CHAIN, number).await?;
            let logs = provider.initiating_logs(CHAIN, &header).await?;
            Ok((header, logs))
        }
        .await;
        match (looked_up, provider.take_faulty()) {
            (Err(SourceError::Faulty), Some(err)) => Err(err),
            (Err(SourceError::Faulty), None) => panic!("a faulty lookup without its error"),
            (looked_up, _) => looked_up,
        }
    }

    fn commitment(logs: InitiatingLogs) -> Box<dyn LogCommitment> {
        match logs {
            InitiatingLogs::Committed(commitment) => commitment,
            InitiatingLogs::Receipts(_) => panic!("expected a commitment"),
        }
    }

    /// A block below the frontier is the one verified at its height, not the source's canonical
    /// block there, and is looked up once, for every log the messages name in it.
    #[tokio::test]
    async fn a_block_below_the_frontier_is_read_by_its_verified_hash() {
        let (source, _server, requests) = honest_source().await;
        let messages = [message(3, 2), message(3, 0), message(3, 2), message(2, 1)];

        let (header, logs) = look_up(source, 3, &messages).await.unwrap();

        assert_eq!((header.number, header.timestamp), (3, GENESIS_TIME + 6));
        let logs = commitment(logs);
        assert_eq!(logs.log_count(), u64::from(LOG_COUNT));
        assert!(logs.log_matches(2, &log(2).origin, &log(2).payload_hash));
        assert!(!logs.log_matches(2, &log(1).origin, &log(2).payload_hash));
        assert_eq!(*requests.lock().unwrap(), vec![(BlockRef::Hash(verified().hash), vec![0, 2])]);
    }

    /// A source without the verified block fails the read: it does not fall back to its
    /// canonical block, and the read is retried.
    #[tokio::test]
    async fn a_source_without_the_verified_block_fails_the_read() {
        let (source, _server, _) = source_answering(|block, indexes| match block {
            BlockRef::Hash(_) => Err(ErrorObjectOwned::owned(-32000, "not found", None::<()>)),
            BlockRef::Number(number) => Ok(honest(header(number, CANONICAL), indexes)),
        })
        .await;

        let err = look_up(source, 3, &[message(3, 1)]).await.unwrap_err();

        assert!(matches!(err, SourceError::Rpc(_)) && !err.is_fatal(), "got {err:?}");
    }

    /// A block before activation has no verified hash: it is the source's canonical block.
    #[tokio::test]
    async fn a_block_before_activation_is_read_by_number() {
        let (source, _server, requests) = honest_source().await;

        look_up(source, 1, &[message(1, 1)]).await.unwrap();

        assert_eq!(*requests.lock().unwrap(), vec![(BlockRef::Number(1), vec![1])]);
    }

    /// A block at the frontier's height is the frontier block, and one above it is not read.
    #[tokio::test]
    async fn a_block_at_the_frontier_is_read_by_its_hash_and_none_above_it() {
        let frontier = block(4, 0x44);
        let (source, _server, requests) =
            source_answering(move |_, indexes| Ok(honest(header(4, 0x44), indexes))).await;
        look_up(source, 4, &[message(4, 1)]).await.unwrap();
        assert_eq!(*requests.lock().unwrap(), vec![(BlockRef::Hash(frontier.hash), vec![1])]);

        let (source, _server, requests) = honest_source().await;
        let err = look_up(source, 5, &[message(5, 1)]).await.unwrap_err();
        assert!(matches!(err, SourceError::BeyondFrontier { number: 5, .. }), "got {err:?}");
        assert!(requests.lock().unwrap().is_empty());
    }

    /// A source answering the canonical block at another height than asked for is retried, not
    /// trusted: its canonical chain may have moved.
    #[tokio::test]
    async fn a_source_answering_another_height_by_number_is_retried() {
        let (source, _server, _) =
            source_answering(|_, indexes| Ok(honest(header(2, CANONICAL), indexes))).await;

        let err = look_up(source, 1, &[message(1, 1)]).await.unwrap_err();

        assert!(matches!(err, SourceError::WrongBlock { .. }) && !err.is_fatal(), "got {err:?}");
    }

    /// A header that does not hash to the block asked for, or that has another timestamp than
    /// the chain's at its height, contradicts the question, which stops the verifier rather than
    /// let the message graph judge a message against it.
    #[rstest::rstest]
    #[case::another_header_by_hash(3, header(3, 0xbb))]
    #[case::another_timestamp_by_number(1, Header { timestamp: GENESIS_TIME + 3, ..header(1, CANONICAL) })]
    #[tokio::test]
    async fn a_header_other_than_the_blocks_stops_the_verifier(
        #[case] number: u64,
        #[case] answered: Header,
    ) {
        let (source, _server, _) =
            source_answering(move |_, indexes| Ok(honest(answered.clone(), indexes))).await;

        let err = look_up(source, number, &[message(number, 1)]).await.unwrap_err();

        assert!(matches!(err, SourceError::Inconsistent { .. }) && err.is_fatal(), "got {err:?}");
    }

    /// An answer holding a log not asked for, a log twice, or missing one asked for below the
    /// log count contradicts the question, which stops the verifier.
    #[rstest::rstest]
    #[case::a_log_not_asked_for(vec![log(1), log(2)])]
    #[case::a_log_beyond_the_log_count(vec![log(1), log(LOG_COUNT)])]
    #[case::a_log_twice(vec![log(1), log(1)])]
    #[case::a_log_asked_for_missing(vec![])]
    #[tokio::test]
    async fn an_answer_with_other_logs_than_asked_for_stops_the_verifier(
        #[case] answered: Vec<InitiatingLog>,
    ) {
        let (source, _server, _) = source_answering(move |_, _| {
            Ok(LogsAtResponse { logs: answered.clone(), ..honest(header(3, VERIFIED), vec![]) })
        })
        .await;

        let err = look_up(source, 3, &[message(3, 1), message(3, LOG_COUNT)]).await.unwrap_err();

        assert!(matches!(err, SourceError::Inconsistent { .. }) && err.is_fatal(), "got {err:?}");
    }

    /// An index at or beyond the log count names no log: the answer leaves it out, and the
    /// message naming it is invalid, which the message graph decides from the log count.
    #[tokio::test]
    async fn an_index_beyond_the_log_count_is_left_out_of_a_valid_answer() {
        let (source, _server, _) = honest_source().await;

        let (_, logs) =
            look_up(source, 3, &[message(3, 1), message(3, LOG_COUNT + 2)]).await.unwrap();

        assert_eq!(commitment(logs).log_count(), u64::from(LOG_COUNT));
    }

    /// What the second of several `interop_logsAt` answers for one block changes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SecondAnswer {
        /// Nothing: it is of the same block, with the same log count.
        Same,
        /// The block's log count.
        LogCount,
        /// The block, to the source's canonical block at the height.
        Block,
    }

    /// More log indexes than one request may name are asked for in several requests, whose
    /// answers must all be of the same block. Another block at the height, which a lookup by
    /// number can meet, is retried; the same block with another log count contradicts the
    /// earlier answer and stops the verifier, whichever way the block was asked for.
    #[rstest::rstest]
    #[case::of_one_block(true, SecondAnswer::Same)]
    #[case::of_one_block_by_number(false, SecondAnswer::Same)]
    #[case::with_another_log_count(true, SecondAnswer::LogCount)]
    #[case::with_another_log_count_by_number(false, SecondAnswer::LogCount)]
    #[case::of_another_block_by_number(false, SecondAnswer::Block)]
    #[tokio::test]
    async fn many_log_indexes_are_asked_for_in_several_requests(
        #[case] by_hash: bool,
        #[case] second: SecondAnswer,
    ) {
        let calls = Arc::new(Mutex::new(0));
        let counted = calls.clone();
        let (source, _server, requests) = source_answering(move |_, indexes| {
            let mut calls = counted.lock().unwrap();
            *calls += 1;
            let tag =
                if second == SecondAnswer::Block && *calls > 1 { CANONICAL } else { VERIFIED };
            let mut answer = honest(header(3, tag), vec![]);
            answer.log_count = 2 * MAX_LOG_INDEXES as u64;
            answer.logs = indexes.into_iter().map(log).collect();
            if second == SecondAnswer::LogCount && *calls > 1 {
                answer.log_count += 1;
            }
            Ok(answer)
        })
        .await;
        let indexes: BTreeSet<u32> = (0..MAX_LOG_INDEXES as u32 + 10).collect();
        let hash = by_hash.then(|| verified().hash);

        let read = source.logs_at(3, hash, &indexes).await;

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].1.len(), MAX_LOG_INDEXES);
        assert_eq!(
            requests[1].1,
            (MAX_LOG_INDEXES as u32..MAX_LOG_INDEXES as u32 + 10).collect::<Vec<_>>()
        );
        match (second, read) {
            (SecondAnswer::Same, Ok(logs)) => assert_eq!(logs.logs.len(), indexes.len()),
            (SecondAnswer::LogCount, Err(SourceError::Inconsistent { block, .. })) => {
                assert_eq!(block, verified().hash);
            }
            (SecondAnswer::Block, Err(SourceError::WrongBlock { actual, .. })) => {
                assert_eq!(actual, canonical(3));
            }
            (second, read) => panic!("{second:?}: got {read:?}"),
        }
    }

    /// A block at another height than its timestamp's, or with another timestamp than its
    /// height's, contradicts the question, which stops the verifier.
    #[rstest::rstest]
    #[case::another_height(header(1, CANONICAL))]
    #[case::another_timestamp(Header { timestamp: GENESIS_TIME + 1, ..header(0, CANONICAL) })]
    #[tokio::test]
    async fn a_block_other_than_the_timestamps_stops_the_verifier(#[case] answered: Header) {
        let mut module = RpcModule::new(());
        module
            .register_method("interop_blockAtTimestamp", move |_, _, _| {
                Ok::<_, ErrorObjectOwned>(BlockAtTimestampResponse {
                    applied_epoch: None,
                    current_l1: BlockNumHash::default(),
                    block: Some(LocalSafeBlock {
                        header: answered.clone(),
                        ..local_safe_block(0, vec![])
                    }),
                })
            })
            .unwrap();
        let (source, _server) = serve(module, ServerConfig::default()).await;

        let err = source.block_at_timestamp(GENESIS_TIME).await.unwrap_err();

        assert!(matches!(err, SourceError::Inconsistent { .. }) && err.is_fatal(), "got {err:?}");
    }

    /// A block's id, parent and output are taken from its header, its L1 block from the answer.
    #[tokio::test]
    async fn a_block_is_read_from_its_header() {
        let answered = Header {
            parent_hash: B256::repeat_byte(0x01),
            state_root: B256::repeat_byte(0x02),
            withdrawals_root: Some(B256::repeat_byte(0x03)),
            ..header(0, CANONICAL)
        };
        let block = LocalSafeBlock {
            header: answered.clone(),
            message_passer_storage_root: B256::repeat_byte(0x03),
            required_l1: BlockNumHash { number: 7, hash: B256::repeat_byte(0x04) },
            ..local_safe_block(0, vec![])
        };
        let (source, _server) = serve(answering_block(block), ServerConfig::default()).await;

        let read = source.block_at_timestamp(GENESIS_TIME).await.unwrap().block.unwrap();

        let hash = answered.hash_slow();
        assert_eq!(
            read.local_safe,
            LocalSafeAt {
                block: BlockNumHash { number: 0, hash },
                l1_inclusion: BlockNumHash { number: 7, hash: B256::repeat_byte(0x04) },
                output: OutputRoot::from_parts(
                    B256::repeat_byte(0x02),
                    B256::repeat_byte(0x03),
                    hash
                ),
            }
        );
        assert_eq!(read.parent_hash, B256::repeat_byte(0x01));
    }

    /// From Isthmus on, a block's message passer storage root is its header's withdrawals root,
    /// so an answer with another one, or with a header without one, contradicts itself.
    #[rstest::rstest]
    #[case::another_root(Some(B256::repeat_byte(0x3f)))]
    #[case::no_withdrawals_root(None)]
    #[tokio::test]
    async fn a_storage_root_other_than_the_headers_stops_the_verifier(
        #[case] withdrawals_root: Option<B256>,
    ) {
        let block = LocalSafeBlock {
            header: Header { withdrawals_root, ..header(0, CANONICAL) },
            ..local_safe_block(0, vec![])
        };
        let (source, _server) = serve(answering_block(block), ServerConfig::default()).await;

        let err = source.block_at_timestamp(GENESIS_TIME).await.unwrap_err();

        assert!(matches!(err, SourceError::Inconsistent { .. }), "got {err:?}");
        assert!(err.is_fatal());
    }

    /// Interop activating between two blocks makes its first timestamp name the block before
    /// it, which predates Isthmus too when Isthmus activates in the same interval. That block's
    /// message passer storage root is the answer's.
    #[tokio::test]
    async fn a_block_before_isthmus_has_the_answered_storage_root() {
        let mut rollup_config = rollup_config();
        rollup_config.hardforks.isthmus_time = Some(GENESIS_TIME + 1);
        rollup_config.hardforks.lagoon_time = Some(GENESIS_TIME + 1);
        let block = LocalSafeBlock {
            header: Header { withdrawals_root: None, ..header(0, CANONICAL) },
            message_passer_storage_root: B256::repeat_byte(0x03),
            ..local_safe_block(0, vec![])
        };
        let (source, _server) =
            serve_chain(rollup_config, answering_block(block), ServerConfig::default()).await;

        let read = source.block_at_timestamp(GENESIS_TIME + 1).await.unwrap().block.unwrap();

        assert_eq!(read.local_safe.output.bridge_storage_root, B256::repeat_byte(0x03));
    }

    /// An error that says the source cannot serve the verifier stops the verifier with its own
    /// reason: a method the source does not serve, a missing safe head database, a record its
    /// database no longer has, or inconsistent data of its execution layer. Any other error is
    /// retried.
    #[rstest::rstest]
    #[case::method_not_found(None, true)]
    #[case::no_safe_db(Some(SAFE_DB_NOT_ENABLED_CODE), true)]
    #[case::history_unavailable(Some(HISTORY_UNAVAILABLE_CODE), true)]
    #[case::inconsistent_execution_layer(Some(INCONSISTENT_EXECUTION_LAYER_CODE), true)]
    #[case::internal(Some(-32603), false)]
    #[case::plain(Some(-32000), false)]
    #[tokio::test]
    async fn an_error_no_retry_fixes_stops_the_verifier(
        #[case] code: Option<i32>,
        #[case] fatal: bool,
    ) {
        let mut module = RpcModule::new(());
        if let Some(code) = code {
            module
                .register_method("interop_blockAtTimestamp", move |_, _, _| {
                    Err::<BlockAtTimestampResponse, _>(ErrorObjectOwned::owned(
                        code, "failed", None::<()>,
                    ))
                })
                .unwrap();
        }
        let (source, _server) = serve(module, ServerConfig::default()).await;

        let err = source.block_at_timestamp(GENESIS_TIME).await.unwrap_err();

        assert_eq!(err.is_fatal(), fatal, "got {err:?}");
        assert_eq!(matches!(err, SourceError::Rpc(_)), !fatal, "got {err:?}");
    }

    fn local_safe_block(
        number: u64,
        executing_messages: Vec<ExecutingMessageAt>,
    ) -> LocalSafeBlock {
        LocalSafeBlock {
            header: header(number, CANONICAL),
            message_passer_storage_root: MESSAGE_PASSER_STORAGE_ROOT,
            required_l1: BlockNumHash::default(),
            executing_message_count: executing_messages.len() as u64,
            executing_messages,
        }
    }

    /// The most executing messages one answer carries.
    const PAGE: u64 = MAX_EXECUTING_MESSAGES as u64;

    /// `count` executing messages of the source's block at genesis, at logs `from` on.
    fn messages_at(from: u64, count: u64) -> Vec<ExecutingMessageAt> {
        (from..from + count)
            .map(|log_index| ExecutingMessageAt {
                log_index: log_index as u32,
                message: message(1, 1).inner,
            })
            .collect()
    }

    /// The honest answer for at most `max` of the `count` executing messages of the source's block
    /// at genesis, from position `from` on.
    fn honest_page(count: u64, from: u64, max: u64) -> ExecutingMessagesAtResponse {
        ExecutingMessagesAtResponse {
            number: 0,
            hash: canonical(0).hash,
            executing_message_count: count,
            executing_messages: messages_at(from, max.min(count.saturating_sub(from))),
        }
    }

    /// The `interop_executingMessagesAt` requests a stubbed source received.
    type PageRequests = Arc<Mutex<Vec<(B256, u64, u64)>>>;

    /// A source whose block at genesis counts `count` executing messages, its answer carrying the
    /// first `carried`, that answers `interop_executingMessagesAt` with `page`, recording the
    /// requests.
    async fn paging_source(
        count: u64,
        carried: u64,
        page: impl Fn(u64, u64, u64) -> ExecutingMessagesAtResponse + Send + Sync + 'static,
    ) -> (ChainSource, ServerHandle, PageRequests) {
        let requests = PageRequests::default();
        let recorded = requests.clone();
        let mut module = RpcModule::new(());
        module
            .register_method("interop_blockAtTimestamp", move |_, _, _| {
                let block = LocalSafeBlock {
                    executing_message_count: count,
                    ..local_safe_block(0, messages_at(0, carried))
                };
                Ok::<_, ErrorObjectOwned>(BlockAtTimestampResponse {
                    applied_epoch: None,
                    current_l1: BlockNumHash::default(),
                    block: Some(block),
                })
            })
            .unwrap();
        module
            .register_method("interop_executingMessagesAt", move |params, _, _| {
                let (hash, from, max): (B256, u64, u64) = params.parse().unwrap();
                recorded.lock().unwrap().push((hash, from, max));
                Ok::<_, ErrorObjectOwned>(page(count, from, max))
            })
            .unwrap();
        let (source, handle) = serve(module, ServerConfig::default()).await;
        (source, handle, requests)
    }

    /// A block with more executing messages than one answer carries is read in pages, by its
    /// hash, each from the first message not read yet.
    #[tokio::test]
    async fn a_block_with_more_executing_messages_than_a_page_is_read_in_pages() {
        let count = 2 * PAGE + 1;
        let (source, _server, requests) = paging_source(count, PAGE, honest_page).await;

        let block = source.block_at_timestamp(GENESIS_TIME).await.unwrap().block.unwrap();

        assert_eq!(block.executing_messages, messages_at(0, count));
        let hash = canonical(0).hash;
        assert_eq!(*requests.lock().unwrap(), vec![(hash, PAGE, PAGE), (hash, 2 * PAGE, PAGE)]);
    }

    /// A page of another block than the one asked for is retried, not trusted.
    #[rstest::rstest]
    #[case::another_hash(BlockNumHash { number: 0, hash: block(0, 0xbb).hash })]
    #[case::another_height(BlockNumHash { number: 1, hash: canonical(0).hash })]
    #[tokio::test]
    async fn a_page_of_another_block_is_retried(#[case] answered: BlockNumHash) {
        let (source, _server, _) =
            paging_source(PAGE + 1, PAGE, move |count, from, max| ExecutingMessagesAtResponse {
                number: answered.number,
                hash: answered.hash,
                ..honest_page(count, from, max)
            })
            .await;

        let err = source.block_at_timestamp(GENESIS_TIME).await.unwrap_err();

        assert!(matches!(err, SourceError::WrongBlock { .. }) && !err.is_fatal(), "got {err:?}");
    }

    /// Executing messages other than the block's count says contradict the source's own answers,
    /// which stops the verifier: an answer short of a full page while more remain, a page
    /// repeating a message, a count that changes between answers, or one no valid block reaches.
    #[rstest::rstest]
    #[case::a_short_first_answer(PAGE + 1, PAGE - 1, honest_page)]
    #[case::an_empty_page_while_more_remain(PAGE + 2, PAGE, |count, from, _| honest_page(count, from, 0))]
    #[case::a_page_repeating_a_message(PAGE + 1, PAGE, |count, from, _| ExecutingMessagesAtResponse {
        executing_messages: messages_at(from - 1, 1),
        ..honest_page(count, from, 0)
    })]
    #[case::a_count_changing(PAGE + 1, PAGE, |count, from, max| honest_page(count + 1, from, max))]
    #[case::a_count_no_valid_block_reaches(MAX_BLOCK_EXECUTING_MESSAGES + 1, PAGE, honest_page)]
    #[tokio::test]
    async fn executing_messages_other_than_the_count_says_stop_the_verifier(
        #[case] count: u64,
        #[case] carried: u64,
        #[case] page: fn(u64, u64, u64) -> ExecutingMessagesAtResponse,
    ) {
        let (source, _server, _) = paging_source(count, carried, page).await;

        let err = source.block_at_timestamp(GENESIS_TIME).await.unwrap_err();

        assert!(matches!(err, SourceError::Inconsistent { .. }) && err.is_fatal(), "got {err:?}");
    }

    /// A block whose answer is larger than the source's RPC server sends, a server configured
    /// below a full page of executing messages, stops the verifier with that reason rather than
    /// retry it forever.
    #[tokio::test]
    async fn a_block_too_large_to_be_answered_stops_the_verifier() {
        let messages: Vec<_> = (0..64)
            .map(|log_index| ExecutingMessageAt { log_index, message: message(1, 1).inner })
            .collect();
        let mut module = RpcModule::new(());
        module
            .register_method("interop_blockAtTimestamp", move |_, _, _| {
                Ok::<_, ErrorObjectOwned>(BlockAtTimestampResponse {
                    applied_epoch: None,
                    current_l1: BlockNumHash::default(),
                    block: Some(local_safe_block(0, messages.clone())),
                })
            })
            .unwrap();
        let (source, _server) =
            serve(module, ServerConfig::builder().max_response_body_size(4096).build()).await;

        let err = source.block_at_timestamp(GENESIS_TIME).await.unwrap_err();

        assert!(
            matches!(err, SourceError::TooLarge { timestamp: GENESIS_TIME, .. }),
            "got {err:?}"
        );
        assert!(err.is_fatal());
    }
}

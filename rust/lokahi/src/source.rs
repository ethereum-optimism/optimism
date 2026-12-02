//! The source node of one chain: where the verifier reads its local-safe blocks and their data.

use crate::{state::Verified, store::StoreError};
use alloy_consensus::Header;
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, U64, map::HashMap};
use async_trait::async_trait;
use jsonrpsee::{
    core::{ClientError, client::ClientT},
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
    types::error::OVERSIZED_RESPONSE_CODE,
};
use kona_genesis::RollupConfig;
use kona_interop::{EnrichedExecutingMessage, InitiatingLogs, InteropProvider, LogCommitment};
use kona_protocol::{OutputRoot, SyncStatus};
use kona_rpc::{
    BlockRef, DecimalChainId, ExecutingMessageAt, InitiatingLog, InteropNodeApiClient,
    MAX_LOG_INDEXES, SuperRootApiClient,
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

/// A failed read from a source node. Every one is retried, as a source that is down or behind only
/// holds the verifier back, except the ones no retry can fix, see [`SourceError::is_fatal`].
#[derive(Debug, Error)]
pub(crate) enum SourceError {
    /// The source's RPC failed.
    #[error("source RPC: {0}")]
    Rpc(#[from] ClientError),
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
    /// The source answered data about block `block` that contradicts itself or the question: a
    /// block at another height than the timestamp's, an output that is not the block's, or logs
    /// other than the ones asked for.
    #[error("block {block}: {reason}")]
    Inconsistent {
        /// The block.
        block: B256,
        /// What contradicts what.
        reason: String,
    },
    /// The source's answer for its block at `timestamp` exceeds the size its RPC server sends, as
    /// for a block with very many executing messages.
    #[error("the source cannot send its block at {timestamp}, the answer is too large: {reason}")]
    TooLarge {
        /// The timestamp of the block.
        timestamp: u64,
        /// The source's error.
        reason: String,
    },
}

impl SourceError {
    /// Whether no retry can help: the source answers data that contradicts itself, or an answer
    /// it cannot send.
    pub(crate) const fn is_fatal(&self) -> bool {
        matches!(self, Self::Inconsistent { .. } | Self::TooLarge { .. })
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
    /// The block.
    pub block: BlockNumHash,
    /// The block's timestamp.
    pub timestamp: u64,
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
    fn insert(&mut self, asked: &[u64], answered: Vec<InitiatingLog>) -> Result<(), SourceError> {
        let (block, log_count) = (self.block.hash, self.log_count);
        let inconsistent = |reason: String| SourceError::Inconsistent { block, reason };
        for log in answered {
            if log.log_index >= log_count || asked.binary_search(&log.log_index).is_err() {
                return Err(inconsistent(format!(
                    "answered log {} of {log_count}, which was not asked for",
                    log.log_index
                )));
            }
            if self.logs.insert(log.log_index, (log.origin, log.payload_hash)).is_some() {
                return Err(inconsistent(format!("answered log {} twice", log.log_index)));
            }
        }
        if let Some(missing) =
            asked.iter().find(|&&index| index < log_count && !self.logs.contains_key(&index))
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

    /// The source's epoch, derivation progress and local-safe block at `timestamp`, from one view
    /// of the source, in one `interop_blockAtTimestamp` call.
    ///
    /// The block is at or below the source's local-safe head, and its L1 block is the earliest at
    /// which the local-safe head reached it. A block at another height than the timestamp's is an
    /// answer that contradicts itself.
    pub(crate) async fn block_at_timestamp(
        &self,
        timestamp: u64,
    ) -> Result<AtTimestamp, SourceError> {
        let response = self.rpc.block_at_timestamp(timestamp).await.map_err(|err| match err {
            ClientError::Call(call) if call.code() == OVERSIZED_RESPONSE_CODE => {
                SourceError::TooLarge { timestamp, reason: call.to_string() }
            }
            err => SourceError::Rpc(err),
        })?;
        let number = self.rollup_config.block_number_from_timestamp(timestamp);
        let block = response
            .block
            .map(|block| {
                if block.number != number {
                    return Err(SourceError::Inconsistent {
                        block: block.hash,
                        reason: format!(
                            "answered block {} at timestamp {timestamp}, which is block {number}",
                            block.number
                        ),
                    });
                }
                Ok(FrontierBlock {
                    local_safe: LocalSafeAt {
                        block: block.id(),
                        l1_inclusion: block.required_l1,
                        output: block.output(),
                    },
                    parent_hash: block.parent_hash,
                    executing_messages: block.executing_messages,
                })
            })
            .transpose()?;
        Ok(AtTimestamp {
            applied_epoch: response.applied_epoch,
            current_l1: response.current_l1,
            block,
        })
    }

    /// The logs `indexes` of block `number`, read by `hash` where given and else as the source's
    /// canonical block at `number`, in as few `interop_logsAt` calls as the request bound allows.
    ///
    /// Every answer must be of the block asked for, and hold every index asked for below the
    /// block's log count and no other: a source that answers another block is retried, one that
    /// answers other logs than asked for stops the verifier.
    pub(crate) async fn logs_at(
        &self,
        number: u64,
        hash: Option<B256>,
        indexes: &BTreeSet<u64>,
    ) -> Result<BlockLogs, SourceError> {
        let requested = hash.map_or(BlockRef::Number(number), BlockRef::Hash);
        let indexes: Vec<u64> = indexes.iter().copied().collect();
        // A block whose messages name no log below `u64` is still read, for its timestamp.
        let chunks: Vec<&[u64]> =
            if indexes.is_empty() { vec![&[]] } else { indexes.chunks(MAX_LOG_INDEXES).collect() };
        let mut logs: Option<BlockLogs> = None;
        for chunk in chunks {
            let response = self.rpc.logs_at(requested, chunk.to_vec()).await?;
            let actual = BlockNumHash { number: response.number, hash: response.hash };
            if actual.number != number || hash.is_some_and(|hash| hash != actual.hash) {
                return Err(SourceError::WrongBlock { requested, actual });
            }
            let block_logs = logs.get_or_insert_with(|| BlockLogs {
                block: actual,
                timestamp: response.timestamp,
                log_count: response.log_count,
                logs: HashMap::default(),
            });
            if (block_logs.block, block_logs.timestamp, block_logs.log_count) !=
                (actual, response.timestamp, response.log_count)
            {
                return Err(SourceError::WrongBlock { requested, actual });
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
    indexes: HashMap<(u64, u64), BTreeSet<u64>>,
    /// The blocks looked up so far, by chain and block number.
    looked_up: Mutex<HashMap<(u64, u64), BlockLogs>>,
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
        let mut indexes: HashMap<(u64, u64), BTreeSet<u64>> = HashMap::default();
        for message in messages {
            let id = &message.inner.identifier;
            // The message graph looks a block up by these saturated numbers, and rejects a log
            // index beyond the log count, so beyond `u64`, without its log.
            let block = (id.chainId.saturating_to(), id.blockNumber.saturating_to());
            let block_indexes = indexes.entry(block).or_default();
            if let Ok(index) = u64::try_from(id.logIndex) {
                block_indexes.insert(index);
            }
        }
        Self { sources, frontier, verified, indexes, looked_up: Mutex::default() }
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
        let logs = source.logs_at(number, hash, &indexes).await?;
        self.looked_up.lock().expect("lookup lock").insert((chain_id, number), logs.clone());
        Ok(logs)
    }
}

#[async_trait]
impl InteropProvider for SourceProvider<'_> {
    type Error = SourceError;

    /// The header of the block the source looked up, with the fields the message graph checks
    /// a message against, its number and timestamp, and no others.
    async fn header_by_number(&self, chain_id: u64, number: u64) -> Result<Header, SourceError> {
        let logs = self.lookup(chain_id, number).await?;
        Ok(Header { number: logs.block.number, timestamp: logs.timestamp, ..Default::default() })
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
    use kona_rpc::{BlockAtTimestampResponse, LocalSafeBlock, LogsAtResponse};
    use std::sync::Arc;

    const CHAIN: u64 = 901;
    const GENESIS_TIME: u64 = 1000;
    /// Later than genesis, so that blocks 0 and 1 are before activation.
    const ACTIVATION: u64 = 1004;
    /// The number of logs of every block the stubbed source has.
    const LOG_COUNT: u64 = 5;

    /// The block at `number` the stubbed source told apart by `tag`.
    fn block(number: u64, tag: u8) -> BlockNumHash {
        let mut hash = B256::repeat_byte(tag);
        hash[24..].copy_from_slice(&number.to_be_bytes());
        BlockNumHash { number, hash }
    }

    /// The block lokahi verified at height 3.
    fn verified() -> BlockNumHash {
        block(3, 0xaa)
    }

    /// The source's canonical block at a height: below the frontier not the verified one.
    fn canonical(number: u64) -> BlockNumHash {
        block(number, 0xcc)
    }

    fn log(log_index: u64) -> InitiatingLog {
        InitiatingLog {
            log_index,
            origin: Address::with_last_byte(log_index as u8),
            payload_hash: B256::with_last_byte(log_index as u8),
        }
    }

    /// The answer of an honest source for the logs `indexes` of `block`.
    fn honest(block: BlockNumHash, mut indexes: Vec<u64>) -> LogsAtResponse {
        indexes.sort_unstable();
        indexes.dedup();
        LogsAtResponse {
            number: block.number,
            hash: block.hash,
            timestamp: GENESIS_TIME + 2 * block.number,
            log_count: LOG_COUNT,
            logs: indexes.into_iter().filter(|&index| index < LOG_COUNT).map(log).collect(),
        }
    }

    /// The `interop_logsAt` requests a stubbed source received.
    type Requests = Arc<Mutex<Vec<(BlockRef, Vec<u64>)>>>;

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
        let server = Server::builder().set_config(config).build("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap()).parse().unwrap();
        (ChainSource::connect(rollup_config(), &url).unwrap(), server.start(module))
    }

    /// A source answering `interop_logsAt` with `answer`, recording the requests.
    async fn source_answering(
        answer: impl Fn(BlockRef, Vec<u64>) -> Result<LogsAtResponse, ErrorObjectOwned>
        + Send
        + Sync
        + 'static,
    ) -> (ChainSource, ServerHandle, Requests) {
        let requests = Requests::default();
        let mut module = RpcModule::new(());
        let recorded = requests.clone();
        module
            .register_method("interop_logsAt", move |params, _, _| {
                let (block, indexes): (BlockRef, Vec<u64>) = params.parse().unwrap();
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
            BlockRef::Hash(hash) if hash == verified().hash => Ok(honest(verified(), indexes)),
            BlockRef::Hash(hash) => (0..10)
                .map(canonical)
                .find(|block| block.hash == hash)
                .map(|block| honest(block, indexes))
                .ok_or_else(|| ErrorObjectOwned::owned(-32000, "not found", None::<()>)),
            BlockRef::Number(number) => Ok(honest(canonical(number), indexes)),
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
    fn message(number: u64, log_index: u64) -> EnrichedExecutingMessage {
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

    /// Looks up block `number` through a provider at frontier block 4, for `messages`.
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
        let header = provider.header_by_number(CHAIN, number).await?;
        let logs = provider.initiating_logs(CHAIN, &header).await?;
        Ok((header, logs))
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
        assert_eq!(logs.log_count(), LOG_COUNT);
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
            BlockRef::Number(number) => Ok(honest(canonical(number), indexes)),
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
            source_answering(move |_, indexes| Ok(honest(frontier, indexes))).await;
        look_up(source, 4, &[message(4, 1)]).await.unwrap();
        assert_eq!(*requests.lock().unwrap(), vec![(BlockRef::Hash(frontier.hash), vec![1])]);

        let (source, _server, requests) = honest_source().await;
        let err = look_up(source, 5, &[message(5, 1)]).await.unwrap_err();
        assert!(matches!(err, SourceError::BeyondFrontier { number: 5, .. }), "got {err:?}");
        assert!(requests.lock().unwrap().is_empty());
    }

    /// A source answering another block than the one asked for is retried, not trusted.
    #[rstest::rstest]
    #[case::another_hash(3, block(3, 0xbb))]
    #[case::another_height_by_number(1, canonical(2))]
    #[tokio::test]
    async fn a_source_answering_another_block_is_retried(
        #[case] number: u64,
        #[case] answered: BlockNumHash,
    ) {
        let (source, _server, _) =
            source_answering(move |_, indexes| Ok(honest(answered, indexes))).await;

        let err = look_up(source, number, &[message(number, 1)]).await.unwrap_err();

        assert!(matches!(err, SourceError::WrongBlock { .. }) && !err.is_fatal(), "got {err:?}");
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
            Ok(LogsAtResponse { logs: answered.clone(), ..honest(verified(), vec![]) })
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

        assert_eq!(commitment(logs).log_count(), LOG_COUNT);
    }

    /// More log indexes than one request may name are asked for in several requests, whose
    /// answers must all be of the same block.
    #[rstest::rstest]
    #[case::of_one_block(false)]
    #[case::of_a_block_changing_between_them(true)]
    #[tokio::test]
    async fn many_log_indexes_are_asked_for_in_several_requests(#[case] changing: bool) {
        let calls = Arc::new(Mutex::new(0));
        let counted = calls.clone();
        let (source, _server, requests) = source_answering(move |_, indexes| {
            let mut calls = counted.lock().unwrap();
            *calls += 1;
            let mut answer = honest(verified(), vec![]);
            answer.log_count = 2 * MAX_LOG_INDEXES as u64;
            answer.logs = indexes.into_iter().map(log).collect();
            if changing && *calls > 1 {
                answer.log_count += 1;
            }
            Ok(answer)
        })
        .await;
        let indexes: BTreeSet<u64> = (0..MAX_LOG_INDEXES as u64 + 10).collect();

        let read = source.logs_at(3, Some(verified().hash), &indexes).await;

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].1.len(), MAX_LOG_INDEXES);
        assert_eq!(
            requests[1].1,
            (MAX_LOG_INDEXES as u64..MAX_LOG_INDEXES as u64 + 10).collect::<Vec<_>>()
        );
        match read {
            Ok(_) if changing => panic!("answers of two blocks were taken as one"),
            Err(SourceError::WrongBlock { .. }) if changing => {}
            Ok(logs) => assert_eq!(logs.logs.len(), indexes.len()),
            Err(err) => panic!("got {err:?}"),
        }
    }

    /// A block at another height than its timestamp's contradicts the question, which stops the
    /// verifier.
    #[tokio::test]
    async fn a_block_at_another_height_than_its_timestamps_stops_the_verifier() {
        let mut module = RpcModule::new(());
        module
            .register_method("interop_blockAtTimestamp", |_, _, _| {
                Ok::<_, ErrorObjectOwned>(BlockAtTimestampResponse {
                    applied_epoch: None,
                    current_l1: BlockNumHash::default(),
                    block: Some(local_safe_block(1, vec![])),
                })
            })
            .unwrap();
        let (source, _server) = serve(module, ServerConfig::default()).await;

        let err = source.block_at_timestamp(GENESIS_TIME).await.unwrap_err();

        assert!(matches!(err, SourceError::Inconsistent { .. }) && err.is_fatal(), "got {err:?}");
    }

    fn local_safe_block(
        number: u64,
        executing_messages: Vec<ExecutingMessageAt>,
    ) -> LocalSafeBlock {
        LocalSafeBlock {
            number,
            hash: canonical(number).hash,
            parent_hash: B256::ZERO,
            state_root: B256::ZERO,
            message_passer_storage_root: B256::ZERO,
            required_l1: BlockNumHash::default(),
            executing_messages,
        }
    }

    /// A block whose answer is larger than the source's RPC server sends, as one with very many
    /// executing messages, stops the verifier with that reason rather than retry it forever.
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

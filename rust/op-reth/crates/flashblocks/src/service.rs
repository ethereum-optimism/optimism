use crate::{
    FlashBlock, FlashBlockCompleteSequence, FlashBlockCompleteSequenceRx, InProgressFlashBlockRx,
    PendingFlashBlock,
    cache::{BuildApplyOutcome, BuildTicket, SequenceManager},
    pending_state::PendingStateRegistry,
    tx_cache::TransactionCache,
    worker::{BuildResult, FlashBlockBuilder, FlashblockCachedReceipt},
};
use alloy_primitives::B256;
use futures_util::{FutureExt, Stream, StreamExt};
use metrics::{Counter, Gauge, Histogram};
use op_alloy_rpc_types_engine::OpFlashblockPayloadBase;
use reth_metrics::Metrics;
use reth_optimism_evm::ConfigurePostExecEvm;
use reth_primitives_traits::{AlloyBlockHeader, BlockTy, HeaderTy, NodePrimitives, ReceiptTy};
use reth_storage_api::{BlockReaderIdExt, StateProviderFactory};
use reth_tasks::TaskExecutor;
use std::{
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, watch},
    time::{Sleep, sleep},
};
use tracing::*;

const CONNECTION_BACKOUT_PERIOD: Duration = Duration::from_secs(5);

/// The `FlashBlockService` maintains an in-memory [`PendingFlashBlock`] built out of a sequence of
/// [`FlashBlock`]s.
#[derive(Debug)]
pub struct FlashBlockService<
    N: NodePrimitives,
    S,
    EvmConfig: ConfigurePostExecEvm<Primitives = N, NextBlockEnvCtx: From<OpFlashblockPayloadBase> + Unpin>,
    Provider,
> {
    /// Incoming flashblock stream.
    incoming_flashblock_rx: S,
    /// Signals when a block build is in progress.
    in_progress_tx: watch::Sender<Option<FlashBlockBuildInfo>>,
    /// Broadcast channel to forward received flashblocks from the subscription.
    received_flashblocks_tx: tokio::sync::broadcast::Sender<Arc<FlashBlock>>,

    /// Executes flashblock sequences to build pending blocks.
    builder: FlashBlockBuilder<EvmConfig, Provider>,
    /// Task executor for spawning block build jobs.
    spawner: TaskExecutor,
    /// Currently running block build job with start time and result receiver.
    job: Option<BuildJob<N>>,
    /// Manages flashblock sequences with caching and intelligent build selection.
    sequences: SequenceManager<N::SignedTx>,
    /// Registry for pending block states to enable speculative building.
    pending_states: PendingStateRegistry<N>,
    /// Transaction execution cache for incremental flashblock building.
    tx_cache: TransactionCache<N>,
    /// `FlashBlock` service's metrics
    metrics: FlashBlockServiceMetrics,
}

impl<N, S, EvmConfig, Provider> FlashBlockService<N, S, EvmConfig, Provider>
where
    N: NodePrimitives,
    N::Receipt: FlashblockCachedReceipt,
    S: Stream<Item = eyre::Result<FlashBlock>> + Unpin + 'static,
    EvmConfig: ConfigurePostExecEvm<Primitives = N, NextBlockEnvCtx: From<OpFlashblockPayloadBase> + Unpin>
        + Clone
        + 'static,
    Provider: StateProviderFactory
        + BlockReaderIdExt<
            Header = HeaderTy<N>,
            Block = BlockTy<N>,
            Transaction = N::SignedTx,
            Receipt = ReceiptTy<N>,
        > + Unpin
        + Clone
        + 'static,
{
    /// Constructs a new `FlashBlockService` that receives [`FlashBlock`]s from `rx` stream.
    pub fn new(
        incoming_flashblock_rx: S,
        evm_config: EvmConfig,
        provider: Provider,
        spawner: TaskExecutor,
        compute_state_root: bool,
    ) -> Self {
        let (in_progress_tx, _) = watch::channel(None);
        let (received_flashblocks_tx, _) = tokio::sync::broadcast::channel(128);
        Self {
            incoming_flashblock_rx,
            in_progress_tx,
            received_flashblocks_tx,
            builder: FlashBlockBuilder::new(evm_config, provider),
            spawner,
            job: None,
            sequences: SequenceManager::new(compute_state_root),
            pending_states: PendingStateRegistry::new(),
            tx_cache: TransactionCache::new(),
            metrics: FlashBlockServiceMetrics::default(),
        }
    }

    /// Returns the sender half for the received flashblocks broadcast channel.
    pub const fn flashblocks_broadcaster(
        &self,
    ) -> &tokio::sync::broadcast::Sender<Arc<FlashBlock>> {
        &self.received_flashblocks_tx
    }

    /// Returns the sender half for the flashblock sequence broadcast channel.
    pub const fn block_sequence_broadcaster(
        &self,
    ) -> &tokio::sync::broadcast::Sender<FlashBlockCompleteSequence> {
        self.sequences.block_sequence_broadcaster()
    }

    /// Returns a subscriber to the flashblock sequence.
    pub fn subscribe_block_sequence(&self) -> FlashBlockCompleteSequenceRx {
        self.sequences.subscribe_block_sequence()
    }

    /// Returns a receiver that signals when a flashblock is being built.
    pub fn subscribe_in_progress(&self) -> InProgressFlashBlockRx {
        self.in_progress_tx.subscribe()
    }

    /// Drives the service and sends new blocks to the receiver.
    ///
    /// This loop:
    /// 1. Checks if any build job has completed and processes results
    /// 2. Receives and batches all immediately available flashblocks
    /// 3. Attempts to build a block from the complete sequence
    ///
    /// Note: this should be spawned
    pub async fn run(mut self, tx: watch::Sender<Option<PendingFlashBlock<N>>>) {
        // Armed after a stream error. The stream is not read until it fires, while build results
        // are still handled.
        let mut stream_backoff: Option<Pin<Box<Sleep>>> = None;
        loop {
            tokio::select! {
                // Event 1: job exists, listen to job results
                // Handle both successful results and channel errors (e.g., task panic)
                job_result = async {
                    match self.job.as_mut() {
                        Some(job) => Some((&mut job.result_rx).await),
                        None => std::future::pending().await,
                    }
                } => {
                    let job = self.job.take().unwrap();
                    let _ = self.in_progress_tx.send(None);

                    // Handle channel error (task panicked or was cancelled)
                    let Some(Ok((result, returned_cache))) = job_result else {
                        warn!(
                            target: "flashblocks",
                            "Build job channel closed unexpectedly (task may have panicked)"
                        );
                        // Re-initialize transaction cache since we lost the one sent to the task
                        self.tx_cache = TransactionCache::new();
                        self.sequences.on_build_failed(job.ticket);
                        self.schedule_followup_build();
                        continue;
                    };

                    // Restore the transaction cache from the spawned task
                    self.tx_cache = returned_cache;

                    match result {
                        Ok(Some(build_result)) => {
                            let pending = build_result.pending_flashblock;
                            let apply_outcome = self.sequences
                                .on_build_complete(job.ticket, Some((pending.clone(), build_result.cached_reads)));

                            if apply_outcome.is_applied() {
                                // Record pending state for speculative building of subsequent blocks
                                self.pending_states.record_build(build_result.pending_state);

                                let elapsed = job.start_time.elapsed();
                                self.metrics.execution_duration.record(elapsed.as_secs_f64());

                                let _ = tx.send(Some(pending));
                            } else {
                                match apply_outcome {
                                    BuildApplyOutcome::RejectedPendingSequenceMismatch { .. } => {
                                        self.metrics
                                            .build_reject_pending_sequence_mismatch
                                            .increment(1);
                                    }
                                    BuildApplyOutcome::RejectedPendingRevisionStale { .. } => {
                                        self.metrics
                                            .build_reject_pending_revision_stale
                                            .increment(1);
                                    }
                                    BuildApplyOutcome::RejectedCachedSequenceMissing { .. } => {
                                        self.metrics
                                            .build_reject_cached_sequence_missing
                                            .increment(1);
                                    }
                                    BuildApplyOutcome::SkippedNoBuildResult => {
                                        self.metrics
                                            .build_reject_missing_build_result
                                            .increment(1);
                                    }
                                    BuildApplyOutcome::AppliedPending
                                    | BuildApplyOutcome::AppliedCached { .. } => {}
                                }
                                trace!(
                                    target: "flashblocks",
                                    ?apply_outcome,
                                    "Discarding build side effects due to rejected completion apply"
                                );
                            }
                        }
                        Ok(None) => {
                            trace!(target: "flashblocks", "Build job returned None");
                        }
                        Err(err) => {
                            warn!(target: "flashblocks", %err, "Build job failed");
                            self.sequences.on_build_failed(job.ticket);
                        }
                    }

                    // Drain runnable work after each completion instead of waiting for another
                    // external event.
                    self.schedule_followup_build();
                }

                // Event 2: New flashblock arrives (batch process all ready flashblocks)
                result = self.incoming_flashblock_rx.next(), if stream_backoff.is_none() => {
                    match result {
                        Some(Ok(flashblock)) => {
                            // Process first flashblock
                            self.process_flashblock(flashblock);

                            // Batch process all other immediately available flashblocks, stopping
                            // at an error so it gets the same backoff as one received alone.
                            let mut stream_error = false;
                            while let Some(result) = self.incoming_flashblock_rx.next().now_or_never().flatten() {
                                match result {
                                    Ok(fb) => self.process_flashblock(fb),
                                    Err(err) => {
                                        self.metrics.stream_errors.increment(1);
                                        warn!(
                                            target: "flashblocks",
                                            %err,
                                            retry_period = CONNECTION_BACKOUT_PERIOD.as_secs(),
                                            "Error receiving flashblock"
                                        );
                                        stream_error = true;
                                        break;
                                    }
                                }
                            }

                            // Schedules the flashblocks already received before backing off.
                            self.try_start_build_job();
                            if stream_error {
                                stream_backoff = Some(Box::pin(sleep(CONNECTION_BACKOUT_PERIOD)));
                            }
                        }
                        Some(Err(err)) => {
                            self.metrics.stream_errors.increment(1);
                            warn!(
                                target: "flashblocks",
                                %err,
                                retry_period = CONNECTION_BACKOUT_PERIOD.as_secs(),
                                "Error receiving flashblock"
                            );
                            stream_backoff = Some(Box::pin(sleep(CONNECTION_BACKOUT_PERIOD)));
                        }
                        None => {
                            warn!(target: "flashblocks", "Flashblock stream ended");
                            break;
                        }
                    }
                }

                // Event 3: Stream backoff elapsed
                () = async { stream_backoff.as_mut().expect("guarded by precondition").await },
                    if stream_backoff.is_some() =>
                {
                    stream_backoff = None;
                }
            }
        }
    }

    /// Attempts to start the next build after a completion and records outcome metrics.
    fn schedule_followup_build(&mut self) {
        self.metrics.drain_followup_attempts.increment(1);
        if self.try_start_build_job() {
            self.metrics.drain_followup_started.increment(1);
        } else {
            self.metrics.drain_followup_noop.increment(1);
        }
    }

    /// Processes a single flashblock: notifies subscribers, records metrics, and inserts into
    /// sequence.
    fn process_flashblock(&mut self, flashblock: FlashBlock) {
        self.notify_received_flashblock(&flashblock);

        if flashblock.index == 0 {
            self.metrics.last_flashblock_length.record(self.sequences.pending().count() as f64);
        }

        if let Err(err) = self.sequences.insert_flashblock(flashblock) {
            debug!(target: "flashblocks", %err, "Failed to insert flashblock");
        }
    }

    /// Notifies all subscribers about the received flashblock.
    fn notify_received_flashblock(&self, flashblock: &FlashBlock) {
        if self.received_flashblocks_tx.receiver_count() > 0 {
            let _ = self.received_flashblocks_tx.send(Arc::new(flashblock.clone()));
        }
    }

    /// Attempts to build a block if no job is currently running and a buildable sequence exists.
    fn try_start_build_job(&mut self) -> bool {
        if self.job.is_some() {
            return false; // Already building
        }

        let Some(latest) = self.builder.provider().latest_header().ok().flatten() else {
            return false;
        };

        // Prefer parent-hash-specific speculative context for the current pending sequence.
        // Fall back to the latest speculative state when no exact parent match is found.
        let pending_parent = self
            .sequences
            .pending()
            .payload_base()
            .and_then(|base| self.pending_states.get_state_for_parent(base.parent_hash).cloned())
            .or_else(|| self.pending_states.current().cloned());

        let Some(candidate) =
            self.sequences.next_buildable_args(latest.hash(), latest.timestamp(), pending_parent)
        else {
            return false; // Nothing buildable
        };
        let ticket = candidate.ticket;
        let args = candidate.args;

        // Spawn build job
        let fb_info = FlashBlockBuildInfo {
            parent_hash: args.base.parent_hash,
            index: args.last_flashblock_index,
            block_number: args.base.block_number,
        };
        self.metrics.current_block_height.set(fb_info.block_number as f64);
        self.metrics.current_index.set(fb_info.index as f64);
        let _ = self.in_progress_tx.send(Some(fb_info));

        // Take ownership of the transaction cache for the spawned task
        let mut tx_cache = std::mem::take(&mut self.tx_cache);

        let (result_tx, result_rx) = oneshot::channel();
        let builder = self.builder.clone();
        self.spawner.spawn_blocking(move || {
            let result = builder.execute(args, Some(&mut tx_cache));
            let _ = result_tx.send((result, tx_cache));
        });
        self.job = Some(BuildJob { start_time: Instant::now(), ticket, result_rx });
        true
    }
}

/// Information for a flashblock currently built
#[derive(Debug, Clone, Copy)]
pub struct FlashBlockBuildInfo {
    /// Parent block hash
    pub parent_hash: B256,
    /// Flashblock index within the current block's sequence
    pub index: u64,
    /// Block number of the flashblock being built.
    pub block_number: u64,
}

/// A running build job with metadata for tracking.
#[derive(Debug)]
struct BuildJob<N: NodePrimitives> {
    /// When the job was started.
    start_time: Instant,
    /// Opaque ticket identifying the exact sequence snapshot targeted by this build job.
    ticket: BuildTicket,
    /// Receiver for the build result and returned transaction cache.
    #[allow(clippy::type_complexity)]
    result_rx: oneshot::Receiver<(eyre::Result<Option<BuildResult<N>>>, TransactionCache<N>)>,
}

#[derive(Metrics)]
#[metrics(scope = "flashblock_service")]
struct FlashBlockServiceMetrics {
    /// The last complete length of flashblocks per block.
    last_flashblock_length: Histogram,
    /// The duration applying flashblock state changes in seconds.
    execution_duration: Histogram,
    /// Current block height.
    current_block_height: Gauge,
    /// Current flashblock index.
    current_index: Gauge,
    /// Number of errors from the subblocks stream, idle-timeout reconnects included.
    stream_errors: Counter,
    /// Number of completions rejected because pending sequence identity no longer matched.
    build_reject_pending_sequence_mismatch: Counter,
    /// Number of completions rejected because pending revision no longer matched.
    build_reject_pending_revision_stale: Counter,
    /// Number of completions rejected because referenced cached sequence was missing.
    build_reject_cached_sequence_missing: Counter,
    /// Number of completions skipped due to missing build result payload.
    build_reject_missing_build_result: Counter,
    /// Number of follow-up drain scheduling attempts after build completion.
    drain_followup_attempts: Counter,
    /// Number of follow-up attempts that successfully started another build.
    drain_followup_started: Counter,
    /// Number of follow-up attempts where no buildable work was available.
    drain_followup_noop: Counter,
}

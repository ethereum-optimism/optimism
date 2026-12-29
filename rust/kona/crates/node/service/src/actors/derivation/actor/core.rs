//! [`NodeActor`] implementation for the derivation sub-routine.

use crate::{
    DerivationActorRequest, DerivationEngineClient, DerivationState, DerivationStateMachine,
    DerivationStateTransitionError, DerivationStateUpdate, Metrics, NodeActor,
    actors::derivation::L2Finalizer,
};
use alloy_eips::BlockNumHash;
use async_trait::async_trait;
use kona_derive::{
    ActivationSignal, ChainProvider, Pipeline, PipelineError, PipelineErrorKind, ResetError,
    ResetSignal, Signal, SignalReceiver, StepResult,
};
use kona_engine::FinalizeBlockId;
use kona_protocol::{BlockInfo, L2BlockInfo, OpAttributesWithParent};
use kona_safedb::{SafeDb, SafeDbError};
use std::{sync::Arc, time::Duration};
use thiserror::Error;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

/// The [`NodeActor`] for the derivation sub-routine.
///
/// This actor is responsible for receiving messages from [`NodeActor`]s and stepping the
/// derivation pipeline forward to produce new payload attributes. The actor then sends the payload
/// to the [`NodeActor`] responsible for the execution sub-routine.
#[derive(Debug)]
pub struct DerivationActor<DerivationEngineClient_, PipelineSignalReceiver, L1Provider>
where
    DerivationEngineClient_: DerivationEngineClient,
    PipelineSignalReceiver: Pipeline + SignalReceiver,
    L1Provider: ChainProvider,
{
    /// The channel on which all inbound requests are received by the [`DerivationActor`].
    inbound_request_rx: mpsc::Receiver<DerivationActorRequest>,
    /// The Engine client used to interact with the engine.
    engine_client: DerivationEngineClient_,

    /// The derivation pipeline.
    pub(super) pipeline: PipelineSignalReceiver,
    /// Publishes the pipeline's origin: the L1 block that derivation has reached.
    derivation_origin_tx: watch::Sender<Option<BlockInfo>>,
    /// The state machine controlling when derivation can occur.
    pub(super) derivation_state_machine: DerivationStateMachine,
    /// The [`L2Finalizer`] tracks derived L2 blocks awaiting finalization.
    pub(crate) finalizer: L2Finalizer,
    /// L1 provider to check that L1 blocks are canonical before an L2 block is finalized.
    pub(super) l1_provider: L1Provider,
    /// Records the safe head reached as of each locally derived L1 block.
    safe_db: Option<Arc<dyn SafeDb>>,
    /// Genesis is safe from L1 block zero, even when the configured L1 genesis is later.
    l1_block_zero: BlockNumHash,
    /// The attributes sent to the engine and not yet confirmed as a safe head.
    pub(super) attributes_awaiting_confirmation: Option<OpAttributesWithParent>,
    /// A pipeline reset that has not yet succeeded. Derivation must not resume before it does.
    pending_reset: Option<PendingReset>,
}

/// A pipeline reset that has not yet succeeded.
#[derive(Debug)]
enum PendingReset {
    /// The engine was asked for a reset head: the last one was reorged out of the L2 chain, or an
    /// L1 block that finalization depends on is not canonical.
    AwaitingFreshHead,
    /// The reset signal failed temporarily and is retried with backoff.
    Retry(ScheduledRetry),
}

/// A reset signal retried after a temporary failure.
#[derive(Debug)]
struct ScheduledRetry {
    attempts: u32,
    retry_at: Instant,
    signal: ResetSignal,
}

impl ScheduledRetry {
    /// op-node retries a temporarily failed reset through its exponential step backoff, capped
    /// at ten seconds.
    const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);
    const MIN_RETRY_DELAY: Duration = Duration::from_millis(100);

    fn first(signal: ResetSignal) -> Self {
        Self::with_attempts(signal, 1)
    }

    fn retried(&self) -> Self {
        Self::with_attempts(self.signal, self.attempts + 1)
    }

    fn with_attempts(signal: ResetSignal, attempts: u32) -> Self {
        Self { attempts, retry_at: Instant::now() + Self::retry_delay(attempts), signal }
    }

    fn retry_delay(attempts: u32) -> Duration {
        let doublings = attempts.saturating_sub(1).min(16);
        Self::MIN_RETRY_DELAY.saturating_mul(1 << doublings).min(Self::MAX_RETRY_DELAY)
    }
}

impl<DerivationEngineClient_, PipelineSignalReceiver, L1Provider>
    DerivationActor<DerivationEngineClient_, PipelineSignalReceiver, L1Provider>
where
    DerivationEngineClient_: DerivationEngineClient,
    PipelineSignalReceiver: Pipeline + SignalReceiver,
    L1Provider: ChainProvider + Send,
{
    /// Creates a new instance of the [`DerivationActor`].
    pub fn new(
        engine_client: DerivationEngineClient_,
        inbound_request_rx: mpsc::Receiver<DerivationActorRequest>,
        pipeline: PipelineSignalReceiver,
        l1_provider: L1Provider,
        safe_db: Option<Arc<dyn SafeDb>>,
        l1_block_zero: BlockNumHash,
        derivation_origin_tx: watch::Sender<Option<BlockInfo>>,
    ) -> Self {
        Self {
            pipeline,
            derivation_origin_tx,
            inbound_request_rx,
            engine_client,
            derivation_state_machine: DerivationStateMachine::default(),
            finalizer: L2Finalizer::default(),
            l1_provider,
            safe_db,
            l1_block_zero,
            attributes_awaiting_confirmation: None,
            pending_reset: None,
        }
    }

    /// Forwards an activation or channel flush to the pipeline. Either failure leaves the
    /// derivation state intact, so it is logged and the actor continues. A reset is handled by
    /// [`Self::reset_pipeline_and_resume`] instead.
    pub(super) async fn forward_non_reset_signal(&mut self, signal: Signal) {
        match self.pipeline.signal(signal).await {
            Ok(()) => info!(target: "derivation", ?signal, "[SIGNAL] Executed Successfully"),
            Err(e) => {
                error!(target: "derivation", ?e, ?signal, "Failed to signal derivation pipeline")
            }
        }
        self.publish_origin();
    }

    /// Resets the pipeline to the engine's safe head, adopts that head, and resumes derivation.
    ///
    /// `SafeDB` is truncated before the pipeline resets, so derivation must not resume until the
    /// pipeline reset has succeeded; [`Self::attempt_derivation`] holds while a reset is pending,
    /// whichever actor requested it. Like op-node, a temporary pipeline failure, such as an L2
    /// RPC error while the pipeline walks back to its L1 origin, schedules a retry with backoff,
    /// and a reset head that was reorged out asks the engine for a fresh one. Only a critical
    /// failure stops the actor.
    pub(super) async fn reset_pipeline_and_resume(
        &mut self,
        reset: ResetSignal,
    ) -> Result<(), DerivationError> {
        self.derivation_origin_tx.send_replace(None);
        self.finalizer.clear();
        self.attributes_awaiting_confirmation = None;
        self.truncate_safe_db(reset.l2_safe_head, "engine reset")?;
        match self.pipeline.signal(Signal::Reset(reset)).await {
            Ok(()) => info!(target: "derivation", ?reset, "[SIGNAL] Executed Successfully"),
            Err(PipelineErrorKind::Temporary(error)) => {
                self.schedule_reset_retry(reset, error);
                return Ok(());
            }
            Err(PipelineErrorKind::Reset(error)) => {
                return self.request_fresh_reset_head(reset, error).await;
            }
            Err(error @ PipelineErrorKind::Critical(_)) => {
                error!(target: "derivation", ?error, ?reset, "Failed to reset derivation pipeline");
                metrics::counter!(Metrics::DERIVATION_CRITICAL_ERROR).increment(1);
                return Err(error.into());
            }
        }
        self.pending_reset = None;
        metrics::gauge!(Metrics::DERIVATION_PENDING_RESET_ATTEMPTS).set(0.0);
        self.derivation_origin_tx.send_replace(self.pipeline.origin());
        self.derivation_state_machine.update(&DerivationStateUpdate::SignalProcessed)?;
        // Adopt the reset head and resume in this request. A separate confirmation could arrive
        // after an L1 update has already resumed derivation.
        self.derivation_state_machine
            .update(&DerivationStateUpdate::NewAttributesConfirmed(Box::new(reset.l2_safe_head)))?;
        self.attempt_derivation().await
    }

    /// Schedules `reset` to be signaled again after a backoff that grows with each failed
    /// attempt of that same signal.
    fn schedule_reset_retry(&mut self, reset: ResetSignal, error: PipelineError) {
        let retry = match self.pending_reset.take() {
            Some(PendingReset::Retry(retry)) if retry.signal == reset => retry.retried(),
            _ => ScheduledRetry::first(reset),
        };
        warn!(
            target: "derivation",
            ?error,
            ?reset,
            attempt = retry.attempts,
            retry_delay = ?ScheduledRetry::retry_delay(retry.attempts),
            "Pipeline reset failed temporarily; scheduling a retry"
        );
        metrics::gauge!(Metrics::DERIVATION_PENDING_RESET_ATTEMPTS).set(f64::from(retry.attempts));
        self.pending_reset = Some(PendingReset::Retry(retry));
    }

    /// Asks the engine for a fresh reset head. The pipeline could not walk back from the head in
    /// `reset`, so signaling it again cannot succeed; like op-node, that failure starts a new
    /// reset rather than a retry.
    async fn request_fresh_reset_head(
        &mut self,
        reset: ResetSignal,
        error: ResetError,
    ) -> Result<(), DerivationError> {
        warn!(
            target: "derivation",
            ?error,
            ?reset,
            "Pipeline reset head is no longer canonical; requesting a fresh engine reset"
        );
        self.request_engine_reset().await
    }

    /// Asks the engine for a reset head, and holds derivation until the pipeline was reset to it.
    async fn request_engine_reset(&mut self) -> Result<(), DerivationError> {
        // Like op-node, report no origin until the reset sets a new one.
        self.derivation_origin_tx.send_replace(None);
        self.pending_reset = Some(PendingReset::AwaitingFreshHead);
        metrics::gauge!(Metrics::DERIVATION_PENDING_RESET_ATTEMPTS).set(0.0);
        self.engine_client.reset_engine_forkchoice().await.map_err(|e| {
            error!(target: "derivation", ?e, "Failed to send reset request");
            DerivationError::Sender(Box::new(e))
        })
    }

    async fn retry_pending_reset(&mut self) -> Result<(), DerivationError> {
        let Some(PendingReset::Retry(retry)) = &self.pending_reset else {
            return Ok(());
        };
        let reset = retry.signal;
        info!(target: "derivation", ?reset, attempt = retry.attempts + 1, "Retrying pipeline reset");
        self.reset_pipeline_and_resume(reset).await
    }

    /// Refreshes an established origin without republishing one invalidated by a reset.
    fn publish_origin(&self) {
        let pipeline_origin = self.pipeline.origin();
        self.derivation_origin_tx.send_if_modified(|origin| {
            if origin.is_some() && *origin != pipeline_origin {
                *origin = pipeline_origin;
                true
            } else {
                false
            }
        });
    }

    /// Attempts to step the derivation pipeline forward as much as possible in order to produce the
    /// next safe payload.
    pub(super) async fn produce_next_attributes(
        &mut self,
    ) -> Result<OpAttributesWithParent, DerivationError> {
        // As we start the safe head at the disputed block's parent, we step the pipeline until the
        // first attributes are produced. All batches at and before the safe head will be
        // dropped, so the first payload will always be the disputed one.
        loop {
            let step =
                self.pipeline.step(self.derivation_state_machine.last_confirmed_safe_head()).await;
            // A failed step can also move the origin, as a Holocene activation does.
            self.publish_origin();
            match step {
                StepResult::PreparedAttributes => { /* continue; attributes will be sent off. */ }
                StepResult::AdvancedOrigin => {
                    let origin =
                        self.pipeline.origin().ok_or(PipelineError::MissingOrigin.crit())?.number;

                    metrics::counter!(Metrics::DERIVATION_L1_ORIGIN).absolute(origin);
                    debug!(target: "derivation", l1_block = origin, "Advanced L1 origin");
                }
                StepResult::OriginAdvanceErr(e) | StepResult::StepFailed(e) => {
                    match e {
                        PipelineErrorKind::Temporary(e) => {
                            // NotEnoughData is transient, and doesn't imply we need to wait for
                            // more data. We can continue stepping until we receive an Eof.
                            if matches!(e, PipelineError::NotEnoughData) {
                                continue;
                            }

                            debug!(
                                target: "derivation",
                                "Exhausted data source for now; Yielding until the chain has extended."
                            );
                            return Err(DerivationError::Yield);
                        }
                        PipelineErrorKind::Reset(e) => {
                            warn!(target: "derivation", "Derivation pipeline is being reset: {e}");

                            if matches!(e, ResetError::HoloceneActivation) {
                                self.pipeline
                                    .signal(Signal::Activation(ActivationSignal {
                                        l2_safe_head: self
                                            .derivation_state_machine
                                            .last_confirmed_safe_head(),
                                    }))
                                    .await?;
                            } else {
                                if let ResetError::ReorgDetected(expected, new) = e {
                                    warn!(
                                        target: "derivation",
                                        "L1 reorg detected! Expected: {expected} | New: {new}"
                                    );

                                    metrics::counter!(Metrics::L1_REORG_COUNT).increment(1);
                                }
                                // Like op-node, report no origin until the reset sets a new one.
                                self.derivation_origin_tx.send_replace(None);
                                self.engine_client.reset_engine_forkchoice().await.map_err(|e| {
                                    error!(target: "derivation", ?e, "Failed to send reset request");
                                    DerivationError::Sender(Box::new(e))
                                })?;
                                self.derivation_state_machine
                                    .update(&DerivationStateUpdate::SignalNeeded)?;
                                return Err(DerivationError::Yield);
                            }
                        }
                        PipelineErrorKind::Critical(_) => {
                            error!(target: "derivation", "Critical derivation error: {e}");
                            metrics::counter!(Metrics::DERIVATION_CRITICAL_ERROR).increment(1);
                            return Err(e.into());
                        }
                    }
                }
            }

            // If there are any new attributes, send them to the execution actor.
            if let Some(attrs) = self.pipeline.next() {
                return Ok(attrs);
            }
        }
    }

    pub(super) async fn handle_derivation_actor_request(
        &mut self,
        request_type: DerivationActorRequest,
    ) -> Result<(), DerivationError> {
        match request_type {
            DerivationActorRequest::ProcessEngineSignalRequest(signal) => match *signal {
                Signal::Reset(reset) => self.reset_pipeline_and_resume(reset).await?,
                Signal::Activation(_) => {
                    self.forward_non_reset_signal(*signal).await;
                    self.derivation_state_machine
                        .update(&DerivationStateUpdate::SignalProcessed)?;
                }
                // A channel flush leaves the outstanding engine confirmation pending.
                Signal::FlushChannel => self.forward_non_reset_signal(*signal).await,
            },
            DerivationActorRequest::ProcessFinalizedL1Block(finalized_l1_block) => {
                self.finalizer.observe_finalized_l1(*finalized_l1_block);
                self.try_finalize().await?;
            }
            DerivationActorRequest::ProcessL1HeadUpdateRequest(l1_head) => {
                info!(target: "derivation", l1_head = ?*l1_head, "Processing l1 head update");

                self.derivation_state_machine.update(&DerivationStateUpdate::L1DataReceived)?;

                // A block that became safe after L1 finality last moved is finalized on the next
                // L1 head update instead of waiting for L1 finality to move again. This runs on
                // every L1 head while derivation is idle, unlike op-node, which retries at most
                // once per 64 L1 blocks of progress. Outside `Deriving` the queue can still hold
                // blocks from before an engine reset that this actor has not been signaled yet.
                if self.derivation_state_machine.current_state() == DerivationState::Deriving {
                    self.try_finalize().await?;
                }

                self.attempt_derivation().await?;
            }
            DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(safe_head) => {
                info!(target: "derivation", safe_head = ?*safe_head, "Received safe head from engine.");
                self.derivation_state_machine
                    .update(&DerivationStateUpdate::NewAttributesConfirmed(safe_head.clone()))?;
                self.settle_derived_attributes(*safe_head)?;

                self.attempt_derivation().await?;
            }
            DerivationActorRequest::ProcessEngineSyncCompletionRequest(safe_head) => {
                info!(target: "derivation", "Engine finished syncing, starting derivation.");
                self.derivation_state_machine
                    .update(&DerivationStateUpdate::ELSyncCompleted(safe_head.clone()))?;
                self.truncate_safe_db(*safe_head, "EL sync completion")?;

                self.attempt_derivation().await?;
            }
        }

        Ok(())
    }

    /// Records and queues for finalization the attributes that `safe_head` confirms.
    ///
    /// A head that confirms nothing pending was adopted by the engine rather than derived here,
    /// so there is nothing to record. Finalization is queued only once the record is written, so
    /// the engine's finalized head can never run ahead of the recorded history.
    pub(super) fn settle_derived_attributes(
        &mut self,
        safe_head: L2BlockInfo,
    ) -> Result<(), DerivationError> {
        let Some(attributes) = self.attributes_awaiting_confirmation.take() else {
            debug!(
                target: "derivation",
                safe_head = safe_head.block_info.number,
                "Safe head confirms no derived attributes"
            );
            return Ok(());
        };
        if !attributes_produce(&attributes, &safe_head) {
            warn!(
                target: "derivation",
                expected = attributes.block_number(),
                safe_head = safe_head.block_info.number,
                "Safe head does not match the derived attributes awaiting confirmation"
            );
            return Ok(());
        }
        if let (Some(database), Some(derived_from)) = (&self.safe_db, attributes.derived_from) {
            debug!(target: "derivation", l1_block = derived_from.number, safe_head = safe_head.block_info.number, "Recording safe head");
            database.safe_head_updated(safe_head, derived_from.id()).inspect_err(|error| {
                error!(target: "derivation", %error, l1_block = derived_from.number, safe_head = safe_head.block_info.number, "Failed to record safe head");
            })?;
            debug!(target: "derivation", l1_block = derived_from.number, safe_head = safe_head.block_info.number, "Recorded safe head");
        }
        self.finalizer.enqueue_for_finalization(&attributes);
        Ok(())
    }

    pub(super) fn truncate_safe_db(
        &self,
        resume_head: L2BlockInfo,
        reason: &str,
    ) -> Result<(), SafeDbError> {
        let Some(database) = &self.safe_db else {
            return Ok(());
        };
        debug!(target: "derivation", reason, resume_head = resume_head.block_info.number, "Reading safe head database tip before truncation");
        match database.last_entry() {
            Ok(tip) if tip.safe_head.number < resume_head.block_info.number => {
                warn!(target: "derivation", reason, resume_head = resume_head.block_info.number, tip = tip.safe_head.number, "Safe head database tip is below the resume point; clearing history to avoid a gap");
                database.clear().inspect_err(|error| {
                    error!(target: "derivation", %error, reason, resume_head = resume_head.block_info.number, "Failed to clear safe head database");
                })?;
                info!(target: "derivation", reason, resume_head = resume_head.block_info.number, "Cleared safe head database");
                return Ok(());
            }
            Ok(tip) => {
                debug!(target: "derivation", reason, tip = tip.safe_head.number, "Read safe head database tip")
            }
            Err(SafeDbError::NotFound) => {
                debug!(target: "derivation", reason, "Safe head database has no recorded history")
            }
            Err(error) => {
                warn!(target: "derivation", %error, reason, resume_head = resume_head.block_info.number, "Failed to read safe head database tip before truncation")
            }
        }
        info!(target: "derivation", reason, resume_head = resume_head.block_info.number, "Truncating safe head database");
        database.safe_head_reset(resume_head).inspect_err(|error| {
            error!(target: "derivation", %error, reason, resume_head = resume_head.block_info.number, "Failed to truncate safe head database");
        })?;
        info!(target: "derivation", reason, resume_head = resume_head.block_info.number, "Truncated safe head database");
        if resume_head.block_info.id() == self.pipeline.rollup_config().genesis.l2 {
            debug!(target: "derivation", reason, l1_block = 0, safe_head = resume_head.block_info.number, "Recording genesis safe head");
            database.safe_head_updated(resume_head, self.l1_block_zero).inspect_err(|error| {
                error!(target: "derivation", %error, reason, safe_head = resume_head.block_info.number, "Failed to record genesis safe head");
            })?;
            info!(target: "derivation", reason, safe_head = resume_head.block_info.number, "Recorded genesis safe head at L1 block zero");
        }
        Ok(())
    }

    /// Finalizes the highest derived L2 block whose L1 inputs are finalized, if there is one.
    ///
    /// The [`L2Finalizer`] compares L1 block numbers only, so the finalized L1 block and the L1
    /// block that the L2 block was derived from are first checked against the canonical L1 chain.
    /// Like op-node, a mismatch resets the engine and the pipeline instead, and a failed lookup
    /// does neither: the L2 block stays queued, and the next L1 head or finalized L1 block tries
    /// again.
    async fn try_finalize(&mut self) -> Result<(), DerivationError> {
        let Some(candidate) = self.finalizer.next_candidate() else {
            return Ok(());
        };
        for expected in [candidate.finalized_l1, candidate.derived_from] {
            let canonical = match self.l1_provider.block_info_by_number(expected.number).await {
                Ok(block) => block.id(),
                Err(error) => {
                    warn!(target: "derivation", %error, l1_block = expected.number, "Failed to check that an L1 block is canonical; retrying finalization later");
                    return Ok(());
                }
            };
            if canonical == expected {
                continue;
            }
            // The pending reset clears the queue.
            if self.is_awaiting_reset() {
                return Ok(());
            }
            warn!(target: "derivation", ?expected, ?canonical, ?candidate, "L1 block that finalization depends on is not canonical; requesting an engine reset");
            if expected == candidate.finalized_l1 {
                // The queue is derived again after the reset. Checking it against the same L1 block
                // would reset again on every L1 head until L1 finality moves.
                self.finalizer.forget_finalized_l1();
            }
            return self.request_engine_reset().await;
        }
        self.finalize_l2_block_by_number(candidate.l2_block_number).await?;
        self.finalizer.remove_finalized(&candidate);
        Ok(())
    }

    /// Whether a reset was requested, by this actor or the pipeline, and has not yet succeeded.
    pub(super) fn is_awaiting_reset(&self) -> bool {
        self.pending_reset.is_some() ||
            self.derivation_state_machine.current_state() == DerivationState::AwaitingSignal
    }

    /// Asks the engine to finalize the L2 block at `l2_block_number`, the highest derived block
    /// whose L1 inputs are finalized.
    async fn finalize_l2_block_by_number(
        &self,
        l2_block_number: u64,
    ) -> Result<(), DerivationError> {
        debug!(target: "derivation", l2_block_number, "Sending L2 block to finalize to the engine");
        // Local L1-finality: the engine's own canonical chain is the authoritative source at this
        // height, so finalize by number.
        self.engine_client
            .send_finalized_l2_block(FinalizeBlockId::ByNumber(l2_block_number))
            .await
            .map_err(|e| DerivationError::Sender(Box::new(e)))
    }

    /// Attempts to process the next payload attributes.
    async fn attempt_derivation(&mut self) -> Result<(), DerivationError> {
        if self.derivation_state_machine.current_state() != DerivationState::Deriving {
            info!(target: "derivation", derivation_state=?self.derivation_state_machine, "Skipping derivation.");
            return Ok(());
        }
        if let Some(pending_reset) = &self.pending_reset {
            // SafeDB is already truncated to the reset head, so the pipeline must reset before
            // it is stepped. Wait for that reset the same way a drained data source is awaited.
            info!(target: "derivation", ?pending_reset, "Holding derivation until the pipeline reset succeeds.");
            self.derivation_state_machine.update(&DerivationStateUpdate::MoreDataNeeded)?;
            return Ok(());
        }

        info!(target: "derivation", derivation_state=?self.derivation_state_machine, "Attempting derivation.");

        // Advance the pipeline as much as possible, new data may be available or there still may be
        // payloads in the attributes queue.
        let payload_attributes = match self.produce_next_attributes().await {
            Ok(attrs) => attrs,
            Err(DerivationError::Yield) => {
                info!(target: "derivation", "Yielding derivation until more data is available.");
                self.derivation_state_machine.update(&DerivationStateUpdate::MoreDataNeeded)?;
                return Ok(());
            }
            Err(e) => {
                return Err(e);
            }
        };
        trace!(target: "derivation", ?payload_attributes, "Produced payload attributes.");

        self.derivation_state_machine.update(&DerivationStateUpdate::NewAttributesDerived(
            Box::new(payload_attributes.clone()),
        ))?;
        self.attributes_awaiting_confirmation = Some(payload_attributes.clone());

        // Send payload attributes out for processing.
        self.engine_client
            .send_safe_l2_signal(payload_attributes.into())
            .await
            .map_err(|e| DerivationError::Sender(Box::new(e)))?;

        Ok(())
    }
}

/// Whether `safe_head` is the block that `attributes` build on their parent.
fn attributes_produce(attributes: &OpAttributesWithParent, safe_head: &L2BlockInfo) -> bool {
    attributes.block_number() == safe_head.block_info.number &&
        attributes.parent.block_info.hash == safe_head.block_info.parent_hash
}

#[async_trait]
impl<DerivationEngineClient_, PipelineSignalReceiver, L1Provider> NodeActor
    for DerivationActor<DerivationEngineClient_, PipelineSignalReceiver, L1Provider>
where
    DerivationEngineClient_: DerivationEngineClient + 'static,
    PipelineSignalReceiver: Pipeline + SignalReceiver + Send + Sync + 'static,
    L1Provider: ChainProvider + Send + Sync + 'static,
{
    type Error = DerivationError;

    async fn step(&mut self) -> Result<(), Self::Error> {
        let retry_at = match &self.pending_reset {
            Some(PendingReset::Retry(retry)) => Some(retry.retry_at),
            Some(PendingReset::AwaitingFreshHead) | None => None,
        };
        let pending_reset_due = async move {
            match retry_at {
                Some(retry_at) => tokio::time::sleep_until(retry_at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // Inbound requests win, so a busy queue can hold a due retry past `retry_at`.
            // Requests are infrequent, so that delay is accepted.
            biased;
            request = self.inbound_request_rx.recv() => {
                let request = request.ok_or_else(|| {
                    error!(
                        target: "derivation",
                        "DerivationActor inbound request receiver closed unexpectedly",
                    );
                    DerivationError::RequestReceiveFailed
                })?;
                self.handle_derivation_actor_request(request).await
            }
            () = pending_reset_due => self.retry_pending_reset().await,
        }
    }
}

/// An error from the [`DerivationActor`].
#[derive(Error, Debug)]
pub enum DerivationError {
    /// An error originating from the derivation pipeline.
    #[error(transparent)]
    Pipeline(#[from] PipelineErrorKind),
    /// Waiting for more data to be available.
    #[error("Waiting for more data to be available")]
    Yield,
    /// An error originating from the broadcast sender.
    #[error("Failed to send event to broadcast sender: {0}")]
    Sender(Box<dyn std::error::Error>),
    /// Failed to receive inbound request
    #[error("Failed to receive inbound request")]
    RequestReceiveFailed,
    /// A safe head database write failed. The actor stops rather than leave a gap that later
    /// queries would serve as an older safe head.
    #[error("safe head db write failed")]
    SafeDbError(#[from] SafeDbError),
    /// An invalid state transition occurred.
    #[error(transparent)]
    StateTransitionError(#[from] DerivationStateTransitionError),
}

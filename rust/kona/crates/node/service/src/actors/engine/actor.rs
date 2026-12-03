use crate::{
    BuildRequest, CanonicalizeRequest, EngineDerivationClient, EngineError, NodeActor, SealRequest,
};
use async_trait::async_trait;
use kona_derive::{ResetSignal, Signal};
use kona_engine::{
    BuildTask, CanonicalizeTask, ConsolidateTask, DeniedBlocks, DeniedBlocksSender, DenyTask,
    Engine, EngineActorRequest, EngineClient, EngineTask, EngineTaskError, EngineTaskErrorSeverity,
    EngineTaskErrors, FinalizeBlockId, FinalizeTask, ImportedBlockSink, InsertTask, OpStackTask,
    PromoteTask, SealTask, UndoRequest, UndoTask, VerifierFinality, VerifierHead,
    l1_block_is_canonical, verifier_activation_timestamp,
};
use kona_genesis::RollupConfig;
use kona_protocol::L2BlockInfo;
use std::sync::Arc;
use tokio::{
    sync::{mpsc, watch},
    time::{self, Duration, Instant},
};

#[cfg(test)]
#[path = "queue_tests.rs"]
mod queue_tests;

/// The delay before the first retry after a dependency failure; a clean drain resets the backoff
/// to it.
pub(crate) const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(100);

/// The cap on the doubling retry delay, keeping recovery responsive.
pub(crate) const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);

/// A finality input of the [`EngineActor`].
#[derive(Debug)]
enum FinalityUpdate {
    /// The highest L2 block derived from finalized L1 data.
    L1(FinalizeBlockId),
    /// A cross-chain verifier's finalized head.
    Verifier(VerifierHead),
}

/// Responsible for managing the operations sent to the execution layer's Engine API. To accomplish
/// this, it uses the [`Engine`] task queue to order Engine API  interactions based off of
/// the [`Ord`] implementation of [`EngineTask`].
#[derive(Debug)]
pub struct EngineActor<DerivationClient>
where
    DerivationClient: EngineDerivationClient,
{
    /// The client used to send messages to the [`crate::DerivationActor`].
    derivation_client: DerivationClient,
    /// Whether the EL sync is complete. This should only ever go from false to true.
    el_sync_complete: bool,
    /// The last local-safe head sent to the derivation actor.
    last_engine_safe_head_sent: L2BlockInfo,
    /// The error of the last skipped engine task, so an identical repeat logs no new warning
    /// until a reset changes the state the task was judged against.
    last_skipped_task_error: Option<String>,
    /// A channel to use to relay the current unsafe head.
    /// ## Note
    /// This is `Some` when the node is in sequencer mode, and `None` when the node is in validator
    /// mode.
    unsafe_head_tx: Option<watch::Sender<L2BlockInfo>>,

    /// The [`RollupConfig`] used to build tasks.
    rollup: Arc<RollupConfig>,
    /// An [`EngineClient`] used for creating engine tasks.
    client: Arc<EngineClient>,
    /// The [`Engine`] task queue.
    engine: Engine,
    /// The inbound request channel.
    inbound_request_rx: mpsc::Receiver<EngineActorRequest>,
    /// Where to hand every imported block, so the derivation providers can read it locally
    /// instead of fetching it back from the execution layer.
    block_sink: Arc<dyn ImportedBlockSink>,
    /// A reset is retained until successful; RPC failure must not lose the request.
    reset_pending: bool,
    /// Callers waiting for the retained reset to finish.
    reset_waiters: Vec<mpsc::Sender<crate::EngineClientResult<()>>>,
    /// Earliest next attempt after a dependency failure.
    retry_at: Instant,
    /// Exponentially increasing retry delay, capped to keep recovery responsive.
    retry_delay: Duration,
    /// The blocks a cross-chain verifier denied, which derived attributes never import.
    denied: DeniedBlocks,
    /// Publishes the verifier's denied blocks to `denied`, when the node follows a verifier.
    denied_sender: Option<DeniedBlocksSender>,
    /// The finality of a node following a verifier, which combines the verifier's finalized head
    /// with the node's own L1 finality.
    verifier_finality: Option<VerifierFinality>,
}

impl<DerivationClient> EngineActor<DerivationClient>
where
    DerivationClient: EngineDerivationClient + 'static,
{
    /// Constructs a new [`EngineActor`] from the params.
    pub fn new(
        client: Arc<EngineClient>,
        config: Arc<RollupConfig>,
        derivation_client: DerivationClient,
        engine: Engine,
        unsafe_head_tx: Option<watch::Sender<L2BlockInfo>>,
        inbound_request_rx: mpsc::Receiver<EngineActorRequest>,
        block_sink: Arc<dyn ImportedBlockSink>,
    ) -> Self {
        Self {
            client,
            derivation_client,
            el_sync_complete: false,
            engine,
            last_engine_safe_head_sent: L2BlockInfo::default(),
            last_skipped_task_error: None,
            rollup: config,
            unsafe_head_tx,
            inbound_request_rx,
            block_sink,
            reset_pending: false,
            reset_waiters: Vec::new(),
            retry_at: Instant::now(),
            retry_delay: INITIAL_RETRY_DELAY,
            denied: DeniedBlocks::none(),
            denied_sender: None,
            verifier_finality: None,
        }
    }

    /// Makes the engine follow a cross-chain verifier. Derivation consults the verifier's denied
    /// blocks, which arrive as [`EngineActorRequest::ProcessDeniedBlocks`]; until the first
    /// arrive, no derived block is imported. Finality is the verifier's finalized head, from
    /// [`EngineActorRequest::ProcessVerifiedFinalizedHead`], bounded by the node's own L1
    /// finality, from [`EngineActorRequest::ProcessFinalizedL2Block`]; see [`VerifierFinality`].
    pub fn following_verifier(self) -> Self {
        let (denied_sender, denied) =
            DeniedBlocks::from_verifier(verifier_activation_timestamp(&self.rollup));
        Self {
            denied,
            denied_sender: Some(denied_sender),
            verifier_finality: Some(VerifierFinality::default()),
            ..self
        }
    }

    /// Queues the finalization `update` asks for, see [`Self::finality_target`].
    fn finalize(&mut self, update: FinalityUpdate) {
        let Some(target) = self.finality_target(update) else { return };
        // A newer target supersedes the queued one, so finality polled while the engine is stalled
        // does not pile up.
        self.engine.enqueue_replacing(EngineTask::Finalize(Box::new(FinalizeTask::new(
            self.client.clone(),
            self.rollup.clone(),
            target,
        ))));
    }

    /// The block to finalize on `update`: the L1-finalized block itself, or, following a
    /// verifier, what the node's L1 finality and the verifier's finalized head finalize
    /// together, if above the finalized head.
    fn finality_target(&mut self, update: FinalityUpdate) -> Option<FinalizeBlockId> {
        let Some(finality) = &mut self.verifier_finality else {
            return match update {
                FinalityUpdate::L1(block_id) => Some(block_id),
                FinalityUpdate::Verifier(_) => {
                    warn!(target: "engine", "Ignoring a verifier's finalized head: the node follows no verifier");
                    None
                }
            };
        };
        match update {
            FinalityUpdate::L1(l1_finalized) => finality.on_l1_finalized(l1_finalized.number()),
            FinalityUpdate::Verifier(head) => finality.on_verifier_finalized(head),
        }
        let target = finality.target(&self.rollup)?;
        let finalized = self.engine.state().sync_state.finalized_head().block_info.number;
        (target.number() > finalized).then_some(target)
    }

    /// Logs a skipped task at `warn!` when its error differs from the last skip, and at `debug!`
    /// while the identical error repeats, so a target resubmitted on every poll warns once.
    fn log_skipped_task(&mut self, err: &EngineTaskErrors) {
        let message = err.to_string();
        if self.last_skipped_task_error.as_ref() == Some(&message) {
            debug!(target: "engine", %err, "Skipped the same engine task again");
            return;
        }
        warn!(target: "engine", %err, "Skipped an engine task that no longer applies");
        self.last_skipped_task_error = Some(message);
    }

    fn defer_retry(&mut self) {
        self.retry_at = Instant::now() + self.retry_delay;
        self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY_DELAY);
    }

    fn begin_reset(&mut self) {
        if !self.reset_pending {
            self.engine.clear();
            self.last_skipped_task_error = None;
            self.reset_pending = true;
            self.retry_at = Instant::now();
        }
    }

    async fn attempt_reset(&mut self) -> Result<(), EngineError> {
        match self.reset().await {
            Ok(()) => {
                self.reset_pending = false;
                self.retry_delay = INITIAL_RETRY_DELAY;
                if !self.el_sync_complete && self.engine.state().el_sync_finished {
                    self.mark_el_sync_complete_and_notify_derivation_actor().await?;
                }
            }
            Err(EngineError::EngineReset(err)) if err.is_temporary() => {
                warn!(target: "engine", %err, "Reset dependency unavailable; retaining reset");
                self.defer_retry();
            }
            Err(err) => return Err(err),
        }
        Ok(())
    }

    /// Resets the inner [`Engine`] and propagates the reset to the derivation actor.
    async fn reset(&mut self) -> Result<(), EngineError> {
        // Reset the engine.
        let l2_safe_head = self.engine.reset(self.client.clone(), self.rollup.clone()).await?;
        // The sequencer must observe the same reset head as RPC readers before its reset
        // acknowledgement can release a queued start command.
        self.publish_unsafe_head();

        // Derivation may be awaiting this reply with its inbound queue full of L1 updates.
        // Release those callers before awaiting delivery to that same queue. They transition
        // to AwaitingSignal before consuming the queued reset signal below.
        for waiter in self.reset_waiters.drain(..) {
            let _ = waiter.try_send(Ok(()));
        }

        // Signal the derivation actor to reset.
        let signal = Signal::Reset(ResetSignal { l2_safe_head });
        match self.derivation_client.send_signal(signal).await {
            Ok(_) => info!(target: "engine", "Sent reset signal to derivation actor"),
            Err(err) => {
                error!(target: "engine", ?err, "Failed to send reset signal to the derivation actor");
                return Err(EngineError::ChannelClosed);
            }
        }

        // The reset signal includes the recovered safe head. Derivation adopts it and resumes
        // while handling that message, so an intervening L1 update cannot overtake confirmation.
        self.last_engine_safe_head_sent = l2_safe_head;

        Ok(())
    }

    /// Publishes the current unsafe head to the sequencer without waiting on derivation.
    fn publish_unsafe_head(&self) {
        if let Some(unsafe_head_tx) = self.unsafe_head_tx.as_ref() {
            unsafe_head_tx.send_if_modified(|current_head| {
                let new_head = self.engine.state().sync_state.unsafe_head();
                if *current_head == new_head {
                    false
                } else {
                    *current_head = new_head;
                    true
                }
            });
        }
    }

    /// Drains the inner [`Engine`] task queue and attempts to update the safe head.
    async fn drain(&mut self) -> Result<(), EngineError> {
        match self.engine.drain().await {
            Ok(_) => {
                trace!(target: "engine", "[ENGINE] tasks drained");
                self.retry_delay = INITIAL_RETRY_DELAY;
            }
            Err(err) => {
                match err.severity() {
                    EngineTaskErrorSeverity::Critical => {
                        error!(target: "engine", ?err, "Critical error draining engine tasks");
                        return Err(err.into());
                    }
                    EngineTaskErrorSeverity::Reset => {
                        warn!(target: "engine", ?err, "Received reset request");
                        self.begin_reset();
                        return Ok(());
                    }
                    EngineTaskErrorSeverity::Flush => {
                        // This error is encountered when the engine API rejects a derived
                        // payload: its attributes at forkchoiceUpdated, or the payload at
                        // newPayload. Post-holocene, the payload is replaced by a
                        // "deposits-only" block. At the same time, the channel and any
                        // remaining buffered batches are flushed.
                        warn!(target: "engine", ?err, "Invalid payload, Flushing derivation pipeline.");
                        match self.derivation_client.send_signal(Signal::FlushChannel).await {
                            Ok(_) => {
                                debug!(target: "engine", "Sent flush signal to derivation actor")
                            }
                            Err(err) => {
                                error!(target: "engine", ?err, "Failed to send flush signal to the derivation actor.");
                                return Err(EngineError::ChannelClosed);
                            }
                        }
                    }
                    EngineTaskErrorSeverity::Temporary | EngineTaskErrorSeverity::Wait => {
                        trace!(target: "engine", ?err, "Engine task will be retried");
                        self.defer_retry();
                        return Ok(());
                    }
                    EngineTaskErrorSeverity::Skip => self.log_skipped_task(&err),
                    // The queue sets a waiting task aside rather than return its error.
                    EngineTaskErrorSeverity::AwaitDenials => {}
                    EngineTaskErrorSeverity::Rederive => {
                        warn!(target: "engine", %err, "Restarting derivation from the local-safe head");
                        return self.restart_derivation().await;
                    }
                }
            }
        }

        self.send_derivation_actor_safe_head_if_updated().await?;

        if !self.el_sync_complete && self.engine.state().el_sync_finished {
            if self.engine.state().sync_state.established_finalized_head().is_none() {
                self.begin_reset();
            } else {
                self.mark_el_sync_complete_and_notify_derivation_actor().await?;
            }
        }

        Ok(())
    }

    /// Restarts derivation from the local-safe head, which a task moved back. Like a reset, it
    /// drops the queued tasks, which were made for the derivation it abandons.
    async fn restart_derivation(&mut self) -> Result<(), EngineError> {
        self.engine.clear();
        self.last_skipped_task_error = None;
        let l2_safe_head = self.engine.state().sync_state.local_safe_head();
        let signal = Signal::Reset(ResetSignal { l2_safe_head });
        self.derivation_client.send_signal(signal).await.map_err(|err| {
            error!(target: "engine", ?err, "Failed to send reset signal to the derivation actor");
            EngineError::ChannelClosed
        })?;
        info!(target: "engine", local_safe = ?l2_safe_head.block_info.id(), "Restarted derivation from the local-safe head");
        self.last_engine_safe_head_sent = l2_safe_head;
        Ok(())
    }

    async fn mark_el_sync_complete_and_notify_derivation_actor(
        &mut self,
    ) -> Result<(), EngineError> {
        self.el_sync_complete = true;

        self.derivation_client
            .notify_sync_completed(self.engine.state().sync_state.local_safe_head())
            .await
            .map(|_| Ok(()))
            .map_err(|e| {
                error!(target: "engine", ?e, "Failed to notify sync completed");
                EngineError::ChannelClosed
            })?
    }

    /// Sends the [`crate::DerivationActor`] the local-safe head if it changed since the last send.
    ///
    /// Derivation continues from, and records, the head that L1 data made safe. That is the
    /// local-safe label; the safe label can lag it by cross-chain verification.
    async fn send_derivation_actor_safe_head_if_updated(&mut self) -> Result<(), EngineError> {
        let local_safe_head = self.engine.state().sync_state.local_safe_head();
        if local_safe_head == self.last_engine_safe_head_sent {
            info!(target: "engine", safe_head = ?local_safe_head, "Local-safe head unchanged");
            return Ok(());
        }

        self.derivation_client.send_new_engine_safe_head(local_safe_head).await.map_err(|e| {
            error!(target: "engine", ?e, "Failed to send new engine safe head");
            EngineError::ChannelClosed
        })?;

        info!(target: "engine", safe_head = ?local_safe_head, "Sent local-safe head to derivation");
        self.last_engine_safe_head_sent = local_safe_head;

        Ok(())
    }
}

#[async_trait]
impl<DerivationClient> NodeActor for EngineActor<DerivationClient>
where
    DerivationClient: EngineDerivationClient + 'static,
{
    type Error = EngineError;

    async fn step(&mut self) -> Result<(), Self::Error> {
        if Instant::now() >= self.retry_at {
            if self.reset_pending {
                self.attempt_reset().await?;
            } else {
                self.drain().await?;
            }
        }

        // If the unsafe head has updated, propagate it to the outbound channels.
        self.publish_unsafe_head();

        // Wait for the next processing request.
        // Retry without needing a new inbound message, while still accepting requests during
        // backoff. Bound queued work so a prolonged outage cannot grow memory without limit.
        let request = tokio::select! {
            request = self.inbound_request_rx.recv(),
                if self.engine.len() < 1024 && self.reset_waiters.len() < 1024 => {
                request.ok_or(EngineError::ChannelClosed)?
            }
            _ = time::sleep_until(self.retry_at),
                if self.reset_pending || !self.engine.is_empty() => return Ok(()),
        };

        match request {
            EngineActorRequest::Build(build_request) => {
                let BuildRequest { attributes, result_tx } = *build_request;
                let task = EngineTask::Build(Box::new(BuildTask::new(
                    self.client.clone(),
                    self.rollup.clone(),
                    attributes,
                    result_tx,
                )));
                self.engine.enqueue(task);
            }
            EngineActorRequest::ProcessSafeL2Signal(safe_signal) => {
                let task = ConsolidateTask::new(
                    self.client.clone(),
                    self.rollup.clone(),
                    safe_signal,
                    Arc::clone(&self.block_sink),
                )
                .with_denied_blocks(self.denied.clone());
                // A delegate's safe head, sent on every poll, replaces the queued one.
                self.engine.enqueue_replacing(EngineTask::Consolidate(Box::new(task)));
            }
            EngineActorRequest::ProcessFinalizedL2Block(finalized_l2_block_id) => {
                self.finalize(FinalityUpdate::L1(*finalized_l2_block_id));
            }
            EngineActorRequest::ProcessVerifiedFinalizedHead(head) => {
                // A finalized head verified on an L1 block the node's L1 chain does not have, yet
                // or any more, is held back: the views differ only for a moment.
                if let VerifierHead::Verified { block, l1, .. } = *head &&
                    !l1_block_is_canonical(&self.client, l1).await
                {
                    debug!(target: "engine", finalized = ?block, ?l1, "The verifier's finalized head's L1 block is not canonical on the node's L1 chain; holding finality");
                    return Ok(());
                }
                self.finalize(FinalityUpdate::Verifier(*head));
            }
            EngineActorRequest::ProcessVerifiedSafeHead(head) => {
                // The verifier is polled every second, also while the engine is stalled: the newest
                // head supersedes the queued one, and a held head is sent again by the next poll.
                self.engine.enqueue_replacing(EngineTask::Promote(Box::new(PromoteTask::new(
                    self.client.clone(),
                    self.rollup.clone(),
                    *head,
                ))));
            }
            EngineActorRequest::ProcessDeniedBlocks(denied) => {
                let Some(denied_sender) = &self.denied_sender else {
                    warn!(target: "engine", "Ignoring denied blocks: the node follows no verifier");
                    return Ok(());
                };
                denied_sender.publish(denied.clone());
                // The derived imports that waited for the denied blocks can run now.
                self.engine.wake_awaiting_denials();
                // Each poll sends the full list above the finalized head.
                if !denied.is_empty() {
                    self.engine.enqueue_replacing(EngineTask::Deny(Box::new(DenyTask::new(
                        self.client.clone(),
                        self.rollup.clone(),
                        denied,
                    ))));
                }
            }
            EngineActorRequest::UndoVerifications(request) => {
                let Some(denied_sender) = &self.denied_sender else {
                    warn!(target: "engine", "Ignoring an undo: the node follows no verifier");
                    return Ok(());
                };
                let UndoRequest { denied, epoch } = *request;
                // Derivation again consults the new denied blocks from the start.
                denied_sender.publish(denied);
                self.engine.wake_awaiting_denials();
                // The verifier asks again on its next poll after giving up on this undo.
                self.engine.enqueue_replacing(EngineTask::Undo(Box::new(UndoTask::new(
                    self.client.clone(),
                    epoch,
                ))));
            }
            EngineActorRequest::ProcessUnsafeL2Block(envelope) => {
                let task = EngineTask::Insert(Box::new(
                    InsertTask::new(
                        self.client.clone(),
                        self.rollup.clone(),
                        *envelope,
                        false, /* The payload is not derived in this case. This is an unsafe
                                * block. */
                        Arc::clone(&self.block_sink),
                    )
                    .with_denied_blocks(self.denied.clone()),
                ));
                self.engine.enqueue(task);
            }
            EngineActorRequest::Reset(reset_request) => {
                warn!(target: "engine", "Received reset request");

                self.begin_reset();
                self.reset_waiters.push(reset_request.result_tx);
            }
            EngineActorRequest::Canonicalize(request) => {
                let CanonicalizeRequest { payload, parent, result_tx } = *request;
                self.engine.enqueue(EngineTask::Canonicalize(Box::new(
                    CanonicalizeTask::new(
                        self.client.clone(),
                        self.rollup.clone(),
                        payload,
                        parent,
                        result_tx,
                        self.unsafe_head_tx.clone(),
                        Arc::clone(&self.block_sink),
                    )
                    .with_denied_blocks(self.denied.clone()),
                )));
            }
            EngineActorRequest::OpStack(request) => {
                self.engine.enqueue(EngineTask::OpStack(Box::new(OpStackTask::new(
                    self.client.clone(),
                    self.rollup.clone(),
                    *request,
                    self.unsafe_head_tx.clone(),
                    Arc::clone(&self.block_sink),
                ))));
            }
            EngineActorRequest::Seal(seal_request) => {
                let SealRequest { payload_id, attributes, result_tx } = *seal_request;
                let task = EngineTask::Seal(Box::new(SealTask::new(
                    self.client.clone(),
                    self.rollup.clone(),
                    payload_id,
                    attributes,
                    Some(result_tx),
                )));
                self.engine.enqueue(task);
            }
        }

        Ok(())
    }
}

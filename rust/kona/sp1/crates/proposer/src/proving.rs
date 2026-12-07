//! Super-root witness collection and aggregation proof assembly.
//!
//! Witnesses come from `kona-sp1-super-range-executor`'s `InteropHost`, and aggregation inputs
//! use [`SuperAggregationInputs`]. The aggregation guest validates one shared `l1_head`.
//! Both proof providers share span chunking, native witness and output collection, and
//! aggregation-input validation. The mock provider then returns placeholder bytes; the network
//! provider proves each chunk in compressed mode and aggregates them with PLONK.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    fs,
    future::Future,
    io,
    num::NonZeroUsize,
    ops::AsyncFnOnce,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_sol_types::SolValue;
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
    stream::{FuturesUnordered, StreamExt},
};
use kona_sp1_client_utils::{
    log_commitment::LogCommitmentInputs,
    super_root::{
        SuperAggregationInputs, SuperAggregationPublicValues, SuperConsolidationOutputs,
        SuperRangeInputs, SuperRangeOutputs, TimestampSpan,
    },
};
use kona_sp1_ethereum_client_utils::chain_config::ChainConfigs;
use kona_sp1_host_utils::metrics::MetricsGauge;
use kona_sp1_super_range_executor::{
    HostInputs, ScannedTimestampCost, SuperRootAtTimestampResponse, SynthesizedExecution,
    build_interop_host, build_super_consolidation_stdin, build_super_range_stdin,
    decode_super_consolidation_public_values, decode_super_range_public_values,
    deployment_chain_configs, estimate_consolidation_pgu, is_witness_too_large,
    proof_from_super_v1, synthesize_execution, write_log_commitment_proofs,
};
use parking_lot::Mutex;
use serde::Serialize;
use sp1_sdk::{HashableKey, SP1Proof, SP1ProofWithPublicValues, SP1Stdin};
use tempfile::TempDir;
use tracing::Instrument;

pub use crate::ports::GameProofInputs;

use crate::{
    adapters::HostReplacedBlocks,
    config::{LogPath, RangeSplitCount, StdinByteLimit},
    log_proofs::{
        CollectedRequest, EstimateOverBudget, LogBatch, LogBatchProver, MockLogProver,
        Sp1LogProver, check_collected, consolidation_cost, cover, log_batch_poll_interval,
        make_log_batches, own_log_batches, request_budget, scan::scan_span, timestamp_costs,
    },
    metrics::ProposerGauge,
    ports::{L2BlockSource, SuperRootSource},
    prover::{
        MOCK_PROOF_BYTES, ProofId, ProofKeys, ProofProvider, ProofTerminalState, ProofWaitError,
    },
};

/// Marker error: this game can never be proven by this proposer. The
/// defense scheduler maps it into the permanent `undefendable` set so the
/// span is not re-fetched every cycle.
#[derive(Debug, Clone)]
pub struct GameUnprovable(pub String);

impl std::fmt::Display for GameUnprovable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "game is unprovable: {}", self.0)
    }
}

impl std::error::Error for GameUnprovable {}

/// Marker error: super-root data for a timestamp is not (yet) available
/// from the supernode. Transient: the defense task fails and retries next
/// cycle.
#[derive(Debug, Clone)]
pub struct SuperRootDataUnavailable(pub u64);

impl std::fmt::Display for SuperRootDataUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "super-root data unavailable for timestamp {}", self.0)
    }
}

impl std::error::Error for SuperRootDataUnavailable {}

/// Returns true when `err`'s chain contains a [`GameUnprovable`] marker.
pub fn is_unprovable(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<GameUnprovable>())
}

/// Fetches verified `superroot_atTimestamp` responses for
/// `starting_ts..=claim_ts`.
///
/// Missing data is transient. Trusted endpoint mismatches or claims requiring
/// L1 data beyond the game's pinned head make the game permanently
/// unprovable. A response is trusted only when
/// `current_l1 > verified_required_l1`; stale responses during rewinds cannot
/// determine a permanent verdict.
pub(crate) async fn fetch_span_responses(
    source: &dyn SuperRootSource,
    game: &GameProofInputs,
) -> Result<Vec<SuperRootAtTimestampResponse>> {
    ensure!(
        game.starting_ts < game.claim_ts,
        "game claims timestamp {} at or before its starting timestamp {}",
        game.claim_ts,
        game.starting_ts,
    );
    let mut responses = Vec::with_capacity((game.claim_ts - game.starting_ts + 1) as usize);
    let mut roots = Vec::with_capacity(responses.capacity());
    for timestamp in game.starting_ts..=game.claim_ts {
        let super_root_at = source.super_root_at_timestamp(timestamp).await?;
        let Some(root) = super_root_at.root else {
            ProposerGauge::SuperRootUnavailable.increment(1.0);
            return Err(anyhow::Error::new(SuperRootDataUnavailable(timestamp)));
        };
        roots.push(root.super_root);
        responses.push(super_root_at.response);
    }
    check_span_roots(game, &roots, &responses)?;
    check_provable(game, responses.last().expect("span is non-empty"))?;
    Ok(responses)
}

/// Reports whether response data may support a permanent verdict.
///
/// The API reports blocks strictly below `current_l1` as fully processed.
/// Data is trusted only when `current_l1 > verified_required_l1`. Untrusted
/// data may still be proved because the guest re-derives it, but it cannot
/// mark a game permanently unprovable.
pub(crate) fn response_trusted(response: &SuperRootAtTimestampResponse) -> bool {
    response
        .data
        .as_ref()
        .is_some_and(|data| response.current_l1.number > data.verified_required_l1.number)
}

/// Classifies a supernode-vs-game contradiction: permanent when the answer
/// is trusted, transient (retry next cycle) when the supernode itself marks
/// its answer as not yet re-verified.
fn contradiction(
    response: &SuperRootAtTimestampResponse,
    timestamp: u64,
    description: String,
) -> anyhow::Error {
    if response_trusted(response) {
        anyhow::Error::new(GameUnprovable(description))
    } else {
        ProposerGauge::SuperRootUnavailable.increment(1.0);
        tracing::warn!(
            timestamp,
            %description,
            "supernode contradicts the game but its answer is not trusted yet \
             (current_l1 below verified_required_l1, e.g. mid-rewind); retrying"
        );
        anyhow::Error::new(SuperRootDataUnavailable(timestamp))
    }
}

/// Verifies the fetched span's endpoints against the game's on-chain roots.
/// A trusted mismatch means the supernode's canonical view diverged from
/// the claim this proposer admitted at sync time: permanently unprovable.
fn check_span_roots(
    game: &GameProofInputs,
    roots: &[B256],
    responses: &[SuperRootAtTimestampResponse],
) -> Result<()> {
    let first = roots.first().context("span produced no roots")?;
    let last = roots.last().context("span produced no roots")?;
    if *first != game.starting_root {
        return Err(contradiction(
            responses.first().context("span produced no responses")?,
            game.starting_ts,
            format!(
                "supernode super root {first} at timestamp {} does not match the game's starting root {}",
                game.starting_ts, game.starting_root,
            ),
        ));
    }
    if *last != game.root_claim {
        return Err(contradiction(
            responses.last().context("span produced no responses")?,
            game.claim_ts,
            format!(
                "supernode super root {last} at timestamp {} does not match the game's root claim {}",
                game.claim_ts, game.root_claim,
            ),
        ));
    }
    Ok(())
}

/// Verifies the claim is derivable from L1 data at or below the game's
/// pinned L1 head. A trusted violation is permanent: the game pinned its
/// L1 head at creation and can never be honestly proven (#18503/#21773
/// analog for super games). An untrusted one retries.
fn check_provable(game: &GameProofInputs, last: &SuperRootAtTimestampResponse) -> Result<()> {
    let data = last.data.as_ref().context("verified span response lost its data")?;
    let required = data.verified_required_l1.number;
    if required > game.l1_head_number {
        return Err(contradiction(
            last,
            game.claim_ts,
            format!(
                "claim requires L1 block {required} but the game's L1 head is block {}",
                game.l1_head_number,
            ),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChunkIdentity {
    index: u8,
    agreed_ts: u64,
    claimed_ts: u64,
    range_input_digest: B256,
    consolidation_input_digest: B256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProviderIdentity {
    Mock,
    Sp1 { range_vkey: B256, aggregation_vkey: B256, log_vkey: [u32; 8] },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AttemptIdentity {
    game: GameProofInputs,
    provider: ProviderIdentity,
    chunks: Vec<ChunkIdentity>,
}

struct ChunkPlan {
    index: usize,
    agreed_timestamp: u64,
    claimed_timestamp: u64,
    /// The chunk's transitions end before `last` of the span's transition timestamps.
    last: usize,
    synthesized: SynthesizedExecution,
}

#[derive(Clone, Default)]
enum RequestState {
    #[default]
    Missing,
    Submitting,
    Submitted(ProofId),
    Fulfilled(Arc<SP1ProofWithPublicValues>),
    Terminal(ProofTerminalState),
}

/// SPN request kinds of one game proof, as named by [`GameProgress::visit_requests`].
pub(crate) const PROOF_REQUEST_KINDS: [&str; 4] = ["range", "consolidation", "aggregation", "log"];
/// Request states reported by [`InMemoryProofProgress::request_counts`].
pub(crate) const PROOF_REQUEST_STATES: [&str; 4] =
    ["submitting", "submitted", "fulfilled", "terminal"];
/// Request counts keyed by `(kind, state)`; absent keys are zero.
pub(crate) type ProofRequestCounts = BTreeMap<(&'static str, &'static str), usize>;

impl RequestState {
    /// State label for request metrics; `None` for slots with no request yet.
    const fn metric_state(&self) -> Option<&'static str> {
        match self {
            Self::Missing => None,
            Self::Submitting => Some("submitting"),
            Self::Submitted(_) => Some("submitted"),
            Self::Fulfilled(_) => Some("fulfilled"),
            Self::Terminal(_) => Some("terminal"),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RequestSummary {
    submitted_ids: Vec<ProofId>,
    submitting: usize,
    fulfilled: usize,
}

#[derive(Default)]
struct ChunkProgress {
    completed: Mutex<Option<Arc<ChunkResult>>>,
    range: RangeProgress,
    consolidation_request: Mutex<RequestState>,
    /// The halves proved instead of this span once it exceeded a size or execution limit.
    split: Halves<Self>,
}

impl ChunkProgress {
    /// Visits the live request slots of this span in timestamp order: once the span is split,
    /// only its halves' slots.
    fn visit_requests(&self, visit: &mut dyn FnMut(&'static str, &Mutex<RequestState>)) {
        if let Some(halves) = self.split.get() {
            for half in halves.iter() {
                half.visit_requests(visit);
            }
            return;
        }
        self.range.visit_requests(visit);
        visit("consolidation", &self.consolidation_request);
    }
}

/// The two halves proved instead of a node once it exceeded a size or execution limit.
struct Halves<T>(Mutex<Option<Arc<[T; 2]>>>);

impl<T> Default for Halves<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> Halves<T> {
    fn get(&self) -> Option<Arc<[T; 2]>> {
        self.0.lock().clone()
    }

    /// The recorded halves, recording the ones that `make` returns if there are none.
    fn record(&self, make: impl FnOnce() -> [T; 2]) -> Arc<[T; 2]> {
        Arc::clone(self.0.lock().get_or_insert_with(|| Arc::new(make())))
    }
}

impl<T: Default> Halves<T> {
    /// The recorded halves, recording default ones and counting the split on `gauge` if there are
    /// none.
    fn record_counted(&self, gauge: ProposerGauge) -> Arc<[T; 2]> {
        self.record(|| {
            gauge.increment(1.0);
            Default::default()
        })
    }
}

/// What a span or log batch does after a failure.
#[derive(Debug, PartialEq, Eq)]
enum LimitOutcome {
    /// It is proved as two halves instead.
    Split,
    /// It cannot be split and is over a size limit.
    TooLarge,
    /// It fails with the error. A request that the prover cannot execute stays terminal, and
    /// SIGUSR1 can retry it.
    Fail,
}

/// The outcome of a failure with `err` for a node that `splittable` says can be halved, where
/// `exceeds` says whether `err` is over one of the node's limits.
fn limit_outcome(err: &anyhow::Error, exceeds: bool, splittable: bool) -> LimitOutcome {
    if !exceeds {
        LimitOutcome::Fail
    } else if splittable {
        LimitOutcome::Split
    } else if is_too_large(err) {
        LimitOutcome::TooLarge
    } else {
        LimitOutcome::Fail
    }
}

/// The [`GameUnprovable`] error of `what`, which cannot be split and is over a size limit.
fn too_large_to_prove(what: impl std::fmt::Display, err: &anyhow::Error) -> anyhow::Error {
    GameUnprovable(format!("{what} needs a request over the proposer's size limits: {err:#}"))
        .into()
}

/// The proof that a request slot is part of.
#[derive(Clone, Copy)]
enum RequestOwner<'a> {
    /// A top-level chunk, by index. The halves of a bisected chunk are part of it too.
    Chunk(usize),
    /// The game's aggregation.
    Game,
    /// A log-commitment batch.
    Batch(&'a LogBatch),
}

/// A log-commitment batch of a game and its proof request.
struct LogBatchProgress {
    batch: Arc<LogBatch>,
    request: Mutex<RequestState>,
    /// The halves proved instead of this batch once it exceeded a size or execution limit.
    split: Halves<Self>,
}

impl LogBatchProgress {
    fn new(batch: LogBatch) -> Self {
        Self { batch: Arc::new(batch), request: Mutex::default(), split: Halves::default() }
    }

    /// This batch's progress for a later stage: the same batch, request and split.
    fn carried(&self) -> Self {
        Self {
            batch: Arc::clone(&self.batch),
            request: Mutex::new(self.request.lock().clone()),
            split: Halves(Mutex::new(self.split.get())),
        }
    }

    /// Visits the live batches under this one, in batch order: once it is split, its halves'.
    fn visit_leaves(&self, visit: &mut dyn FnMut(&Self)) {
        match self.split.get() {
            Some(halves) => halves.iter().for_each(|half| half.visit_leaves(visit)),
            None => visit(self),
        }
    }

    /// The halves to prove instead of this batch after `err`, recorded on it, when `err` is over
    /// a size limit or the prover cannot execute the batch (see [`limit_outcome`]). A batch of one
    /// block cannot be split.
    fn split_after(&self, err: anyhow::Error) -> Result<Arc<[Self; 2]>> {
        let exceeds = is_too_large(&err) || is_unexecutable(&err);
        match limit_outcome(&err, exceeds, self.batch.blocks.len() > 1) {
            LimitOutcome::Fail => return Err(err),
            LimitOutcome::TooLarge => return Err(too_large_to_prove(&self.batch, &err)),
            LimitOutcome::Split => {}
        }
        let halves = self.batch.halves()?;
        tracing::warn!(
            batch = %self.batch,
            first_half = %halves[0],
            second_half = %halves[1],
            error = %format!("{err:#}"),
            "Log batch exceeds proving limits; splitting"
        );
        Ok(self.split.record(|| halves.map(Self::new)))
    }
}

/// A range request's slot and result, and the chain halves proved instead once a single
/// timestamp's request exceeded a size or execution limit.
#[derive(Default)]
struct RangeProgress {
    /// The proved range, so that a retry neither collects nor proves it again.
    completed: Mutex<Option<RangeResult>>,
    request: Mutex<RequestState>,
    split: Halves<Self>,
}

impl RangeProgress {
    /// Visits the live range request slots under this one, in chain order: once it is split, only
    /// its halves' slots.
    fn visit_requests(&self, visit: &mut dyn FnMut(&'static str, &Mutex<RequestState>)) {
        match self.split.get() {
            Some(halves) => halves.iter().for_each(|half| half.visit_requests(visit)),
            None => visit("range", &self.request),
        }
    }
}

struct GameProgress {
    identity: AttemptIdentity,
    chunks: Vec<ChunkProgress>,
    aggregation_request: Mutex<RequestState>,
    log_stage: Mutex<Option<Arc<LogStage>>>,
}

impl GameProgress {
    fn new(identity: AttemptIdentity) -> Self {
        let chunks = (0..identity.chunks.len()).map(|_| ChunkProgress::default()).collect();
        Self {
            identity,
            chunks,
            aggregation_request: Mutex::new(RequestState::Missing),
            log_stage: Mutex::new(None),
        }
    }

    fn log_stage(&self) -> Option<Arc<LogStage>> {
        self.log_stage.lock().clone()
    }

    fn store_log_stage(&self, stage: LogStage) -> Arc<LogStage> {
        let stage = Arc::new(stage);
        *self.log_stage.lock() = Some(Arc::clone(&stage));
        stage
    }

    /// Visits every live request slot with its owner and kind: each top-level chunk's, the
    /// aggregation's, then each log batch's.
    fn visit_requests(
        &self,
        mut visit: impl FnMut(RequestOwner<'_>, &'static str, &Mutex<RequestState>),
    ) {
        for (index, chunk) in self.chunks.iter().enumerate() {
            chunk.visit_requests(&mut |kind, request| {
                visit(RequestOwner::Chunk(index), kind, request);
            });
        }
        visit(RequestOwner::Game, "aggregation", &self.aggregation_request);
        if let Some(stage) = self.log_stage() {
            for progress in &stage.batches {
                progress.visit_leaves(&mut |leaf| {
                    visit(RequestOwner::Batch(&leaf.batch), "log", &leaf.request);
                });
            }
        }
    }

    fn check_terminal_requests(&self) -> Result<()> {
        let mut terminal = None;
        self.visit_requests(|owner, kind, request| {
            if terminal.is_none() &&
                let RequestState::Terminal(outcome) = &*request.lock()
            {
                let name = match owner {
                    RequestOwner::Chunk(index) => format!("chunk {index} {kind}"),
                    RequestOwner::Game => kind.to_string(),
                    RequestOwner::Batch(batch) => batch.to_string(),
                };
                terminal =
                    Some(format!("{name} proof request reached terminal state: {outcome:?}"));
            }
        });
        terminal.map_or(Ok(()), |message| Err(anyhow!(message)))
    }

    fn request_summary(&self) -> RequestSummary {
        let mut summary = RequestSummary::default();
        let mut record = |state: &Mutex<RequestState>| match &*state.lock() {
            RequestState::Submitting => summary.submitting += 1,
            RequestState::Submitted(proof_id) => summary.submitted_ids.push(*proof_id),
            RequestState::Fulfilled(_) => summary.fulfilled += 1,
            RequestState::Missing | RequestState::Terminal(_) => {}
        };
        self.visit_requests(|_, _, request| record(request));
        summary
    }
}

/// Process-local proof work retained across scheduler retries.
#[derive(Default)]
pub struct InMemoryProofProgress {
    games: Mutex<HashMap<Address, Arc<GameProgress>>>,
}

impl std::fmt::Debug for InMemoryProofProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryProofProgress").field("games", &self.games.lock().len()).finish()
    }
}

impl InMemoryProofProgress {
    fn load_or_create(
        &self,
        game_address: Address,
        identity: AttemptIdentity,
    ) -> Arc<GameProgress> {
        let mut games = self.games.lock();
        if let Some(progress) = games.get(&game_address) {
            if progress.identity == identity {
                return Arc::clone(progress);
            }
            let summary = progress.request_summary();
            tracing::warn!(
                %game_address,
                submitted_request_ids = ?summary.submitted_ids,
                submitting_request_count = summary.submitting,
                fulfilled_request_count = summary.fulfilled,
                game_changed = progress.identity.game != identity.game,
                provider_changed = progress.identity.provider != identity.provider,
                chunks_changed = progress.identity.chunks != identity.chunks,
                "Proving inputs changed; replacing cached proof progress"
            );
        }

        let progress = Arc::new(GameProgress::new(identity));
        games.insert(game_address, Arc::clone(&progress));
        progress
    }

    pub(crate) fn clear(&self, game_address: Address) {
        self.games.lock().remove(&game_address);
    }

    /// Resets only terminal request slots.
    pub(crate) fn retry_terminal_requests(&self, game_address: Address) -> usize {
        let games = self.games.lock();
        let Some(progress) = games.get(&game_address) else {
            return 0;
        };
        let mut reset = 0;
        progress.visit_requests(|_, _, request| {
            let mut state = request.lock();
            match &*state {
                RequestState::Terminal(_) => {
                    *state = RequestState::Missing;
                    reset += 1;
                }
                RequestState::Missing |
                RequestState::Submitting |
                RequestState::Submitted(_) |
                RequestState::Fulfilled(_) => {}
            }
        });
        reset
    }

    /// Counts request slots of every game with retained progress, by kind and state. Progress is
    /// cleared once a game's proof is submitted, so these are the games still being proven.
    pub(crate) fn request_counts(&self) -> ProofRequestCounts {
        let mut counts = ProofRequestCounts::new();
        for progress in self.games.lock().values() {
            progress.visit_requests(|_, kind, request| {
                if let Some(state) = request.lock().metric_state() {
                    *counts.entry((kind, state)).or_default() += 1;
                }
            });
        }
        counts
    }
}

fn fingerprint<T: Serialize>(value: &T) -> Result<B256> {
    let bytes = bincode::serde::encode_to_vec(value, bincode::config::standard())
        .context("encode proof input fingerprint")?;
    Ok(keccak256(bytes))
}

fn provider_identity(
    provider: &ProofProvider,
    keys: Option<&ProofKeys>,
) -> Result<ProviderIdentity> {
    if !provider.proves_with_sp1() {
        return Ok(ProviderIdentity::Mock);
    }
    let keys = keys.context("SP1 proving requires prestate proving keys")?;
    Ok(ProviderIdentity::Sp1 {
        range_vkey: B256::from(keys.range_vk.bytes32_raw()),
        aggregation_vkey: B256::from(keys.agg_vk.bytes32_raw()),
        log_vkey: keys.log_vk.hash_u32(),
    })
}

fn expected_aggregation_public_values(game: &GameProofInputs) -> Vec<u8> {
    SuperAggregationPublicValues {
        l1Head: game.l1_head,
        startingRootHash: game.starting_root,
        rootClaim: game.root_claim,
        l2SequenceNumber: U256::from(game.claim_ts),
        prover: game.prover,
    }
    .abi_encode()
}
const fn terminal_request_can_retry(outcome: ProofTerminalState) -> bool {
    match outcome {
        ProofTerminalState::Cancelled |
        ProofTerminalState::Expired |
        ProofTerminalState::Reverted |
        ProofTerminalState::Unfulfillable |
        ProofTerminalState::ProverFailed => true,
        ProofTerminalState::Unexecutable | ProofTerminalState::ValidationFailed => false,
    }
}

/// A request slot after [`ensure_submitted`].
enum Claimed {
    Submitted(ProofId),
    Fulfilled(Arc<SP1ProofWithPublicValues>),
}

/// Submits the request of a missing slot. A submitted or fulfilled slot is left as it is.
async fn ensure_submitted(
    state: &Mutex<RequestState>,
    submit: impl AsyncFnOnce() -> Result<ProofId>,
) -> Result<Claimed> {
    {
        let mut state = state.lock();
        match &*state {
            RequestState::Missing => *state = RequestState::Submitting,
            RequestState::Submitting => bail!("proof request submission is already in progress"),
            RequestState::Submitted(proof_id) => return Ok(Claimed::Submitted(*proof_id)),
            RequestState::Fulfilled(proof) => return Ok(Claimed::Fulfilled(Arc::clone(proof))),
            RequestState::Terminal(outcome) => {
                bail!("proof request reached terminal state: {outcome:?}")
            }
        }
    }
    let _reset = ResetSubmitting(state);
    match submit().await {
        Ok(proof_id) => {
            *state.lock() = RequestState::Submitted(proof_id);
            Ok(Claimed::Submitted(proof_id))
        }
        Err(err) => {
            *state.lock() = RequestState::Missing;
            Err(err)
        }
    }
}

/// Resets a slot that is still `Submitting` when its submission ends without a result, as when
/// the submitting future is dropped.
struct ResetSubmitting<'a>(&'a Mutex<RequestState>);

impl Drop for ResetSubmitting<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        if matches!(*state, RequestState::Submitting) {
            *state = RequestState::Missing;
        }
    }
}

async fn complete_request(
    state: &Mutex<RequestState>,
    submit: impl AsyncFnOnce() -> Result<ProofId>,
    poll: impl AsyncFnOnce(ProofId) -> Result<SP1ProofWithPublicValues, ProofWaitError>,
    verify: impl FnOnce(&SP1ProofWithPublicValues) -> Result<()>,
) -> Result<Arc<SP1ProofWithPublicValues>> {
    let proof_id = match ensure_submitted(state, submit).await? {
        Claimed::Submitted(proof_id) => proof_id,
        Claimed::Fulfilled(proof) => return Ok(proof),
    };

    let proof = match poll(proof_id).await {
        Ok(proof) => proof,
        Err(err @ ProofWaitError::Terminal { state: outcome, .. }) => {
            *state.lock() = if terminal_request_can_retry(outcome) {
                RequestState::Missing
            } else {
                RequestState::Terminal(outcome)
            };
            return Err(err.into());
        }
        Err(err) => return Err(err.into()),
    };
    if let Err(err) = verify(&proof) {
        *state.lock() = RequestState::Terminal(ProofTerminalState::ValidationFailed);
        return Err(err);
    }

    let proof = Arc::new(proof);
    *state.lock() = RequestState::Fulfilled(Arc::clone(&proof));
    Ok(proof)
}

/// Submits the batch request of `prover` for `batch`, and counts it.
async fn submit_log_batch(prover: &dyn LogBatchProver, batch: &LogBatch) -> Result<ProofId> {
    let proof_id = prover.submit(batch).await?;
    ProposerGauge::LogBatchesSubmitted.increment(1.0);
    tracing::info!(%proof_id, batch = %batch, "Submitted a log-commitment batch proof request");
    Ok(proof_id)
}

/// Submits every live batch request that is not submitted yet, before any wait.
async fn submit_log_batches(
    prover: &dyn LogBatchProver,
    batches: &[LogBatchProgress],
) -> Result<()> {
    for progress in batches {
        submit_log_batch_tree(prover, progress).await?;
    }
    Ok(())
}

/// Submits the live batch requests under `node` that are not submitted yet. A batch whose stdin
/// is over a size limit is split, and its halves submitted instead.
fn submit_log_batch_tree<'s>(
    prover: &'s dyn LogBatchProver,
    node: &'s LogBatchProgress,
) -> BoxFuture<'s, Result<()>> {
    async move {
        if let Some(halves) = node.split.get() {
            submit_log_batch_halves(prover, &halves).await
        } else {
            let batch = &node.batch;
            match ensure_submitted(&node.request, async || submit_log_batch(prover, batch).await)
                .await
            {
                Ok(_) => Ok(()),
                Err(err) if is_too_large(&err) => {
                    let halves = node.split_after(err)?;
                    submit_log_batch_halves(prover, &halves).await
                }
                Err(err) => Err(err.context(format!("failed to submit {batch}"))),
            }
        }
    }
    .boxed()
}

/// Submits the live batch requests under both `halves`, in batch order.
async fn submit_log_batch_halves(
    prover: &dyn LogBatchProver,
    halves: &[LogBatchProgress; 2],
) -> Result<()> {
    for half in halves {
        submit_log_batch_tree(prover, half).await?;
    }
    Ok(())
}

/// Waits for every live batch proof, in batch order. A batch that fails ends the wait.
async fn wait_for_log_batches(
    prover: &dyn LogBatchProver,
    batches: &[LogBatchProgress],
) -> Result<ProvenBatches> {
    let proven = futures::future::try_join_all(
        batches.iter().map(|node| wait_for_log_batch_tree(prover, node)),
    )
    .await?;
    Ok(proven.into_iter().flatten().collect())
}

/// Waits for the proofs of the live batches under `node`, in batch order. A batch over a size
/// limit, or that the prover cannot execute, is split (see [`LogBatchProgress::split_after`]), and
/// its halves proved instead. A split is not a batch error.
fn wait_for_log_batch_tree<'s>(
    prover: &'s dyn LogBatchProver,
    node: &'s LogBatchProgress,
) -> BoxFuture<'s, Result<Vec<ProvenBatch>>> {
    async move {
        if let Some(halves) = node.split.get() {
            wait_for_log_batch_halves(prover, &halves).await
        } else {
            let batch = &node.batch;
            let proof = complete_request(
                &node.request,
                async || submit_log_batch(prover, batch).await,
                async |proof_id| prover.poll(batch, proof_id).await,
                |proof| prover.verify(batch, proof),
            )
            .await;
            match proof {
                Ok(proof) => Ok(vec![ProvenBatch { batch: Arc::clone(batch), proof }]),
                Err(err) => {
                    let halves = node
                        .split_after(err)
                        .inspect_err(|_| ProposerGauge::LogBatchError.increment(1.0))
                        .with_context(|| format!("{batch} failed"))?;
                    wait_for_log_batch_halves(prover, &halves).await
                }
            }
        }
    }
    .boxed()
}

/// Waits for the proofs of the live batches under both `halves`, in batch order.
async fn wait_for_log_batch_halves(
    prover: &dyn LogBatchProver,
    halves: &[LogBatchProgress; 2],
) -> Result<Vec<ProvenBatch>> {
    let [first, second] = halves;
    let (first, second) = futures::future::try_join(
        wait_for_log_batch_tree(prover, first),
        wait_for_log_batch_tree(prover, second),
    )
    .await?;
    Ok(first.into_iter().chain(second).collect())
}

/// Terminal requests are rejected by the preflight in `plan_game_attempt`.
fn reuse_fulfilled_aggregation(
    state: &Mutex<RequestState>,
    game: &GameProofInputs,
    verify: impl FnOnce(&SP1ProofWithPublicValues) -> Result<()>,
) -> Result<Option<Vec<u8>>> {
    let proof = match &*state.lock() {
        RequestState::Fulfilled(proof) => Arc::clone(proof),
        _ => return Ok(None),
    };
    verify(&proof)?;
    ensure!(
        proof.public_values.as_slice() == expected_aggregation_public_values(game),
        "aggregation proof public values do not match the game's expected tuple"
    );
    Ok(Some(proof.bytes()))
}

async fn run_chunk_with_progress<F>(progress: &ChunkProgress, task: F) -> Result<Arc<ChunkResult>>
where
    F: Future<Output = Result<ChunkResult>>,
{
    if let Some(result) = progress.completed.lock().as_ref() {
        return Ok(Arc::clone(result));
    }
    let result = Arc::new(task.await?);
    *progress.completed.lock() = Some(Arc::clone(&result));
    Ok(result)
}

/// One range request's natively computed outputs and, outside mock mode, its proof.
#[derive(Clone)]
struct RangeResult {
    outputs: SuperRangeOutputs,
    proof: Option<Arc<SP1ProofWithPublicValues>>,
}

/// The outputs of one span's range requests and consolidation and, outside mock mode, their proofs.
#[derive(Clone)]
struct SpanResult {
    /// The range outputs in chain order: one, or several once a single timestamp is split by
    /// chain.
    range_outputs: Vec<SuperRangeOutputs>,
    consolidation_outputs: SuperConsolidationOutputs,
    /// `None` in mock mode, which requests nothing.
    proofs: Option<SpanProofs>,
}

/// The proofs of one span's range requests, in chain order, and of its consolidation.
#[derive(Clone)]
struct SpanProofs {
    ranges: Vec<Arc<SP1ProofWithPublicValues>>,
    consolidation: Arc<SP1ProofWithPublicValues>,
}

/// One proven (or natively executed) top-level chunk, tagged with its position. A bisected chunk
/// holds several spans, in timestamp order.
#[derive(Clone)]
struct ChunkResult {
    index: usize,
    spans: Vec<SpanResult>,
}

/// Runs a range-witness chunk with proof-replay context attached for its full async lifetime.
async fn with_proof_replay_chunk_span<F>(
    index: usize,
    chunk_count: usize,
    agreed_timestamp: u64,
    claimed_timestamp: u64,
    future: F,
) -> F::Output
where
    F: Future,
{
    let guest_span_start_timestamp = agreed_timestamp + 1;
    future
        .instrument(tracing::warn_span!(
            "proof_replay_chunk",
            derivation_mode = "proof_replay",
            chunk_index = index,
            chunk_count,
            agreed_timestamp,
            claimed_timestamp,
            guest_span_start_timestamp,
            guest_span_end_timestamp = claimed_timestamp,
        ))
        .await
}

/// Runs tasks with bounded concurrency.
///
/// After the first error, stops admitting queued tasks, drains admitted tasks,
/// and returns the first error. Returns every result when all tasks succeed.
async fn run_chunk_tasks_until_error<I, F, T>(tasks: I, max_concurrent: usize) -> Result<Vec<T>>
where
    I: IntoIterator<Item = F>,
    F: Future<Output = Result<T>>,
{
    let mut tasks = tasks.into_iter();
    let mut active: FuturesUnordered<_> = tasks.by_ref().take(max_concurrent).collect();
    let mut results = Vec::with_capacity(tasks.size_hint().0 + active.len());
    let mut first_error = None;

    while let Some(result) = active.next().await {
        match result {
            Ok(result) if first_error.is_none() => results.push(result),
            Ok(_) => {}
            Err(err) if first_error.is_some() => {
                tracing::warn!(error = %err, "Admitted chunk failed after another chunk");
            }
            Err(err) => first_error = Some(err),
        }

        if first_error.is_none() &&
            let Some(task) = tasks.next()
        {
            active.push(task);
        }
    }

    first_error.map_or_else(|| Ok(results), Err)
}

async fn run_indexed_chunk<F>(
    progress: Arc<GameProgress>,
    index: usize,
    task: F,
) -> Result<Arc<ChunkResult>>
where
    F: Future<Output = Result<ChunkResult>>,
{
    run_chunk_with_progress(&progress.chunks[index], task).await
}

async fn run_chunk_attempts_with_progress<F>(
    attempts: Vec<(usize, F)>,
    progress: Arc<GameProgress>,
    max_concurrent: usize,
) -> Result<Vec<Arc<ChunkResult>>>
where
    F: Future<Output = Result<ChunkResult>>,
{
    let tasks = attempts
        .into_iter()
        .map(|(index, task)| run_indexed_chunk(Arc::clone(&progress), index, task));
    run_chunk_tasks_until_error(tasks, max_concurrent).await
}

/// A proof request's stdin exceeds `OP_ZK_PROPOSER_MAX_STDIN_BYTES`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{kind} stdin is {bytes} encoded bytes, above the {limit}-byte stdin limit")]
pub(crate) struct StdinTooLarge {
    /// Request kind: `range`, `consolidation`, or `log`.
    pub(crate) kind: &'static str,
    /// Encoded stdin bytes.
    pub(crate) bytes: u64,
    /// The configured limit.
    pub(crate) limit: u64,
}

/// Encoded stdin bytes that one carried log-batch proof adds to a consolidation, counted before
/// the proofs exist: a compressed SP1 proof with its verifying key measured 1,272,646 bytes on
/// mainnet SPN proofs; 1.5 MiB leaves margin.
const LOG_BATCH_PROOF_STDIN_BYTES: u64 = 1_572_864;

/// Bytes of `stdin` as the SP1 SDK uploads it, before compression: bincode 1 of the input
/// buffers, the read pointer, and every embedded proof with its verifying key.
///
/// The buffers are counted arithmetically instead of encoded, since the witness buffer can be
/// gigabytes: a `u64` length prefix for the buffer list and for each buffer, then its bytes.
pub(crate) fn stdin_encoded_len(stdin: &SP1Stdin) -> Result<u64> {
    let buffers: u64 = stdin.buffer.iter().map(|buffer| 8 + buffer.len() as u64).sum();
    let proofs =
        bincode1::serialized_size(&stdin.proofs).context("failed to measure embedded proofs")?;
    Ok(8 + buffers + 8 + proofs)
}

/// The encoded bytes of `stdin`. Fails with [`StdinTooLarge`] when they are more than `limit`.
pub(crate) fn ensure_stdin_fits(
    kind: &'static str,
    stdin: &SP1Stdin,
    limit: StdinByteLimit,
) -> Result<u64> {
    ensure_bytes_fit(kind, stdin_encoded_len(stdin)?, limit)
}

/// The encoded bytes of a consolidation `stdin` once it carries `batch_proofs` batch proofs, at
/// [`LOG_BATCH_PROOF_STDIN_BYTES`] each. Fails with [`StdinTooLarge`] when they are more than
/// `limit`.
fn ensure_consolidation_fits(
    stdin: &SP1Stdin,
    batch_proofs: usize,
    limit: StdinByteLimit,
) -> Result<u64> {
    let proofs = batch_proofs as u64 * LOG_BATCH_PROOF_STDIN_BYTES;
    ensure_bytes_fit("consolidation", stdin_encoded_len(stdin)? + proofs, limit)
}

/// `bytes`, or [`StdinTooLarge`] when they are more than `limit`.
fn ensure_bytes_fit(kind: &'static str, bytes: u64, limit: StdinByteLimit) -> Result<u64> {
    if bytes > limit.get() {
        return Err(StdinTooLarge { kind, bytes, limit: limit.get() }.into());
    }
    Ok(bytes)
}

/// A range request over more chains than `OP_ZK_PROPOSER_TESTING_MAX_RANGE_CHAINS`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("range request over {chains} chains, above the {limit}-chain testing limit")]
struct RangeOverChainLimit {
    /// Chains of the request.
    chains: usize,
    /// The configured limit.
    limit: usize,
}

/// Fails with [`RangeOverChainLimit`] when a range request over `chains` chains is over `limit`.
fn check_range_chains(chains: usize, limit: Option<NonZeroUsize>) -> Result<()> {
    match limit {
        Some(limit) if chains > limit.get() => {
            Err(RangeOverChainLimit { chains, limit: limit.get() }.into())
        }
        _ => Ok(()),
    }
}

/// `inputs` restricted to `chains`, validated; `inputs` itself when `chains` are all of its
/// chains.
fn range_inputs_for_chains<'i>(
    inputs: &'i SuperRangeInputs,
    chains: &[U256],
) -> Result<Cow<'i, SuperRangeInputs>> {
    if chains == inputs.chain_ids {
        return Ok(Cow::Borrowed(inputs));
    }
    let restricted = SuperRangeInputs {
        span: inputs.span,
        l1_head: inputs.l1_head,
        chain_ids: chains.to_vec(),
        previous_super_root_proofs: inputs.previous_super_root_proofs.clone(),
        claimed_transitions: inputs
            .claimed_transitions
            .iter()
            .filter(|transition| chains.contains(&transition.optimistic_block.chain_id))
            .copied()
            .collect(),
    };
    restricted.validate().context("range inputs over some chains are invalid")?;
    Ok(Cow::Owned(restricted))
}

async fn prove_range_request(
    provider: &ProofProvider,
    keys: &ProofKeys,
    stdin: SP1Stdin,
    expected: &SuperRangeOutputs,
    state: &Mutex<RequestState>,
) -> Result<Arc<SP1ProofWithPublicValues>> {
    complete_request(
        state,
        async move || provider.request_range_proof(keys, stdin).await,
        async |proof_id| provider.wait_for_proof(proof_id).await,
        |proof| {
            provider.verify_range_proof(keys, proof)?;
            let mut public_values = proof.public_values.clone();
            let actual = decode_super_range_public_values(&mut public_values)?;
            ensure!(actual == *expected, "range proof output changed");
            Ok(())
        },
    )
    .await
}

async fn prove_consolidation_request(
    provider: &ProofProvider,
    keys: &ProofKeys,
    stdin: SP1Stdin,
    expected: &SuperConsolidationOutputs,
    state: &Mutex<RequestState>,
) -> Result<Arc<SP1ProofWithPublicValues>> {
    complete_request(
        state,
        async move || provider.request_range_proof(keys, stdin).await,
        async |proof_id| provider.wait_for_proof(proof_id).await,
        |proof| {
            provider.verify_range_proof(keys, proof)?;
            let mut public_values = proof.public_values.clone();
            let actual = decode_super_consolidation_public_values(&mut public_values)?;
            ensure!(actual == *expected, "consolidation proof output changed");
            Ok(())
        },
    )
    .await
}

/// The timestamps `agreed + 1..=claimed`, proved by one or more range requests and one
/// consolidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChunkSpan {
    agreed: u64,
    claimed: u64,
}

impl ChunkSpan {
    /// Whether the span holds more than one timestamp.
    const fn is_splittable(self) -> bool {
        self.claimed - self.agreed > 1
    }

    /// The two halves, split at the timestamp midpoint.
    const fn halves(self) -> [Self; 2] {
        let mid = self.agreed + (self.claimed - self.agreed) / 2;
        [Self { agreed: self.agreed, claimed: mid }, Self { agreed: mid, claimed: self.claimed }]
    }
}

/// Proves one span as its range requests and one consolidation, in two steps, so that a span over
/// a limit is found before any of its requests is bought.
trait SpanProver: Sync {
    /// A span checked by `check_leaf`, and not submitted.
    type Checked: Send;

    /// Collects and checks the span's range, if it has several timestamps and `range_proved` is
    /// false, and its consolidation. Takes no request slot, so it cannot submit.
    fn check_leaf(
        &self,
        span: ChunkSpan,
        synthesized: Option<SynthesizedExecution>,
        range_proved: bool,
    ) -> BoxFuture<'_, Result<Self::Checked>>;

    /// Submits or resumes the range requests of a checked span, collecting and checking those
    /// that `check_leaf` did not, then its consolidation, in `node`'s slots.
    fn prove_leaf<'s>(
        &'s self,
        checked: Self::Checked,
        node: &'s ChunkProgress,
    ) -> BoxFuture<'s, Result<SpanResult>>;
}

/// A span with its consolidation request, and the range of a span of several timestamps,
/// collected and checked.
struct CheckedSpan {
    span: ChunkSpan,
    /// Kept to collect the range requests, and the consolidation again if a batch it carries is
    /// split.
    synthesized: SynthesizedExecution,
    configs: ChainConfigs,
    /// The range over every chain, collected and checked for a span of several timestamps.
    range: Option<CheckedRange>,
    consolidation: CheckedConsolidation,
}

/// A range request collected and checked, and not submitted.
struct CheckedRange {
    stdin: SP1Stdin,
    outputs: SuperRangeOutputs,
}

/// A consolidation request collected against a list of batches, and checked without their
/// proofs, which the network provider adds after the range proof.
struct CheckedConsolidation {
    stdin: SP1Stdin,
    outputs: SuperConsolidationOutputs,
    /// The batches that the consolidation carries.
    covering: Vec<Arc<LogBatch>>,
}

impl SpanProver for GameAttempt<'_, '_> {
    type Checked = CheckedSpan;

    fn check_leaf(
        &self,
        span: ChunkSpan,
        synthesized: Option<SynthesizedExecution>,
        range_proved: bool,
    ) -> BoxFuture<'_, Result<CheckedSpan>> {
        async move {
            let synthesized = match synthesized {
                Some(synthesized) => synthesized,
                None => synthesize_chunk(self.game, self.responses, span)?,
            };
            check_span(self, span, synthesized, range_proved).await
        }
        .boxed()
    }

    fn prove_leaf<'s>(
        &'s self,
        checked: CheckedSpan,
        node: &'s ChunkProgress,
    ) -> BoxFuture<'s, Result<SpanResult>> {
        prove_checked_span(self, checked, node).boxed()
    }
}

/// Collects and checks the range of a span of several timestamps, unless `range_proved` says a
/// previous attempt proved it, so that one over a limit is bisected before its consolidation is
/// collected, then collects and checks the consolidation against the span's live batches (see
/// [`LogStage::leaf_batches`]). The range of a single timestamp is collected when it is proved, by
/// chain once it is split (see [`prove_range`]).
async fn check_span(
    attempt: &GameAttempt<'_, '_>,
    span: ChunkSpan,
    synthesized: SynthesizedExecution,
    range_proved: bool,
) -> Result<CheckedSpan> {
    let GameAttempt { host_inputs, game, logs, .. } = *attempt;
    check_log_batches(&logs.proofs)?;
    let host = build_interop_host(
        host_inputs,
        game.l1_head,
        &synthesized.previous_super_root_proof_bytes,
        synthesized.current_super_root,
        synthesized.range_inputs.span.end,
        None,
    )?;
    let configs =
        deployment_chain_configs(&host, &synthesized.range_inputs.super_root_chain_ids())?;
    let range = match span.is_splittable() && !range_proved {
        true => Some(
            check_range(attempt, &synthesized, &configs, &synthesized.range_inputs.chain_ids)
                .await?,
        ),
        false => None,
    };
    let consolidation =
        check_consolidation(attempt, span, &synthesized, &configs, &logs.stage.leaf_batches(span))
            .await?;
    Ok(CheckedSpan { span, synthesized, configs, range, consolidation })
}

/// Collects the range of `synthesized` over `chains`, and checks it against the chain and stdin
/// limits.
async fn check_range(
    attempt: &GameAttempt<'_, '_>,
    synthesized: &SynthesizedExecution,
    configs: &ChainConfigs,
    chains: &[U256],
) -> Result<CheckedRange> {
    let GameAttempt { host_inputs, game, settings, .. } = *attempt;
    check_range_chains(chains.len(), settings.testing_max_range_chains)?;
    let inputs = range_inputs_for_chains(&synthesized.range_inputs, chains)?;
    let dir = collection_dir(settings.data_dir.as_deref())?;
    let host = build_interop_host(
        host_inputs,
        game.l1_head,
        &synthesized.previous_super_root_proof_bytes,
        synthesized.current_super_root,
        inputs.span.end,
        preimage_store(dir.as_ref()).as_deref(),
    )?;
    let collected = synthesized.collect_range_witness_over(host, &inputs, Some(configs)).await;
    remove_collection_dir(dir).await;
    let (witness, outputs) = collected.with_context(|| {
        format!("range witness collection failed for span {:?} chains {chains:?}", inputs.span)
    })?;
    let stdin = build_super_range_stdin(&inputs, witness)?;
    let range_stdin_bytes = ensure_stdin_fits("range", &stdin, settings.max_stdin_bytes)?;
    tracing::info!(
        range_stdin_bytes,
        span = ?inputs.span,
        chains = ?chains,
        "Checked the range request"
    );
    Ok(CheckedRange { stdin, outputs })
}

/// Proves the range of one span over some of its chains, as one request.
trait RangeProver: Sync {
    /// Proves the range over `chains` in `node`'s slot, from `checked` when the span's check
    /// collected it, and in mock mode only collects and checks it.
    fn prove_range_leaf<'s>(
        &'s self,
        chains: &'s [U256],
        checked: Option<CheckedRange>,
        node: &'s RangeProgress,
    ) -> BoxFuture<'s, Result<RangeResult>>;
}

/// The range requests of one checked span.
struct SpanRange<'r, 'a, 'b> {
    attempt: &'r GameAttempt<'a, 'b>,
    /// `None` in mock mode, which requests nothing.
    keys: Option<&'r ProofKeys>,
    synthesized: &'r SynthesizedExecution,
    configs: &'r ChainConfigs,
}

impl RangeProver for SpanRange<'_, '_, '_> {
    fn prove_range_leaf<'s>(
        &'s self,
        chains: &'s [U256],
        checked: Option<CheckedRange>,
        node: &'s RangeProgress,
    ) -> BoxFuture<'s, Result<RangeResult>> {
        async move {
            check_log_batches(&self.attempt.logs.proofs)?;
            let CheckedRange { stdin, outputs } = match checked {
                Some(checked) => checked,
                None => check_range(self.attempt, self.synthesized, self.configs, chains).await?,
            };
            let proof = match self.keys {
                None => None,
                Some(keys) => Some(
                    prove_range_request(
                        self.attempt.provider,
                        keys,
                        stdin,
                        &outputs,
                        &node.request,
                    )
                    .await?,
                ),
            };
            Ok(RangeResult { outputs, proof })
        }
        .boxed()
    }
}

/// Proves the range of `span` over `chains` as one request, from `checked` if given, or, once a
/// single timestamp exceeds a limit, as two chain halves recorded on `node`, in chain order. A
/// span of several timestamps returns the error for [`prove_span`] to bisect; one chain over a
/// size limit is unprovable.
fn prove_range<'s, P: RangeProver>(
    prover: &'s P,
    span: ChunkSpan,
    chains: &'s [U256],
    checked: Option<CheckedRange>,
    node: &'s RangeProgress,
) -> BoxFuture<'s, Result<Vec<RangeResult>>> {
    async move {
        if let Some(result) = node.completed.lock().clone() {
            return Ok(vec![result]);
        }
        if let Some(halves) = node.split.get() {
            return prove_range_halves(prover, span, chains, &halves).await;
        }
        let err = match prover.prove_range_leaf(chains, checked, node).await {
            Ok(result) => {
                *node.completed.lock() = Some(result.clone());
                return Ok(vec![result]);
            }
            Err(err) if span.is_splittable() => return Err(err),
            Err(err) => err,
        };
        match limit_outcome(&err, exceeds_limits(&err), chains.len() > 1) {
            LimitOutcome::Fail => Err(err),
            LimitOutcome::TooLarge => Err(too_large_to_prove(
                format_args!("timestamp {} chains {chains:?}", span.claimed),
                &err,
            )),
            LimitOutcome::Split => {
                let (first, second) = chains.split_at(chains.len() / 2);
                tracing::warn!(
                    timestamp = span.claimed,
                    first_half = ?first,
                    second_half = ?second,
                    error = %format!("{err:#}"),
                    "Range request exceeds proving limits; splitting by chain"
                );
                let halves = node.split.record_counted(ProposerGauge::RangeChainSplits);
                prove_range_halves(prover, span, chains, &halves).await
            }
        }
    }
    .boxed()
}

/// Proves the ranges of the two chain `halves` of `chains`, in chain order.
async fn prove_range_halves<P: RangeProver>(
    prover: &P,
    span: ChunkSpan,
    chains: &[U256],
    halves: &[RangeProgress; 2],
) -> Result<Vec<RangeResult>> {
    let (first, second) = chains.split_at(chains.len() / 2);
    let mut ranges = prove_range(prover, span, first, None, &halves[0]).await?;
    ranges.extend(prove_range(prover, span, second, None, &halves[1]).await?);
    Ok(ranges)
}

/// Collects the consolidation of `span` against `batches`, the span's live batches (see
/// [`LogStage::leaf_batches`]), estimates it, and checks it against its budget and, with
/// [`LOG_BATCH_PROOF_STDIN_BYTES`] for each batch proof it will carry, against the stdin limit.
/// The collection takes the batches' entries, since each batch proof is verified to commit
/// exactly them.
async fn check_consolidation(
    attempt: &GameAttempt<'_, '_>,
    span: ChunkSpan,
    synthesized: &SynthesizedExecution,
    configs: &ChainConfigs,
    batches: &[Arc<LogBatch>],
) -> Result<CheckedConsolidation> {
    let GameAttempt { host_inputs, game, logs, settings, .. } = *attempt;
    let timestamps = synthesized.range_inputs.span;
    let dir = collection_dir(settings.data_dir.as_deref())?;
    let host = build_interop_host(
        host_inputs,
        game.l1_head,
        &synthesized.previous_super_root_proof_bytes,
        synthesized.current_super_root,
        timestamps.end,
        preimage_store(dir.as_ref()).as_deref(),
    )?;
    let log_trees = dir.as_ref().map(|dir| dir.path().join(LOG_TREE_DIR));
    let entries: Vec<Vec<u8>> = batches.iter().map(|batch| batch.expected.clone()).collect();
    let collected = synthesized
        .collect_consolidation_witness(host, Some(configs), &entries, log_trees.as_deref())
        .await;
    remove_collection_dir(dir).await;
    let collected = collected.with_context(|| {
        format!("consolidation witness collection failed for span {timestamps:?}")
    })?;

    let stage = &logs.stage;
    let batch_refs: Vec<&LogBatch> = batches.iter().map(|batch| &**batch).collect();
    let covering = cover(&batch_refs, &collected.served)?;
    let carried: Vec<&LogBatch> = covering.iter().map(|&index| batch_refs[index]).collect();
    let estimate = estimate_consolidation_pgu(&consolidation_cost(
        stage.span_costs(game, span)?,
        &collected,
        &carried,
    ));
    if stage.table && !collected.missing.is_empty() {
        // A block read without an entry means the stage's scan is out of date or wrong.
        stage.mark_stale();
    }
    let request = CollectedRequest {
        span: timestamps,
        missing: &collected.missing,
        estimate,
        batch_proofs: carried.len(),
    };
    check_collected(stage.table, &request, settings.range_gas_limit, span.is_splittable())?;
    let log_commitments = LogCommitmentInputs {
        batches: covering.iter().map(|&index| entries[index].clone()).collect(),
        openings: collected.openings,
    };
    let stdin = build_super_consolidation_stdin(
        &synthesized.consolidation_inputs,
        collected.witness,
        &log_commitments,
        None,
    )?;
    let consolidation_stdin_bytes = match ensure_consolidation_fits(
        &stdin,
        carried.len(),
        settings.max_stdin_bytes,
    ) {
        Ok(bytes) => bytes,
        Err(err) => {
            let (budget, witness_limit) =
                (request_budget(settings.log_gas_limit), settings.max_stdin_bytes.get());
            if is_too_large(&err) &&
                stage.record_own_batches(
                    span,
                    &carried,
                    &collected.served,
                    budget,
                    witness_limit,
                )?
            {
                // Flattened, so the attempt fails without the game counting as unprovable.
                bail!(
                    "timestamp {} needs its own log batches, which the next attempt proves: {err:#}",
                    span.claimed
                );
            }
            return Err(err);
        }
    };
    tracing::info!(
        estimate,
        budget = request_budget(settings.range_gas_limit),
        batch_proofs = carried.len(),
        receipts_path_blocks = collected.missing.len(),
        read_bytes = collected.read_bytes,
        consolidation_stdin_bytes,
        "Checked the consolidation request"
    );
    Ok(CheckedConsolidation {
        stdin,
        outputs: collected.outputs,
        covering: covering.iter().map(|&index| Arc::clone(&batches[index])).collect(),
    })
}

/// The proofs of `covering`, from `proven`; `None` when a batch of `covering` was split after the
/// consolidation was collected, so it has no proof.
fn covering_proofs(
    covering: &[Arc<LogBatch>],
    proven: &[ProvenBatch],
) -> Option<Vec<Arc<SP1ProofWithPublicValues>>> {
    let proofs: HashMap<B256, &Arc<SP1ProofWithPublicValues>> =
        proven.iter().map(|proven| (proven.batch.id, &proven.proof)).collect();
    covering.iter().map(|batch| proofs.get(&batch.id).map(|proof| Arc::clone(proof))).collect()
}

/// `consolidation` with the proofs of the batches it carries, from `proven`. A consolidation that
/// carries a batch split since its collection is dropped and collected again by `recollect`,
/// against the live batches of its span, which `proven` holds once every batch is proven.
async fn with_batch_proofs(
    consolidation: CheckedConsolidation,
    proven: &[ProvenBatch],
    recollect: impl AsyncFnOnce() -> Result<CheckedConsolidation>,
) -> Result<(CheckedConsolidation, Vec<Arc<SP1ProofWithPublicValues>>)> {
    if let Some(proofs) = covering_proofs(&consolidation.covering, proven) {
        return Ok((consolidation, proofs));
    }
    tracing::info!("A carried log batch was split; collecting the consolidation again");
    drop(consolidation);
    let consolidation = recollect().await?;
    let proofs = covering_proofs(&consolidation.covering, proven)
        .context("a carried log batch has no proof")?;
    Ok((consolidation, proofs))
}

/// Proves the span's range requests with an SP1 provider, collecting those it has not checked yet
/// (see [`prove_range`]), then adds the covering batch proofs to the consolidation stdin (see
/// [`with_batch_proofs`]), checks it again, and proves the consolidation. The mock provider
/// requests nothing.
async fn prove_checked_span(
    attempt: &GameAttempt<'_, '_>,
    checked: CheckedSpan,
    node: &ChunkProgress,
) -> Result<SpanResult> {
    let GameAttempt { provider, keys, logs, settings, .. } = *attempt;
    let CheckedSpan { span, synthesized, configs, range, mut consolidation } = checked;
    let keys = if provider.proves_with_sp1() {
        Some(keys.context("SP1 proving requires prestate proving keys")?)
    } else {
        None
    };
    let prover = SpanRange { attempt, keys, synthesized: &synthesized, configs: &configs };
    let ranges =
        prove_range(&prover, span, &synthesized.range_inputs.chain_ids, range, &node.range).await?;
    let (range_outputs, range_proofs): (Vec<_>, Vec<_>) =
        ranges.into_iter().map(|range| (range.outputs, range.proof)).unzip();
    let Some(keys) = keys else {
        return Ok(SpanResult {
            range_outputs,
            consolidation_outputs: consolidation.outputs,
            proofs: None,
        });
    };
    if !consolidation.covering.is_empty() {
        let proven = logs.proofs.clone().await.map_err(|err| batch_failure(&err))?;
        let (proven_consolidation, proofs) =
            with_batch_proofs(consolidation, &proven, async || {
                let batches = logs.stage.leaf_batches(span);
                check_consolidation(attempt, span, &synthesized, &configs, &batches).await
            })
            .await?;
        consolidation = proven_consolidation;
        let entries: Vec<&[u8]> =
            consolidation.covering.iter().map(|batch| batch.expected.as_slice()).collect();
        write_log_commitment_proofs(&mut consolidation.stdin, &keys.log_vk, &entries, &proofs)?;
        ensure_stdin_fits("consolidation", &consolidation.stdin, settings.max_stdin_bytes)?;
    }
    let CheckedConsolidation { stdin, outputs, .. } = consolidation;
    let proof =
        prove_consolidation_request(provider, keys, stdin, &outputs, &node.consolidation_request)
            .await?;
    let ranges = range_proofs
        .into_iter()
        .collect::<Option<_>>()
        .context("a network range request has no proof")?;
    Ok(SpanResult {
        range_outputs,
        consolidation_outputs: outputs,
        proofs: Some(SpanProofs { ranges, consolidation: proof }),
    })
}

/// Synthesizes the guest inputs of `span` from the game's verified responses.
fn synthesize_chunk(
    game: &GameProofInputs,
    responses: &[SuperRootAtTimestampResponse],
    span: ChunkSpan,
) -> Result<SynthesizedExecution> {
    let first = (span.agreed - game.starting_ts) as usize;
    let last = (span.claimed - game.starting_ts) as usize;
    let timestamps = TimestampSpan::new(span.agreed + 1, span.claimed)
        .map_err(|err| anyhow!("invalid chunk span: {err:?}"))?;
    synthesize_execution(timestamps, game.l1_head, game.l1_head_number, &responses[first..=last])
        .with_context(|| {
            format!("failed to synthesize span {}..={}", timestamps.start, timestamps.end)
        })
}

/// True when `err` shows a request over a size limit: its witness or its stdin.
fn is_too_large(err: &anyhow::Error) -> bool {
    is_witness_too_large(err) || err.chain().any(|cause| cause.is::<StdinTooLarge>())
}

/// True when `err` shows a request that the prover cannot execute.
fn is_unexecutable(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ProofWaitError>(),
            Some(ProofWaitError::Terminal { state: ProofTerminalState::Unexecutable, .. })
        )
    })
}

/// True when `err` shows that a request is too large to prove as it is: a request over a size
/// limit or the range chain limit, an estimate over the budget, or one of the span's own requests
/// that the prover cannot execute. A batch failure reaches a span flattened ([`batch_failure`]), so
/// it never matches.
///
/// Any `Unexecutable` counts, whatever SPN's execute-failure cause: SP1 execution is
/// deterministic, so the same span cannot succeed on resubmission. A guest failure is bisected
/// down to a single timestamp, then split down to a single chain: up to ceil(log2) of the span
/// length and of the chain count in more failing requests, and as many proofs of earlier halves
/// bought and then wasted.
fn exceeds_limits(err: &anyhow::Error) -> bool {
    is_too_large(err) ||
        is_unexecutable(err) ||
        err.chain()
            .any(|cause| cause.is::<EstimateOverBudget>() || cause.is::<RangeOverChainLimit>())
}

/// Proves `span` as its range requests and one consolidation or, once it exceeds a limit, as two
/// halves recorded on `node` and proved in timestamp order.
///
/// The halves stay on `node` across scheduler retries, so a span over a limit is not collected
/// again, and each half caches its own result. The caller caches `node`'s result. The range of a
/// single timestamp over a limit is split by chain (see [`prove_range`]). A single timestamp's
/// consolidation over a size limit is unprovable; one over its estimate is requested anyway (see
/// [`check_collected`]); and one that the prover cannot execute stays terminal.
fn prove_span<'s, P: SpanProver>(
    prover: &'s P,
    index: usize,
    span: ChunkSpan,
    synthesized: Option<SynthesizedExecution>,
    node: &'s ChunkProgress,
) -> BoxFuture<'s, Result<ChunkResult>> {
    async move {
        if let Some(halves) = node.split.get() {
            prove_span_halves(prover, index, span, &halves).await
        } else {
            let leaf = async {
                let range_proved = node.range.completed.lock().is_some();
                let checked = prover.check_leaf(span, synthesized, range_proved).await?;
                prover.prove_leaf(checked, node).await
            };
            match leaf.await {
                Ok(result) => Ok(ChunkResult { index, spans: vec![result] }),
                Err(err) => match limit_outcome(&err, exceeds_limits(&err), span.is_splittable()) {
                    LimitOutcome::Fail => Err(err),
                    LimitOutcome::TooLarge => {
                        Err(too_large_to_prove(format_args!("timestamp {}", span.claimed), &err))
                    }
                    LimitOutcome::Split => {
                        tracing::warn!(
                            chunk_index = index,
                            agreed_timestamp = span.agreed,
                            claimed_timestamp = span.claimed,
                            split_timestamp = span.halves()[0].claimed,
                            error = %format!("{err:#}"),
                            "Span exceeds proving limits; bisecting"
                        );
                        let halves = node.split.record_counted(ProposerGauge::SpanBisections);
                        prove_span_halves(prover, index, span, &halves).await
                    }
                },
            }
        }
    }
    .boxed()
}

/// Proves the two `halves` of `span` in timestamp order, each caching its own result.
async fn prove_span_halves<P: SpanProver>(
    prover: &P,
    index: usize,
    span: ChunkSpan,
    halves: &[ChunkProgress; 2],
) -> Result<ChunkResult> {
    let mut spans = Vec::new();
    for (half, span) in halves.iter().zip(span.halves()) {
        let result =
            run_chunk_with_progress(half, prove_span(prover, index, span, None, half)).await?;
        spans.extend(result.spans.iter().cloned());
    }
    Ok(ChunkResult { index, spans })
}

/// Proves one top-level chunk, bisecting it as needed, and returns its spans for game-level
/// aggregation.
///
/// Per-span request state lives in `progress`. The caller caches this function's result only
/// after every child proof completes.
async fn prove_chunk(
    attempt: &GameAttempt<'_, '_>,
    plan: ChunkPlan,
    chunk_count: usize,
    progress: Arc<GameProgress>,
) -> Result<ChunkResult> {
    let index = plan.index;
    let agreed_timestamp = plan.agreed_timestamp;
    let claimed_timestamp = plan.claimed_timestamp;
    with_proof_replay_chunk_span(
        index,
        chunk_count,
        agreed_timestamp,
        claimed_timestamp,
        async move {
            let span = ChunkSpan { agreed: agreed_timestamp, claimed: claimed_timestamp };
            let result =
                prove_span(attempt, index, span, Some(plan.synthesized), &progress.chunks[index])
                    .await;
            match &result {
                Ok(chunk) => tracing::info!(
                    span_count = chunk.spans.len(),
                    range_transition_count = chunk
                        .spans
                        .iter()
                        .flat_map(|span| &span.range_outputs)
                        .map(|outputs| outputs.transitions.len())
                        .sum::<usize>(),
                    consolidation_transition_count = chunk
                        .spans
                        .iter()
                        .map(|span| span.consolidation_outputs.transitions.len())
                        .sum::<usize>(),
                    proofs_generated = chunk.spans.iter().all(|span| span.proofs.is_some()),
                    "Proof replay chunk completed after validating range output-root/block bindings and consolidated super-root claims"
                ),
                Err(error) => tracing::error!(
                    error = ?error,
                    "Proof replay chunk failed"
                ),
            }
            result
        },
    )
    .await
}

/// A live batch of a game with its verified proof.
#[derive(Clone, Debug)]
struct ProvenBatch {
    batch: Arc<LogBatch>,
    proof: Arc<SP1ProofWithPublicValues>,
}

/// The live batches of a game with their proofs, in batch order.
type ProvenBatches = Arc<[ProvenBatch]>;

/// Entry prefix of a witness collection's directory in the data directory.
const COLLECTION_DIR_PREFIX: &str = "collection-";
/// The kona-host preimage store in a collection directory.
const PREIMAGE_STORE_DIR: &str = "preimages";
/// The native run's log trees in a collection directory.
const LOG_TREE_DIR: &str = "log-trees";

/// A fresh directory for one witness collection, removed when dropped. `None` without a data
/// directory: the collection keeps its preimages and log trees in memory.
fn collection_dir(data_dir: Option<&Path>) -> Result<Option<TempDir>> {
    data_dir
        .map(|data_dir| {
            tempfile::Builder::new()
                .prefix(COLLECTION_DIR_PREFIX)
                .tempdir_in(data_dir)
                .with_context(|| {
                    format!("failed to create a collection directory under {}", data_dir.display())
                })
        })
        .transpose()
}

/// The kona-host preimage store path in `dir`; `None` keeps the preimages in memory.
fn preimage_store(dir: Option<&TempDir>) -> Option<PathBuf> {
    dir.map(|dir| dir.path().join(PREIMAGE_STORE_DIR))
}

/// Attempts to remove a collection directory before it is left to the next startup.
const COLLECTION_DIR_REMOVE_ATTEMPTS: u32 = 50;
/// The wait between attempts to remove a collection directory.
const COLLECTION_DIR_REMOVE_RETRY: Duration = Duration::from_millis(100);

/// Removes `dir` on a blocking thread, since its preimage store can hold GBs. kona-host aborts its
/// server tasks without awaiting them, so the store can still be closing and deleting its files
/// when the collection returns; the removal is retried while the directory is not empty. A
/// directory that stays is logged and left to the next startup.
async fn remove_collection_dir(dir: Option<TempDir>) {
    let Some(dir) = dir else { return };
    let path = dir.keep();
    let mut error = String::new();
    for _ in 0..COLLECTION_DIR_REMOVE_ATTEMPTS {
        let target = path.clone();
        match tokio::task::spawn_blocking(move || fs::remove_dir_all(target)).await {
            Ok(Ok(())) => return,
            Ok(Err(err)) if err.kind() == io::ErrorKind::NotFound => return,
            Ok(Err(err)) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
                error = err.to_string();
                tokio::time::sleep(COLLECTION_DIR_REMOVE_RETRY).await;
            }
            Ok(Err(err)) => {
                error = err.to_string();
                break;
            }
            Err(err) => {
                error = err.to_string();
                break;
            }
        }
    }
    tracing::warn!(path = %path.display(), error, "Failed to remove a collection directory");
}

/// Creates `data_dir`, removes the `collection-*` entries an earlier process left, and checks that
/// a collection directory can be created. A killed collection leaves its directory behind, and
/// the directory survives a container restart.
pub(crate) fn prepare_data_dir(data_dir: &Path) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create data directory {}", data_dir.display()))?;
    let entries = fs::read_dir(data_dir)
        .with_context(|| format!("failed to read data directory {}", data_dir.display()))?;
    for entry in entries {
        let path = entry
            .with_context(|| format!("failed to read data directory {}", data_dir.display()))?
            .path();
        let owned = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(COLLECTION_DIR_PREFIX));
        if owned {
            fs::remove_dir_all(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
        }
    }
    drop(collection_dir(Some(data_dir))?);
    Ok(())
}

/// The proven batches of a game, shared by its chunk tasks.
type LogBatchProofs<'a> = Shared<BoxFuture<'a, Result<ProvenBatches, Arc<anyhow::Error>>>>;

/// The log-commitment stage of a game: its path and, on the table path, its batches. It serves
/// later attempts until a collection reads a block without an entry.
#[derive(Default)]
struct LogStage {
    table: bool,
    /// The scanned costs of the game's transitions, by timestamp (see [`LogStage::span_costs`]).
    costs: Vec<ScannedTimestampCost>,
    /// The table path's batches, each once by ID: the game's, then those of timestamps given their
    /// own. Empty on the receipts path.
    batches: Vec<LogBatchProgress>,
    /// How many of `batches` are the game's.
    game_batches: usize,
    /// The indices into `batches` of each timestamp's own batches, by timestamp.
    timestamp_batches: BTreeMap<u64, Vec<usize>>,
    /// Own batches recorded for timestamps by [`LogStage::record_own_batches`], which the next
    /// attempt adds (see [`LogStage::with_own_batches`]).
    recorded_own_batches: Mutex<BTreeMap<u64, Vec<LogBatch>>>,
    /// Set when the next attempt must scan the span again.
    stale: AtomicBool,
}

impl LogStage {
    fn mark_stale(&self) {
        self.stale.store(true, Ordering::Relaxed);
    }

    fn is_stale(&self) -> bool {
        self.stale.load(Ordering::Relaxed)
    }

    /// The live batches that a consolidation of `span` is collected against, in batch order: a
    /// single timestamp's own batches when it has them, otherwise the game-wide batches. A split
    /// batch's halves stand for it in either group.
    fn leaf_batches(&self, span: ChunkSpan) -> Vec<Arc<LogBatch>> {
        let own = self.timestamp_batches.get(&span.claimed).filter(|_| !span.is_splittable());
        let mut leaves = Vec::new();
        let mut visit = |progress: &LogBatchProgress| {
            progress.visit_leaves(&mut |leaf| leaves.push(Arc::clone(&leaf.batch)));
        };
        match own {
            Some(indices) => {
                for &index in indices {
                    visit(&self.batches[index]);
                }
            }
            None => {
                for progress in &self.batches[..self.game_batches] {
                    visit(progress);
                }
            }
        }
        leaves
    }

    /// The scanned costs of the transitions of `span`.
    fn span_costs(
        &self,
        game: &GameProofInputs,
        span: ChunkSpan,
    ) -> Result<&[ScannedTimestampCost]> {
        let first = (span.agreed - game.starting_ts) as usize;
        let last = (span.claimed - game.starting_ts) as usize;
        self.costs.get(first..last).context("the log stage has no costs for the span")
    }

    /// Records the own batches of the single timestamp of `span`, whose consolidation carries
    /// `carried`, the game's batches that hold `served`, over the stdin limit, when they are fewer
    /// than `carried` (see [`own_log_batches`]), and returns whether it did. A span of several
    /// timestamps, or a timestamp that has its own batches already, gets none.
    fn record_own_batches(
        &self,
        span: ChunkSpan,
        carried: &[&LogBatch],
        served: &[B256],
        budget: u64,
        witness_limit: u64,
    ) -> Result<bool> {
        if span.is_splittable() || self.timestamp_batches.contains_key(&span.claimed) {
            return Ok(false);
        }
        let own = own_log_batches(carried, served, budget, witness_limit)?;
        if own.len() >= carried.len() {
            return Ok(false);
        }
        tracing::warn!(
            timestamp = span.claimed,
            game_batches = carried.len(),
            own_batches = own.len(),
            "Timestamp's consolidation does not fit with the game's log batches; giving it its own"
        );
        ProposerGauge::LogTimestampBatchSets.increment(1.0);
        self.recorded_own_batches.lock().insert(span.claimed, own);
        Ok(true)
    }

    /// This stage with the recorded own batches added (see [`LogStage::new`]); `None` when none
    /// are recorded.
    fn with_own_batches(&self) -> Option<Self> {
        if self.recorded_own_batches.lock().is_empty() {
            return None;
        }
        let game =
            self.batches[..self.game_batches].iter().map(LogBatchProgress::carried).collect();
        Some(Self::new(self.table, self.costs.clone(), game, self.take_own_batches()))
    }

    /// The own batches of each timestamp, applied or recorded since (which it takes), each carried
    /// with its request and split when this stage holds it already.
    fn take_own_batches(&self) -> BTreeMap<u64, Vec<LogBatchProgress>> {
        let held: HashMap<B256, &LogBatchProgress> =
            self.batches.iter().map(|progress| (progress.batch.id, progress)).collect();
        let mut own: BTreeMap<u64, Vec<LogBatchProgress>> = self
            .timestamp_batches
            .iter()
            .map(|(&timestamp, indices)| {
                (timestamp, indices.iter().map(|&index| self.batches[index].carried()).collect())
            })
            .collect();
        for (timestamp, batches) in std::mem::take(&mut *self.recorded_own_batches.lock()) {
            let batches = batches
                .into_iter()
                .map(|batch| {
                    held.get(&batch.id)
                        .map_or_else(|| LogBatchProgress::new(batch), |progress| progress.carried())
                })
                .collect();
            own.insert(timestamp, batches);
        }
        own
    }

    /// The stage of the game's batches `game` and each timestamp's `own` batches, added after them
    /// once by ID.
    fn new(
        table: bool,
        costs: Vec<ScannedTimestampCost>,
        game: Vec<LogBatchProgress>,
        own: BTreeMap<u64, Vec<LogBatchProgress>>,
    ) -> Self {
        let game_batches = game.len();
        let mut batches = game;
        let mut index_of: HashMap<B256, usize> = batches
            .iter()
            .enumerate()
            .map(|(index, progress)| (progress.batch.id, index))
            .collect();
        let timestamp_batches = own
            .into_iter()
            .map(|(timestamp, own)| {
                let indices = own
                    .into_iter()
                    .map(|progress| {
                        *index_of.entry(progress.batch.id).or_insert_with(|| {
                            batches.push(progress);
                            batches.len() - 1
                        })
                    })
                    .collect();
                (timestamp, indices)
            })
            .collect();
        Self { table, costs, batches, game_batches, timestamp_batches, ..Default::default() }
    }
}

/// The log-commitment stage of one game attempt.
struct GameLogs<'a> {
    stage: Arc<LogStage>,
    /// Chunk tasks await these before they add batch proofs to a consolidation.
    proofs: LogBatchProofs<'a>,
}

impl GameLogs<'_> {
    fn without_batches(stage: Arc<LogStage>) -> Self {
        Self { stage, proofs: futures::future::ready(Ok(ProvenBatches::from([]))).boxed().shared() }
    }
}

/// What the chunk tasks of one game attempt share.
#[derive(Clone, Copy)]
struct GameAttempt<'a, 'b> {
    provider: &'a ProofProvider,
    keys: Option<&'a ProofKeys>,
    host_inputs: &'a HostInputs,
    game: &'a GameProofInputs,
    /// The verified responses of the game's span, for the inputs of a bisected span's halves.
    responses: &'a [SuperRootAtTimestampResponse],
    logs: &'b GameLogs<'a>,
    settings: &'a LogProofSettings,
}

/// The game's log stage, from `progress` or from a new scan, with every batch request submitted
/// before any wait.
async fn start_game_logs<'a>(
    provider: &'a ProofProvider,
    keys: Option<&'a ProofKeys>,
    host_inputs: &HostInputs,
    request: &ProveGameRequest<'a>,
    plans: &[ChunkPlan],
    progress: &GameProgress,
) -> Result<GameLogs<'a>> {
    let stage = match progress.log_stage() {
        Some(stage) if !stage.is_stale() => {
            stage.with_own_batches().map_or(stage, |extended| progress.store_log_stage(extended))
        }
        previous => progress.store_log_stage(
            scan_log_stage(host_inputs, request, plans, previous.as_deref()).await?,
        ),
    };
    if !stage.table {
        return Ok(GameLogs::without_batches(stage));
    }
    let max_stdin_bytes = request.log.max_stdin_bytes;
    let prover: Arc<dyn LogBatchProver + 'a> = if provider.proves_with_sp1() {
        Arc::new(Sp1LogProver {
            provider,
            keys: keys.context("SP1 proving requires prestate proving keys")?,
            l2: request.l2,
            max_stdin_bytes,
            poll_interval: log_batch_poll_interval(stage.batches.len()),
        })
    } else {
        Arc::new(MockLogProver { l2: request.l2, max_stdin_bytes })
    };
    let proofs = start_log_batches(prover, Arc::clone(&stage)).await?;
    Ok(GameLogs { stage, proofs })
}

/// Scans the span and, on the table path, makes the batches, with the requests of `previous` (see
/// [`batch_progress`]) and its own batches (see [`LogStage::take_own_batches`]). A replaced head is
/// read through the first chunk's host, which serves every timestamp of the game, since the
/// re-execution reads only the game's L1 head.
async fn scan_log_stage(
    host_inputs: &HostInputs,
    request: &ProveGameRequest<'_>,
    plans: &[ChunkPlan],
    previous: Option<&LogStage>,
) -> Result<LogStage> {
    let first = plans.first().context("game proof has no chunks")?;
    let host = build_interop_host(
        host_inputs,
        request.game.l1_head,
        &first.synthesized.previous_super_root_proof_bytes,
        first.synthesized.current_super_root,
        first.claimed_timestamp,
        None,
    )?;
    let configs =
        deployment_chain_configs(&host, &first.synthesized.range_inputs.super_root_chain_ids())?;
    let scan = scan_span(request.l2, &HostReplacedBlocks(host), request.responses, &configs)
        .await
        .context("failed to scan the span's executing messages")?;
    let last = plans.last().context("game proof has no chunks")?.last;
    let costs = timestamp_costs(&scan, last);
    let settings = request.log;
    let table = settings.path == LogPath::Table;
    tracing::info!(
        table,
        referenced_blocks = scan.blocks.len(),
        "Scanned the span's executing messages"
    );
    let batches = if table {
        // TODO(proofs-team#31): reuse the batches of earlier games from a persistent cache keyed
        // by receipts root and log vkey.
        let batches =
            make_log_batches(request.l2, &scan, settings.log_gas_limit, settings.max_stdin_bytes)
                .await?;
        batch_progress(batches, previous)
    } else {
        Vec::new()
    };
    let own = previous.map(LogStage::take_own_batches).unwrap_or_default();
    Ok(LogStage::new(table, costs, batches, own))
}

/// The progress of `batches`. A batch of `previous` with the same ID keeps its request and its
/// split.
fn batch_progress(batches: Vec<LogBatch>, previous: Option<&LogStage>) -> Vec<LogBatchProgress> {
    let mut carried: HashMap<B256, &LogBatchProgress> = previous
        .iter()
        .flat_map(|previous| &previous.batches)
        .map(|progress| (progress.batch.id, progress))
        .collect();
    batches
        .into_iter()
        .map(|batch| {
            carried
                .remove(&batch.id)
                .map_or_else(|| LogBatchProgress::new(batch), LogBatchProgress::carried)
        })
        .collect()
}

/// Submits every batch request of `stage` that is not submitted yet, and returns the wait for
/// their proofs.
async fn start_log_batches<'a>(
    prover: Arc<dyn LogBatchProver + 'a>,
    stage: Arc<LogStage>,
) -> Result<LogBatchProofs<'a>> {
    submit_log_batches(prover.as_ref(), &stage.batches).await?;
    Ok(async move { wait_for_log_batches(prover.as_ref(), &stage.batches).await.map_err(Arc::new) }
        .boxed()
        .shared())
}

/// A batch failure as a chunk sees it: flattened, so it never reads as a limit of the chunk's own
/// requests (see [`exceeds_limits`]), but still unprovable if the batch is.
fn batch_failure(err: &anyhow::Error) -> anyhow::Error {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<GameUnprovable>())
        .map_or_else(|| anyhow!("{err:#}"), |unprovable| unprovable.clone().into())
}

/// Fails once the batch proofs failed, so a chunk admitted after a batch failure does no work.
fn check_log_batches(proofs: &LogBatchProofs<'_>) -> Result<()> {
    if let Some(Err(err)) = proofs.peek() {
        return Err(batch_failure(err));
    }
    Ok(())
}

/// Runs `chunks` while it polls the batch proofs, so batch requests progress during the first
/// range proofs. After a batch failure, the admitted chunks run to their end and the attempt
/// returns the batch error, unless a chunk found the game unprovable.
async fn run_with_log_batches<T>(
    chunks: impl Future<Output = Result<T>>,
    mut proofs: LogBatchProofs<'_>,
) -> Result<T> {
    tokio::pin!(chunks);
    let mut batch_error = None;
    let mut waiting = true;
    let result = loop {
        tokio::select! {
            result = &mut chunks => break result,
            batches = &mut proofs, if waiting => {
                waiting = false;
                batch_error = batches.err();
            }
        }
    };
    match (result, batch_error) {
        (Err(err), _) if is_unprovable(&err) => Err(err),
        (_, Some(err)) => Err(batch_failure(&err)),
        (result, None) => result,
    }
}

/// Selects cached progress and rejects terminal attempts before returning executable chunks.
fn plan_game_attempt(
    provider: &ProofProvider,
    keys: Option<&ProofKeys>,
    request: &ProveGameRequest<'_>,
) -> Result<(Vec<ChunkPlan>, Arc<GameProgress>)> {
    let ProveGameRequest { game_address, game, responses, split, proof_progress, .. } = *request;
    let chunks = split.split(game.starting_ts, game.claim_ts)?;
    let mut plans = Vec::with_capacity(chunks.len());
    let mut chunk_identities = Vec::with_capacity(chunks.len());
    for (index, (agreed_ts, claimed_ts)) in chunks.into_iter().enumerate() {
        let last = (claimed_ts - game.starting_ts) as usize;
        let synthesized = synthesize_chunk(
            game,
            responses,
            ChunkSpan { agreed: agreed_ts, claimed: claimed_ts },
        )?;
        chunk_identities.push(ChunkIdentity {
            index: u8::try_from(index).context("chunk index exceeds u8")?,
            agreed_ts,
            claimed_ts,
            range_input_digest: fingerprint(&synthesized.range_inputs)?,
            consolidation_input_digest: fingerprint(&synthesized.consolidation_inputs)?,
        });
        plans.push(ChunkPlan {
            index,
            agreed_timestamp: agreed_ts,
            claimed_timestamp: claimed_ts,
            last,
            synthesized,
        });
    }
    let identity = AttemptIdentity {
        game: game.clone(),
        provider: provider_identity(provider, keys)?,
        chunks: chunk_identities,
    };
    let progress = proof_progress.load_or_create(game_address, identity);
    progress.check_terminal_requests()?;
    Ok((plans, progress))
}

/// Log-commitment and stdin settings of game proofs.
#[derive(Debug, Clone)]
pub(crate) struct LogProofSettings {
    pub(crate) path: LogPath,
    /// The range and consolidation request gas limit.
    pub(crate) range_gas_limit: u64,
    pub(crate) log_gas_limit: u64,
    /// The encoded stdin limit of each range, consolidation, and log-commitment request.
    pub(crate) max_stdin_bytes: StdinByteLimit,
    /// Where witness collections keep their preimage stores and log trees; `None` keeps them in
    /// memory.
    pub(crate) data_dir: Option<PathBuf>,
    /// Testing only: most chains one range request may prove; `None` is no limit.
    pub(crate) testing_max_range_chains: Option<NonZeroUsize>,
}

/// Inputs for one in-process game-proving attempt.
pub(crate) struct ProveGameRequest<'a> {
    /// Dispute game whose work owns the cache entry.
    pub(crate) game_address: Address,
    /// Immutable inputs bound into the proof.
    pub(crate) game: &'a GameProofInputs,
    /// Validated super-root responses covering the game span.
    pub(crate) responses: &'a [SuperRootAtTimestampResponse],
    /// Number of chunks used for the span.
    pub(crate) split: RangeSplitCount,
    /// Maximum number of concurrently active chunk tasks.
    pub(crate) max_concurrent: NonZeroUsize,
    /// Process-local progress retained between scheduler attempts.
    pub(crate) proof_progress: &'a InMemoryProofProgress,
    /// L2 reads for the message scan and the log-commitment batches.
    pub(crate) l2: &'a dyn L2BlockSource,
    pub(crate) log: &'a LogProofSettings,
}

/// Proves the game's span end to end and returns the on-chain proof bytes.
///
/// `keys` must be `Some` for an SP1 provider (resolved per-prestate through the
/// prestate cache) and may be `None` in mock mode.
pub(crate) async fn prove_game_inner(
    provider: &ProofProvider,
    keys: Option<&ProofKeys>,
    host_inputs: &HostInputs,
    request: ProveGameRequest<'_>,
) -> Result<Vec<u8>> {
    if provider.proves_with_sp1() {
        ensure!(keys.is_some(), "SP1 proving requires prestate proving keys");
    }
    let (plans, progress) = plan_game_attempt(provider, keys, &request)?;
    let ProveGameRequest { game, responses, max_concurrent, log, .. } = request;
    let chunk_count = plans.len();
    tracing::info!(
        starting_ts = game.starting_ts,
        claim_ts = game.claim_ts,
        chunks = chunk_count,
        "Proving game span"
    );

    if provider.proves_with_sp1() &&
        let Some(proof) =
            reuse_fulfilled_aggregation(&progress.aggregation_request, game, |proof| {
                let keys = keys.context("SP1 proving requires prestate proving keys")?;
                provider.verify_aggregation_proof(keys, proof)
            })?
    {
        return Ok(proof);
    }

    let logs = if progress.chunks.iter().all(|chunk| chunk.completed.lock().is_some()) {
        GameLogs::without_batches(Arc::default())
    } else {
        start_game_logs(provider, keys, host_inputs, &request, &plans, &progress).await?
    };
    let attempt =
        GameAttempt { provider, keys, host_inputs, game, responses, logs: &logs, settings: log };
    let attempts = plans
        .into_iter()
        .map(|plan| {
            let index = plan.index;
            (index, prove_chunk(&attempt, plan, chunk_count, Arc::clone(&progress)))
        })
        .collect();

    let max_concurrent = max_concurrent.get().min(chunk_count);
    let mut results = run_with_log_batches(
        run_chunk_attempts_with_progress(attempts, Arc::clone(&progress), max_concurrent),
        logs.proofs.clone(),
    )
    .await?;
    results.sort_unstable_by_key(|chunk| chunk.index);
    ensure!(
        results.iter().map(|chunk| chunk.index).eq(0..chunk_count),
        "chunk results do not cover the game's chunks"
    );
    let spans: Vec<&SpanResult> = results.iter().flat_map(|chunk| &chunk.spans).collect();
    let range_outputs = spans.iter().flat_map(|span| span.range_outputs.iter().cloned()).collect();
    let consolidation_outputs =
        spans.iter().map(|span| span.consolidation_outputs.clone()).collect();

    let starting_data = responses
        .first()
        .and_then(|response| response.data.as_ref())
        .context("verified span response lost its data")?;
    let inputs = SuperAggregationInputs {
        l1_head: game.l1_head,
        starting_root_hash: game.starting_root,
        starting_super_root_proof: proof_from_super_v1(&starting_data.super_v1)?,
        root_claim: game.root_claim,
        l2_sequence_number: game.claim_ts,
        prover: game.prover,
        range_outputs,
        consolidation_outputs,
    };
    inputs.validate().with_context(|| {
        format!(
            "assembled aggregation inputs failed validation for span {}..={}",
            game.starting_ts, game.claim_ts
        )
    })?;

    match provider {
        ProofProvider::Mock(_) => {
            tracing::debug!(
                public_values = %alloy_primitives::hex::encode(inputs.zk_dispute_game_public_values()),
                "Mock provider: submitting placeholder proof bytes"
            );
            Ok(MOCK_PROOF_BYTES.to_vec())
        }
        ProofProvider::Network(_) | ProofProvider::LocalCuda(_) => {
            let keys = keys.context("SP1 proving requires prestate proving keys")?;
            let mut stdin = SP1Stdin::new();
            let proofs = spans
                .iter()
                .map(|span| span.proofs.as_ref())
                .collect::<Option<Vec<_>>>()
                .context("a span has no proofs")?;
            let range_proofs = proofs.iter().flat_map(|proofs| &proofs.ranges);
            let consolidation_proofs = proofs.iter().map(|proofs| &proofs.consolidation);
            for proof in range_proofs.chain(consolidation_proofs) {
                let SP1Proof::Compressed(compressed) = &proof.proof else {
                    bail!("child proof is not in compressed form");
                };
                stdin.write_proof((**compressed).clone(), keys.range_vk.vk.clone());
            }
            stdin.write(&inputs);

            let expected = inputs.zk_dispute_game_public_values();
            let aggregation = complete_request(
                &progress.aggregation_request,
                async move || provider.request_aggregation_proof(keys, stdin).await,
                async |proof_id| provider.wait_for_proof(proof_id).await,
                |proof| {
                    provider.verify_aggregation_proof(keys, proof)?;
                    ensure!(
                        proof.public_values.as_slice() == expected.as_slice(),
                        "aggregation proof public values do not match the game's expected tuple"
                    );
                    Ok(())
                },
            )
            .await?;
            Ok(aggregation.bytes())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet, HashMap},
        fmt::Write,
        path::Path,
        sync::{
            Arc, Mutex as StdMutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use alloy_primitives::{Address, U256, keccak256};
    use futures::StreamExt;
    use kona_sp1_client_utils::{
        log_commitment::LOG_COMMITMENT_ENTRY_LEN,
        super_root::{SuperOptimisticBlock, SuperRangeTransition, SuperRootError},
        test_utils::valid_aggregation_inputs,
    };
    use kona_sp1_super_range_executor::{
        BlockId, ChainId, ChainIdAndOutput, LogBatchBlock, OutputV0, OutputWithRequiredL1,
        SuperRootResponseData, SuperV1, WitnessTooLarge, batch_log_blocks,
        estimate_log_commitment_pgu,
    };
    use sp1_sdk::SP1PublicValues;
    use tracing::{
        Event, Instrument, Level, Metadata, Subscriber,
        field::{Field, Visit},
        span::{Attributes, Id, Record},
    };

    use super::*;
    use crate::config::DEFAULT_LOG_GAS_LIMIT;

    #[derive(Debug, Default)]
    struct CapturedSpan {
        name: String,
        parent: Option<u64>,
        fields: String,
        level: Option<Level>,
    }

    #[derive(Debug, Default)]
    struct TraceCapture {
        next_id: u64,
        spans: HashMap<u64, CapturedSpan>,
        entered: Vec<u64>,
        event_spans: Vec<u64>,
    }

    #[derive(Debug)]
    struct CapturingSubscriber(Arc<StdMutex<TraceCapture>>);

    struct FieldVisitor<'a>(&'a mut String);

    impl Visit for FieldVisitor<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            write!(self.0, "{}={value:?} ", field.name()).unwrap();
        }
    }

    impl Subscriber for CapturingSubscriber {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, attributes: &Attributes<'_>) -> Id {
            let mut capture = self.0.lock().unwrap();
            capture.next_id += 1;
            let id = capture.next_id;
            let parent = attributes
                .parent()
                .map(|parent| parent.clone().into_u64())
                .or_else(|| capture.entered.last().copied());
            let mut span = CapturedSpan {
                name: attributes.metadata().name().to_string(),
                parent,
                level: Some(*attributes.metadata().level()),
                ..Default::default()
            };
            attributes.record(&mut FieldVisitor(&mut span.fields));
            capture.spans.insert(id, span);
            Id::from_u64(id)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, _event: &Event<'_>) {
            let mut capture = self.0.lock().unwrap();
            let current = capture.entered.last().copied().unwrap();
            capture.event_spans.push(current);
        }

        fn enter(&self, span: &Id) {
            self.0.lock().unwrap().entered.push(span.clone().into_u64());
        }

        fn exit(&self, span: &Id) {
            assert_eq!(self.0.lock().unwrap().entered.pop(), Some(span.clone().into_u64()));
        }
    }

    /// An L2 source for tests that make no L2 reads.
    struct NoL2;

    #[async_trait::async_trait]
    impl L2BlockSource for NoL2 {
        async fn header_by_hash(
            &self,
            _chain_id: u64,
            _hash: B256,
        ) -> Result<alloy_consensus::Header> {
            bail!("no L2 reads in this test")
        }

        async fn header_by_number(
            &self,
            _chain_id: u64,
            _number: u64,
        ) -> Result<alloy_consensus::Sealed<alloy_consensus::Header>> {
            bail!("no L2 reads in this test")
        }

        async fn receipts(
            &self,
            _chain_id: u64,
            _hash: B256,
            _receipts_root: B256,
        ) -> Result<Vec<op_alloy_consensus::OpReceiptEnvelope>> {
            bail!("no L2 reads in this test")
        }
    }

    fn log_settings() -> LogProofSettings {
        LogProofSettings {
            path: LogPath::Table,
            range_gas_limit: 1,
            log_gas_limit: 1,
            max_stdin_bytes: StdinByteLimit::default(),
            data_dir: None,
            testing_max_range_chains: None,
        }
    }

    /// Pins the arithmetic buffer count to the SDK's bincode 1 encoding of the whole stdin.
    #[test]
    fn stdin_encoded_len_matches_full_encoding() {
        let mut stdin = SP1Stdin::new();
        stdin.write(&0x0102_0304_u64);
        stdin.write_slice(&[7u8; 1000]);
        stdin.write(&vec![1u32, 2, 3]);
        stdin.write_slice(&[]);

        let full = bincode1::serialize(&stdin).unwrap();

        assert_eq!(stdin_encoded_len(&stdin).unwrap(), full.len() as u64);
        assert_eq!(stdin_encoded_len(&SP1Stdin::new()).unwrap(), 24);
    }

    /// Pins a stdin at the limit accepted and one byte over it refused.
    #[test]
    fn stdin_at_the_limit_fits() {
        let mut stdin = SP1Stdin::new();
        stdin.write_slice(&[0; 100]);
        let bytes = stdin_encoded_len(&stdin).unwrap();
        let limit = |bytes| StdinByteLimit::new(bytes).unwrap();

        ensure_stdin_fits("range", &stdin, limit(bytes)).unwrap();
        let err = ensure_stdin_fits("range", &stdin, limit(bytes - 1)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<StdinTooLarge>(),
            Some(&StdinTooLarge { kind: "range", bytes, limit: bytes - 1 })
        );
    }

    /// Pins the consolidation pre-check counting each batch proof it will carry.
    #[test]
    fn consolidation_check_counts_each_batch_proof() {
        let mut stdin = SP1Stdin::new();
        stdin.write_slice(&[0; 100]);
        let bytes = stdin_encoded_len(&stdin).unwrap();
        let limit = bytes + LOG_BATCH_PROOF_STDIN_BYTES;
        let cap = StdinByteLimit::new(limit).unwrap();

        assert_eq!(ensure_consolidation_fits(&stdin, 1, cap).unwrap(), limit);
        let err = ensure_consolidation_fits(&stdin, 2, cap).unwrap_err();
        assert_eq!(
            err.downcast_ref::<StdinTooLarge>(),
            Some(&StdinTooLarge {
                kind: "consolidation",
                bytes: bytes + 2 * LOG_BATCH_PROOF_STDIN_BYTES,
                limit,
            })
        );
    }

    /// Pins startup cleanup: leftover collection directories go, other entries stay, and a
    /// missing data directory is created.
    #[test]
    fn prepare_data_dir_removes_only_collection_leftovers() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let leftover = data_dir.join(format!("{COLLECTION_DIR_PREFIX}abc"));
        std::fs::create_dir_all(leftover.join(PREIMAGE_STORE_DIR)).unwrap();
        std::fs::write(leftover.join(PREIMAGE_STORE_DIR).join("CURRENT"), b"x").unwrap();
        std::fs::write(data_dir.join("notes.txt"), b"keep").unwrap();
        std::fs::create_dir(data_dir.join("other")).unwrap();

        prepare_data_dir(&data_dir).unwrap();
        let mut entries: Vec<_> = std::fs::read_dir(&data_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        entries.sort();
        assert_eq!(entries, ["notes.txt", "other"]);

        let fresh = root.path().join("fresh/data");
        prepare_data_dir(&fresh).unwrap();
        assert!(fresh.is_dir());
    }

    /// Builds a self-consistent supernode response trusted by default.
    fn response_at(
        timestamp: u64,
        output_byte: u8,
        required_l1: u64,
    ) -> SuperRootAtTimestampResponse {
        use kona_sp1_client_utils::super_root::hash_super_root_proof;

        let chain_id = ChainId(U256::from(10));
        let output = OutputV0 {
            state_root: B256::repeat_byte(0x11),
            message_passer_storage_root: B256::repeat_byte(0x22),
            block_hash: B256::repeat_byte(output_byte),
        };
        let mut preimage = vec![0u8; 128];
        preimage[32..64].copy_from_slice(output.state_root.as_slice());
        preimage[64..96].copy_from_slice(output.message_passer_storage_root.as_slice());
        preimage[96..128].copy_from_slice(output.block_hash.as_slice());
        let output_root = keccak256(preimage);
        let super_v1 =
            SuperV1 { timestamp, chains: vec![ChainIdAndOutput { chain_id, output: output_root }] };
        let proof = proof_from_super_v1(&super_v1).unwrap();
        let super_root = B256::from(*hash_super_root_proof(&proof).unwrap());
        SuperRootAtTimestampResponse {
            current_l1: BlockId { number: required_l1 + 1, ..Default::default() },
            current_safe_timestamp: timestamp,
            current_local_safe_timestamp: timestamp,
            current_finalized_timestamp: timestamp,
            optimistic_at_timestamp: BTreeMap::from([(
                chain_id,
                OutputWithRequiredL1 {
                    output: Some(output),
                    output_root,
                    required_l1: BlockId { number: required_l1, ..Default::default() },
                },
            )]),
            chain_ids: vec![chain_id],
            data: Some(SuperRootResponseData {
                verified_required_l1: BlockId { number: required_l1, ..Default::default() },
                super_v1,
                super_root,
            }),
        }
    }

    /// Marks a response untrusted: the supernode has not re-verified its
    /// answer (`current_l1` below `verified_required_l1`, e.g. mid-rewind).
    fn untrusted(mut response: SuperRootAtTimestampResponse) -> SuperRootAtTimestampResponse {
        response.current_l1.number =
            response.data.as_ref().unwrap().verified_required_l1.number.saturating_sub(1);
        response
    }

    /// Sets `current_l1` equal to `verified_required_l1`. The API may still
    /// report incomplete data at that block, so the response is untrusted.
    fn at_required_l1(mut response: SuperRootAtTimestampResponse) -> SuperRootAtTimestampResponse {
        response.current_l1.number = response.data.as_ref().unwrap().verified_required_l1.number;
        response
    }

    fn root_of(response: &SuperRootAtTimestampResponse) -> B256 {
        response.data.as_ref().unwrap().super_root
    }

    fn game_for(
        start: &SuperRootAtTimestampResponse,
        end: &SuperRootAtTimestampResponse,
        l1_head_number: u64,
    ) -> GameProofInputs {
        GameProofInputs {
            l1_head: B256::repeat_byte(0x11),
            l1_head_number,
            starting_root: root_of(start),
            starting_ts: start.data.as_ref().unwrap().super_v1.timestamp,
            root_claim: root_of(end),
            claim_ts: end.data.as_ref().unwrap().super_v1.timestamp,
            prestate: B256::repeat_byte(0x22),
            prover: Address::repeat_byte(0x33),
        }
    }

    fn attempt_identity(game: GameProofInputs) -> AttemptIdentity {
        AttemptIdentity {
            game,
            provider: ProviderIdentity::Mock,
            chunks: (0..2)
                .map(|index| ChunkIdentity {
                    index,
                    agreed_ts: u64::from(index) + 100,
                    claimed_ts: u64::from(index) + 101,
                    range_input_digest: B256::repeat_byte(index + 0x44),
                    consolidation_input_digest: B256::repeat_byte(index + 0x46),
                })
                .collect(),
        }
    }

    fn chunk_result(index: usize) -> ChunkResult {
        let inputs = valid_aggregation_inputs();
        ChunkResult {
            index,
            spans: vec![SpanResult {
                range_outputs: vec![inputs.range_outputs[index].clone()],
                consolidation_outputs: inputs.consolidation_outputs[index].clone(),
                proofs: None,
            }],
        }
    }

    /// Records each span it checks and proves, and fails a step where its script fails.
    struct ScriptedSpanProver<C, P> {
        calls: Mutex<Vec<(&'static str, u64, u64)>>,
        check: C,
        prove: P,
    }

    impl<C, P> ScriptedSpanProver<C, P>
    where
        C: Fn(ChunkSpan) -> Result<()> + Sync,
        P: Fn(ChunkSpan, &ChunkProgress) -> Result<()> + Sync,
    {
        fn new(check: C, prove: P) -> Self {
            Self { calls: Mutex::default(), check, prove }
        }

        fn calls(&self) -> Vec<(&'static str, u64, u64)> {
            self.calls.lock().clone()
        }
    }

    impl<C, P> SpanProver for ScriptedSpanProver<C, P>
    where
        C: Fn(ChunkSpan) -> Result<()> + Sync,
        P: Fn(ChunkSpan, &ChunkProgress) -> Result<()> + Sync,
    {
        type Checked = ChunkSpan;

        fn check_leaf(
            &self,
            span: ChunkSpan,
            _synthesized: Option<SynthesizedExecution>,
            _range_proved: bool,
        ) -> BoxFuture<'_, Result<ChunkSpan>> {
            self.calls.lock().push(("check", span.agreed, span.claimed));
            let outcome = (self.check)(span).map(|()| span);
            async move { outcome }.boxed()
        }

        fn prove_leaf<'s>(
            &'s self,
            span: ChunkSpan,
            node: &'s ChunkProgress,
        ) -> BoxFuture<'s, Result<SpanResult>> {
            self.calls.lock().push(("prove", span.agreed, span.claimed));
            let outcome = (self.prove)(span, node).map(|()| span_result(span));
            async move { outcome }.boxed()
        }
    }

    const fn checks(_: ChunkSpan) -> Result<()> {
        Ok(())
    }

    const fn proves(_: ChunkSpan, _: &ChunkProgress) -> Result<()> {
        Ok(())
    }

    fn span_result(span: ChunkSpan) -> SpanResult {
        let inputs = valid_aggregation_inputs();
        let timestamps = TimestampSpan::new(span.agreed + 1, span.claimed).unwrap();
        let mut range_outputs = inputs.range_outputs[0].clone();
        range_outputs.span = timestamps;
        let mut consolidation_outputs = inputs.consolidation_outputs[0].clone();
        consolidation_outputs.span = timestamps;
        SpanResult { range_outputs: vec![range_outputs], consolidation_outputs, proofs: None }
    }

    /// The `(agreed, claimed)` pairs of a result's spans, in order.
    fn result_spans(result: &ChunkResult) -> Vec<(u64, u64)> {
        result
            .spans
            .iter()
            .map(|span| {
                let timestamps = span.consolidation_outputs.span;
                (timestamps.start - 1, timestamps.end)
            })
            .collect()
    }

    fn stdin_too_large() -> anyhow::Error {
        StdinTooLarge { kind: "consolidation", bytes: 2, limit: 1 }.into()
    }

    fn unexecutable() -> anyhow::Error {
        ProofWaitError::Terminal {
            proof_id: B256::ZERO,
            state: ProofTerminalState::Unexecutable,
            fulfillment_status: 0,
            execution_status: 0,
        }
        .into()
    }

    const SPAN: ChunkSpan = ChunkSpan { agreed: 100, claimed: 104 };

    /// Pins halving at each stdin refusal, down to a single timestamp, which is unprovable.
    #[tokio::test]
    async fn oversized_stdin_bisects_then_single_timestamp_is_unprovable() {
        let prover = ScriptedSpanProver::new(
            |span| if span.agreed == 100 { Err(stdin_too_large()) } else { Ok(()) },
            proves,
        );
        let node = ChunkProgress::default();

        let err = prove_span(&prover, 0, SPAN, None, &node).await.err().unwrap();

        assert!(is_unprovable(&err), "{err:#}");
        assert_eq!(prover.calls(), [("check", 100, 104), ("check", 100, 102), ("check", 100, 101)]);
        let halves = node.split.get().unwrap();
        let quarters = halves[0].split.get().unwrap();
        assert!(quarters[0].split.get().is_none());
    }

    /// Pins a span over its estimate split before either of its requests is submitted.
    #[tokio::test]
    async fn over_budget_estimate_bisects_before_any_range_request() {
        let prover = ScriptedSpanProver::new(
            |span| {
                if span != SPAN {
                    return Ok(());
                }
                Err(EstimateOverBudget {
                    span: TimestampSpan::new(101, 104).unwrap(),
                    estimate: 2,
                    budget: 1,
                    batch_proofs: 0,
                    receipts_path_blocks: 0,
                }
                .into())
            },
            proves,
        );

        let result = prove_span(&prover, 0, SPAN, None, &ChunkProgress::default()).await.unwrap();

        assert_eq!(result_spans(&result), [(100, 102), (102, 104)]);
        assert_eq!(
            prover.calls(),
            [
                ("check", 100, 104),
                ("check", 100, 102),
                ("prove", 100, 102),
                ("check", 102, 104),
                ("prove", 102, 104)
            ]
        );
    }

    /// Pins a retry that proves only the half that failed, without checking the parent again.
    #[tokio::test]
    async fn bisected_retry_reuses_halves_and_completed_leaves() {
        let node = ChunkProgress::default();
        let failing = ScriptedSpanProver::new(
            |span| if span == SPAN { Err(stdin_too_large()) } else { Ok(()) },
            |span, _| if span.agreed == 102 { Err(anyhow!("transient")) } else { Ok(()) },
        );
        let err = prove_span(&failing, 0, SPAN, None, &node).await.err().unwrap();
        assert!(err.to_string().contains("transient"), "{err:#}");

        let retry = ScriptedSpanProver::new(checks, proves);
        let result = prove_span(&retry, 0, SPAN, None, &node).await.unwrap();

        assert_eq!(retry.calls(), [("check", 102, 104), ("prove", 102, 104)]);
        assert_eq!(result_spans(&result), [(100, 102), (102, 104)]);
    }

    /// Pins an unexecutable span split, the superseded slot ignored by preflight and metrics, and
    /// an unexecutable single timestamp kept terminal until a retry signal.
    #[tokio::test]
    async fn unexecutable_span_bisects_then_single_timestamp_is_sticky() {
        let cache = InMemoryProofProgress::default();
        let game_address = Address::repeat_byte(0x49);
        let progress = cache.load_or_create(game_address, game_identity());
        let prover = ScriptedSpanProver::new(checks, |span, node| {
            if span.agreed != 100 {
                return Ok(());
            }
            *node.consolidation_request.lock() =
                RequestState::Terminal(ProofTerminalState::Unexecutable);
            Err(unexecutable())
        });
        let span = ChunkSpan { agreed: 100, claimed: 102 };

        let err = prove_span(&prover, 0, span, None, &progress.chunks[0]).await.err().unwrap();

        assert!(err.downcast_ref::<ProofWaitError>().is_some(), "{err:#}");
        assert!(!is_unprovable(&err));
        assert_eq!(
            prover.calls(),
            [("check", 100, 102), ("prove", 100, 102), ("check", 100, 101), ("prove", 100, 101)]
        );
        let halves = progress.chunks[0].split.get().unwrap();
        assert!(halves[0].split.get().is_none());
        let err = progress.check_terminal_requests().unwrap_err();
        assert!(err.to_string().contains("chunk 0 consolidation"), "{err}");
        assert_eq!(cache.request_counts().get(&("consolidation", "terminal")), Some(&1));
        assert_eq!(cache.retry_terminal_requests(game_address), 1);
        progress.check_terminal_requests().unwrap();
    }

    /// Pins a batch failure, even an unexecutable one, failing the span without splitting it.
    #[tokio::test]
    async fn batch_failure_does_not_bisect_the_span() {
        let prover = ScriptedSpanProver::new(checks, |_, _| Err(batch_failure(&unexecutable())));
        let node = ChunkProgress::default();

        let err = prove_span(&prover, 0, SPAN, None, &node).await.err().unwrap();

        assert!(err.to_string().contains("Unexecutable"), "{err:#}");
        assert_eq!(prover.calls(), [("check", 100, 104), ("prove", 100, 104)]);
        assert!(node.split.get().is_none());
    }

    /// Pins a batch failure that keeps an unprovable batch's marker, and only that.
    #[test]
    fn batch_failure_keeps_the_unprovable_marker() {
        let unprovable = anyhow::Error::new(GameUnprovable("log batch".into())).context("failed");
        assert!(is_unprovable(&batch_failure(&unprovable)));
        let unexecutable = batch_failure(&unexecutable());
        assert!(!is_unprovable(&unexecutable));
        assert!(!exceeds_limits(&unexecutable));
    }

    /// Records each chain list it proves a range over, and returns its script's outcome.
    struct ScriptedRangeProver<P> {
        calls: Mutex<Vec<Vec<U256>>>,
        prove: P,
    }

    impl<P> ScriptedRangeProver<P>
    where
        P: Fn(&[U256], &RangeProgress) -> Result<RangeResult> + Sync,
    {
        fn new(prove: P) -> Self {
            Self { calls: Mutex::default(), prove }
        }

        fn calls(&self) -> Vec<Vec<U256>> {
            self.calls.lock().clone()
        }
    }

    impl<P> RangeProver for ScriptedRangeProver<P>
    where
        P: Fn(&[U256], &RangeProgress) -> Result<RangeResult> + Sync,
    {
        fn prove_range_leaf<'s>(
            &'s self,
            chains: &'s [U256],
            _checked: Option<CheckedRange>,
            node: &'s RangeProgress,
        ) -> BoxFuture<'s, Result<RangeResult>> {
            self.calls.lock().push(chains.to_vec());
            let outcome = (self.prove)(chains, node);
            async move { outcome }.boxed()
        }
    }

    fn chain_ids(ids: &[u64]) -> Vec<U256> {
        ids.iter().copied().map(U256::from).collect()
    }

    /// The fixture's range output at `position` (timestamp 100 or 101), over only `chains`.
    fn fixture_range(position: usize, chains: &[U256]) -> RangeResult {
        let mut outputs = valid_aggregation_inputs().range_outputs[position].clone();
        outputs
            .transitions
            .retain(|transition| chains.contains(&transition.optimistic_block.chain_id));
        RangeResult { outputs, proof: None }
    }

    fn over_one_chain(chains: &[U256]) -> anyhow::Error {
        RangeOverChainLimit { chains: chains.len(), limit: 1 }.into()
    }

    fn witness_too_large() -> anyhow::Error {
        anyhow::Error::new(WitnessTooLarge { bound: 2, limit: 1 })
            .context("range witness collection failed")
    }

    /// Pins halving by chain at each refusal of a single timestamp, down to requests that fit.
    #[tokio::test]
    async fn single_timestamp_range_splits_by_chain_until_each_request_fits() {
        let chains = chain_ids(&[10, 20, 30]);
        let refusals: [fn(&[U256]) -> anyhow::Error; 3] =
            [over_one_chain, |_| stdin_too_large(), |_| witness_too_large()];
        for refuse in refusals {
            let prover = ScriptedRangeProver::new(|chains, _| {
                if chains.len() > 1 { Err(refuse(chains)) } else { Ok(fixture_range(0, &[])) }
            });
            let node = RangeProgress::default();
            let span = ChunkSpan { agreed: 100, claimed: 101 };

            let ranges = prove_range(&prover, span, &chains, None, &node).await.unwrap();

            assert_eq!(ranges.len(), 3);
            assert_eq!(
                prover.calls(),
                [
                    chain_ids(&[10, 20, 30]),
                    chain_ids(&[10]),
                    chain_ids(&[20, 30]),
                    chain_ids(&[20]),
                    chain_ids(&[30])
                ]
            );
            let halves = node.split.get().unwrap();
            assert!(halves[0].split.get().is_none());
            assert!(halves[1].split.get().is_some());
        }
    }

    /// Pins chain-split range outputs, in proving order, passing the aggregation's coverage check.
    #[tokio::test]
    async fn chain_split_range_outputs_pass_the_aggregation_check() {
        let chains = chain_ids(&[10, 20]);
        let split = ScriptedRangeProver::new(|chains, _| {
            if chains.len() > 1 { Err(stdin_too_large()) } else { Ok(fixture_range(0, chains)) }
        });
        let whole = ScriptedRangeProver::new(|chains, _| Ok(fixture_range(1, chains)));

        let mut ranges = prove_range(
            &split,
            ChunkSpan { agreed: 99, claimed: 100 },
            &chains,
            None,
            &RangeProgress::default(),
        )
        .await
        .unwrap();
        ranges.extend(
            prove_range(
                &whole,
                ChunkSpan { agreed: 100, claimed: 101 },
                &chains,
                None,
                &RangeProgress::default(),
            )
            .await
            .unwrap(),
        );

        let inputs = SuperAggregationInputs {
            range_outputs: ranges.into_iter().map(|range| range.outputs).collect(),
            ..valid_aggregation_inputs()
        };
        assert_eq!(inputs.range_outputs.len(), 3);
        inputs.validate().unwrap();
    }

    /// Pins an unexecutable single-timestamp range split by chain, its superseded slot ignored.
    #[tokio::test]
    async fn unexecutable_range_splits_by_chain_and_superseded_slot_is_ignored() {
        let cache = InMemoryProofProgress::default();
        let progress = cache.load_or_create(Address::repeat_byte(0x4a), game_identity());
        let prover = ScriptedRangeProver::new(|chains, node| {
            if chains.len() == 1 {
                return Ok(fixture_range(0, chains));
            }
            *node.request.lock() = RequestState::Terminal(ProofTerminalState::Unexecutable);
            Err(unexecutable())
        });
        let span = ChunkSpan { agreed: 99, claimed: 100 };

        let ranges =
            prove_range(&prover, span, &chain_ids(&[10, 20]), None, &progress.chunks[0].range)
                .await
                .unwrap();

        assert_eq!(ranges.len(), 2);
        progress.check_terminal_requests().unwrap();
        assert_eq!(cache.request_counts().get(&("range", "terminal")), None);
    }

    /// Pins an unexecutable one-chain half kept terminal until a retry signal, so that preflight
    /// rejects the next attempt instead of resubmitting it.
    #[tokio::test]
    async fn unexecutable_chain_half_is_sticky() {
        let cache = InMemoryProofProgress::default();
        let game_address = Address::repeat_byte(0x4b);
        let progress = cache.load_or_create(game_address, game_identity());
        let prover = ScriptedRangeProver::new(|chains, node| {
            if chains == chain_ids(&[10]) {
                return Ok(fixture_range(0, chains));
            }
            *node.request.lock() = RequestState::Terminal(ProofTerminalState::Unexecutable);
            Err(unexecutable())
        });
        let span = ChunkSpan { agreed: 99, claimed: 100 };

        let err =
            prove_range(&prover, span, &chain_ids(&[10, 20]), None, &progress.chunks[0].range)
                .await
                .err()
                .unwrap();

        assert!(err.downcast_ref::<ProofWaitError>().is_some(), "{err:#}");
        assert!(!is_unprovable(&err));
        assert_eq!(prover.calls(), [chain_ids(&[10, 20]), chain_ids(&[10]), chain_ids(&[20])]);
        let err = progress.check_terminal_requests().unwrap_err();
        assert!(err.to_string().contains("chunk 0 range"), "{err}");
        assert_eq!(cache.request_counts().get(&("range", "terminal")), Some(&1));
        assert_eq!(cache.retry_terminal_requests(game_address), 1);
        progress.check_terminal_requests().unwrap();
    }

    /// Pins a range of several timestamps failing unsplit, so that its span is bisected instead.
    #[tokio::test]
    async fn multi_timestamp_range_is_not_split_by_chain() {
        let prover = ScriptedRangeProver::new(|_, _| Err(stdin_too_large()));
        let node = RangeProgress::default();

        let err =
            prove_range(&prover, SPAN, &chain_ids(&[10, 20]), None, &node).await.err().unwrap();

        assert!(exceeds_limits(&err), "{err:#}");
        assert!(!is_unprovable(&err));
        assert!(node.split.get().is_none());
        assert_eq!(prover.calls(), [chain_ids(&[10, 20])]);
    }

    /// Pins one chain over a size limit as unprovable, and one the prover cannot execute as
    /// terminal.
    #[tokio::test]
    async fn one_chain_range_over_a_limit_cannot_split() {
        let span = ChunkSpan { agreed: 99, claimed: 100 };
        let chains = chain_ids(&[10]);

        let too_large = ScriptedRangeProver::new(|_, _| Err(stdin_too_large()));
        let err = prove_range(&too_large, span, &chains, None, &RangeProgress::default())
            .await
            .err()
            .unwrap();
        assert!(is_unprovable(&err), "{err:#}");
        assert!(err.to_string().contains("timestamp 100 chains [10]"), "{err:#}");

        let unexecutable = ScriptedRangeProver::new(|_, _| Err(unexecutable()));
        let err = prove_range(&unexecutable, span, &chains, None, &RangeProgress::default())
            .await
            .err()
            .unwrap();
        assert!(!is_unprovable(&err), "{err:#}");
        assert!(err.downcast_ref::<ProofWaitError>().is_some(), "{err:#}");
    }

    /// Pins a retry that proves only the failed chain half, reusing the split and the proved half.
    #[tokio::test]
    async fn chain_split_retry_reuses_halves() {
        let chains = chain_ids(&[10, 20]);
        let span = ChunkSpan { agreed: 99, claimed: 100 };
        let node = RangeProgress::default();
        let failing = ScriptedRangeProver::new(|chains, _| match chains {
            [_, _, ..] => Err(over_one_chain(chains)),
            [chain] if *chain == U256::from(20) => Err(anyhow!("transient")),
            _ => Ok(fixture_range(0, chains)),
        });
        let err = prove_range(&failing, span, &chains, None, &node).await.err().unwrap();
        assert!(err.to_string().contains("transient"), "{err:#}");

        let retry = ScriptedRangeProver::new(|chains, _| Ok(fixture_range(0, chains)));
        let ranges = prove_range(&retry, span, &chains, None, &node).await.unwrap();

        assert_eq!(ranges.len(), 2);
        assert_eq!(retry.calls(), [chain_ids(&[20])]);
    }

    /// Range inputs of timestamp 100 over chains 10, 20, and 30.
    fn three_chain_range_inputs() -> SuperRangeInputs {
        let chains = [10u8, 20, 30];
        let super_v1 = SuperV1 {
            timestamp: 99,
            chains: chains
                .iter()
                .map(|&id| ChainIdAndOutput {
                    chain_id: ChainId(U256::from(id)),
                    output: B256::repeat_byte(id),
                })
                .collect(),
        };
        SuperRangeInputs {
            span: TimestampSpan::new(100, 100).unwrap(),
            l1_head: B256::repeat_byte(0x11),
            chain_ids: chains.iter().map(|&id| U256::from(id)).collect(),
            previous_super_root_proofs: vec![proof_from_super_v1(&super_v1).unwrap()],
            claimed_transitions: chains
                .iter()
                .map(|&id| SuperRangeTransition {
                    timestamp: 100,
                    optimistic_block: SuperOptimisticBlock {
                        chain_id: U256::from(id),
                        block_hash: B256::repeat_byte(id + 1),
                        output_root: B256::repeat_byte(id + 2),
                    },
                })
                .collect(),
        }
    }

    /// Pins the inputs of a run of chains: the run's transitions, the rest kept.
    #[test]
    fn range_inputs_for_chains_keeps_only_the_run() {
        let inputs = three_chain_range_inputs();
        inputs.validate().unwrap();
        let all = range_inputs_for_chains(&inputs, &inputs.chain_ids).unwrap();
        assert!(matches!(all, Cow::Borrowed(_)));

        let middle = range_inputs_for_chains(&inputs, &chain_ids(&[20])).unwrap();

        let expected = SuperRangeInputs {
            chain_ids: chain_ids(&[20]),
            claimed_transitions: vec![inputs.claimed_transitions[1]],
            ..inputs.clone()
        };
        assert_eq!(*middle, expected);
        let err = range_inputs_for_chains(&inputs, &chain_ids(&[40])).unwrap_err();
        assert!(
            err.chain().any(|cause| matches!(
                cause.downcast_ref::<SuperRootError>(),
                Some(SuperRootError::RangeChainNotInPreviousSuperRoot { .. })
            )),
            "{err:#}"
        );
    }

    fn fulfilled_proof() -> SP1ProofWithPublicValues {
        SP1ProofWithPublicValues {
            proof: SP1Proof::Core(Vec::new()),
            public_values: SP1PublicValues::new(),
            sp1_version: String::new(),
            tee_proof: None,
        }
    }

    #[test]
    fn fulfilled_aggregation_is_reverified_before_reuse() {
        let start = response_at(100, 0x01, 5);
        let end = response_at(101, 0x02, 5);
        let game = game_for(&start, &end, 10);
        let expected = expected_aggregation_public_values(&game);
        let proof = SP1ProofWithPublicValues {
            proof: SP1Proof::Plonk(Default::default()),
            public_values: SP1PublicValues::from(&expected),
            sp1_version: String::new(),
            tee_proof: None,
        };
        let proof_bytes = proof.bytes();
        let state = Mutex::new(RequestState::Fulfilled(Arc::new(proof)));
        let verified = AtomicBool::new(false);

        let reused = reuse_fulfilled_aggregation(&state, &game, |_| {
            verified.store(true, Ordering::SeqCst);
            Ok(())
        })
        .unwrap()
        .unwrap();

        assert!(verified.load(Ordering::SeqCst));
        assert_eq!(reused, proof_bytes);

        let mut changed_game = game;
        changed_game.root_claim = B256::repeat_byte(0x03);
        let err = reuse_fulfilled_aggregation(&state, &changed_game, |_| Ok(())).unwrap_err();
        assert!(err.to_string().contains("public values do not match"));
    }

    #[test]
    fn terminal_attempt_retries_only_after_identity_change_or_reset() {
        let start = response_at(100, 0x01, 5);
        let middle = response_at(101, 0x02, 5);
        let end = response_at(102, 0x03, 5);
        let game = game_for(&start, &end, 10);
        let responses = vec![start.clone(), middle, end.clone()];
        let provider = ProofProvider::Mock(crate::prover::MockProofProvider);
        let cache = InMemoryProofProgress::default();
        let request = ProveGameRequest {
            game_address: Address::repeat_byte(0x45),
            game: &game,
            responses: &responses,
            split: RangeSplitCount::one(),
            max_concurrent: NonZeroUsize::MIN,
            proof_progress: &cache,
            l2: &NoL2,
            log: &log_settings(),
        };
        let (_, progress) = plan_game_attempt(&provider, None, &request).unwrap();
        *progress.chunks[0].range.request.lock() =
            RequestState::Terminal(ProofTerminalState::Unexecutable);
        assert!(plan_game_attempt(&provider, None, &request).is_err());

        let changed_responses = vec![start, response_at(101, 0x04, 5), end];
        let request = ProveGameRequest { responses: &changed_responses, ..request };
        let (_, progress) = plan_game_attempt(&provider, None, &request).unwrap();
        *progress.chunks[0].range.request.lock() =
            RequestState::Terminal(ProofTerminalState::ValidationFailed);
        assert!(plan_game_attempt(&provider, None, &request).is_err());

        assert_eq!(cache.retry_terminal_requests(request.game_address), 1);
        let (_, progress) = plan_game_attempt(&provider, None, &request).unwrap();
        *progress.chunks[0].range.request.lock() =
            RequestState::Terminal(ProofTerminalState::Unexecutable);
        assert!(plan_game_attempt(&provider, None, &request).is_err());
    }

    #[test]
    fn terminal_preflight_checks_later_children_and_aggregation() {
        let responses =
            vec![response_at(100, 1, 5), response_at(101, 2, 5), response_at(102, 3, 5)];
        let game = game_for(&responses[0], &responses[2], 10);
        let provider = ProofProvider::Mock(crate::prover::MockProofProvider);
        for (slot, state) in [
            (2, ProofTerminalState::Unexecutable),
            (3, ProofTerminalState::ValidationFailed),
            (4, ProofTerminalState::Unexecutable),
        ] {
            let cache = InMemoryProofProgress::default();
            let request = ProveGameRequest {
                game_address: Address::repeat_byte(0x45),
                game: &game,
                responses: &responses,
                split: RangeSplitCount::new(2).unwrap(),
                max_concurrent: NonZeroUsize::MIN,
                proof_progress: &cache,
                l2: &NoL2,
                log: &log_settings(),
            };
            let (_, progress) = plan_game_attempt(&provider, None, &request).unwrap();
            let mut visited = 0;
            progress.visit_requests(|_, _, request| {
                if visited == slot {
                    *request.lock() = RequestState::Terminal(state);
                }
                visited += 1;
            });
            let error = plan_game_attempt(&provider, None, &request)
                .err()
                .expect("terminal attempts must not return executable chunk plans");
            assert!(!is_unprovable(&error), "{error}");
        }
    }

    #[tokio::test]
    async fn terminal_reset_preserves_reusable_work() {
        let start = response_at(100, 1, 5);
        let end = response_at(102, 3, 5);
        let game = game_for(&start, &end, 10);
        let address = Address::repeat_byte(0x45);
        let cache = InMemoryProofProgress::default();
        let identity = attempt_identity(game);
        let progress = cache.load_or_create(address, identity.clone());
        run_chunk_with_progress(&progress.chunks[0], async { Ok(chunk_result(0)) }).await.unwrap();
        let mut proof = fulfilled_proof();
        proof.public_values = SP1PublicValues::from(&[0x42]);
        let proof = Arc::new(proof);
        *progress.chunks[0].range.request.lock() = RequestState::Fulfilled(proof.clone());
        *progress.chunks[0].consolidation_request.lock() = RequestState::Fulfilled(proof);
        let pending_id = B256::repeat_byte(0x46);
        *progress.chunks[1].range.request.lock() = RequestState::Submitted(pending_id);
        *progress.chunks[1].consolidation_request.lock() =
            RequestState::Terminal(ProofTerminalState::Unexecutable);
        *progress.aggregation_request.lock() =
            RequestState::Terminal(ProofTerminalState::ValidationFailed);

        assert_eq!(cache.retry_terminal_requests(address), 2);
        let progress = cache.load_or_create(address, identity);
        run_chunk_with_progress(&progress.chunks[0], async { panic!("completed chunk was lost") })
            .await
            .unwrap();
        let reused = complete_request(
            &progress.chunks[0].range.request,
            async || panic!("fulfilled request was resubmitted"),
            async |_| panic!("fulfilled request was polled"),
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(reused.public_values.as_slice(), &[0x42]);
        complete_request(
            &progress.chunks[1].range.request,
            async || panic!("pending request was resubmitted"),
            async |id| {
                assert_eq!(id, pending_id);
                Ok(fulfilled_proof())
            },
            |_| Ok(()),
        )
        .await
        .unwrap();
        let submissions = AtomicUsize::new(0);
        for slot in [&progress.chunks[1].consolidation_request, &progress.aggregation_request] {
            complete_request(
                slot,
                async || {
                    submissions.fetch_add(1, Ordering::Relaxed);
                    Ok(B256::repeat_byte(0x47))
                },
                async |_| Ok(fulfilled_proof()),
                |_| Ok(()),
            )
            .await
            .unwrap();
        }
        assert_eq!(submissions.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn terminal_reset_preserves_fulfilled_aggregation() {
        let start = response_at(100, 1, 5);
        let end = response_at(102, 3, 5);
        let game = game_for(&start, &end, 10);
        let address = Address::repeat_byte(0x48);
        let cache = InMemoryProofProgress::default();
        let identity = attempt_identity(game.clone());
        let progress = cache.load_or_create(address, identity.clone());
        let expected = expected_aggregation_public_values(&game);
        let proof = SP1ProofWithPublicValues {
            proof: SP1Proof::Plonk(Default::default()),
            public_values: SP1PublicValues::from(&expected),
            ..fulfilled_proof()
        };
        let bytes = proof.bytes();
        *progress.aggregation_request.lock() = RequestState::Fulfilled(Arc::new(proof));
        assert_eq!(cache.retry_terminal_requests(address), 0);
        let progress = cache.load_or_create(address, identity);
        assert_eq!(
            reuse_fulfilled_aggregation(&progress.aggregation_request, &game, |_| Ok(())).unwrap(),
            Some(bytes),
        );
    }

    #[test]
    fn sp1_vkey_change_replaces_progress() {
        let start = response_at(100, 0x01, 5);
        let end = response_at(101, 0x02, 5);
        let game = game_for(&start, &end, 10);
        let game_address = Address::repeat_byte(0x46);
        let cache = InMemoryProofProgress::default();
        let mut identity = attempt_identity(game);
        identity.provider = ProviderIdentity::Sp1 {
            range_vkey: B256::repeat_byte(0x10),
            aggregation_vkey: B256::repeat_byte(0x11),
            log_vkey: [0x12; 8],
        };
        let first = cache.load_or_create(game_address, identity.clone());

        identity.provider = ProviderIdentity::Sp1 {
            range_vkey: B256::repeat_byte(0x12),
            aggregation_vkey: B256::repeat_byte(0x11),
            log_vkey: [0x12; 8],
        };
        let changed = cache.load_or_create(game_address, identity);

        assert!(!Arc::ptr_eq(&first, &changed));
    }

    #[test]
    fn request_summary_reports_abandoned_work() {
        let start = response_at(100, 0x01, 5);
        let end = response_at(101, 0x02, 5);
        let progress = GameProgress::new(attempt_identity(game_for(&start, &end, 10)));
        let first_id = B256::repeat_byte(0x13);
        let second_id = B256::repeat_byte(0x14);
        *progress.chunks[0].range.request.lock() = RequestState::Submitted(first_id);
        *progress.chunks[0].consolidation_request.lock() = RequestState::Submitting;
        *progress.chunks[1].range.request.lock() =
            RequestState::Fulfilled(Arc::new(fulfilled_proof()));
        *progress.chunks[1].consolidation_request.lock() = RequestState::Submitted(second_id);
        *progress.aggregation_request.lock() = RequestState::Fulfilled(Arc::new(fulfilled_proof()));

        assert_eq!(
            progress.request_summary(),
            RequestSummary {
                submitted_ids: vec![first_id, second_id],
                submitting: 1,
                fulfilled: 2,
            }
        );
    }

    #[tokio::test]
    async fn retry_reuses_completed_chunks_and_changed_identity_invalidates_them() {
        let start = response_at(100, 0x01, 5);
        let end = response_at(101, 0x02, 5);
        let game = game_for(&start, &end, 10);
        let address = Address::repeat_byte(0x46);
        let cache = InMemoryProofProgress::default();
        let generations = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let first_progress = cache.load_or_create(address, attempt_identity(game.clone()));
        let first_done = Arc::new(tokio::sync::Notify::new());
        let first_attempt = (0..2)
            .map(|index| {
                let generations = Arc::clone(&generations);
                let first_done = Arc::clone(&first_done);
                (index, async move {
                    if index == 1 {
                        first_done.notified().await;
                        generations[index].fetch_add(1, Ordering::SeqCst);
                        Err(anyhow!("chunk B failed"))
                    } else {
                        generations[index].fetch_add(1, Ordering::SeqCst);
                        let result = chunk_result(index);
                        first_done.notify_one();
                        Ok(result)
                    }
                })
            })
            .collect();

        let first =
            run_chunk_attempts_with_progress(first_attempt, Arc::clone(&first_progress), 2).await;
        assert_eq!(first.err().unwrap().to_string(), "chunk B failed");
        assert_eq!(generations[0].load(Ordering::SeqCst), 1);
        assert_eq!(generations[1].load(Ordering::SeqCst), 1);

        let retry = (0..2)
            .map(|index| {
                let generations = Arc::clone(&generations);
                (index, async move {
                    generations[index].fetch_add(1, Ordering::SeqCst);
                    Ok(chunk_result(index))
                })
            })
            .collect();
        run_chunk_attempts_with_progress(retry, Arc::clone(&first_progress), 2).await.unwrap();
        assert_eq!(generations[0].load(Ordering::SeqCst), 1);
        assert_eq!(generations[1].load(Ordering::SeqCst), 2);

        let mut changed = game;
        changed.root_claim = B256::repeat_byte(0x47);
        let changed_progress = cache.load_or_create(address, attempt_identity(changed));
        let changed_attempt = (0..2)
            .map(|index| {
                let generations = Arc::clone(&generations);
                (index, async move {
                    generations[index].fetch_add(1, Ordering::SeqCst);
                    Ok(chunk_result(index))
                })
            })
            .collect();
        run_chunk_attempts_with_progress(changed_attempt, changed_progress, 2).await.unwrap();
        assert_eq!(generations[0].load(Ordering::SeqCst), 2);
        assert_eq!(generations[1].load(Ordering::SeqCst), 3);
    }

    #[test]
    fn changed_identity_replaces_submitted_request_for_liveness() {
        let start = response_at(100, 0x01, 5);
        let end = response_at(101, 0x02, 5);
        let game = game_for(&start, &end, 10);
        let address = Address::repeat_byte(0x48);
        let cache = InMemoryProofProgress::default();
        let progress = cache.load_or_create(address, attempt_identity(game.clone()));
        *progress.chunks[0].range.request.lock() = RequestState::Submitted(B256::repeat_byte(0x49));

        let mut changed = game;
        changed.root_claim = B256::repeat_byte(0x4a);
        let replacement = cache.load_or_create(address, attempt_identity(changed));

        assert!(!Arc::ptr_eq(&progress, &replacement));
        assert!(matches!(*replacement.chunks[0].range.request.lock(), RequestState::Missing));
    }

    #[tokio::test]
    async fn submitted_request_id_is_polled_without_resubmission() {
        let state = Mutex::new(RequestState::Missing);
        let submissions = AtomicUsize::new(0);
        let polls = AtomicUsize::new(0);
        let proof_id = B256::repeat_byte(0x4b);

        let first = complete_request(
            &state,
            async || {
                submissions.fetch_add(1, Ordering::SeqCst);
                Ok(proof_id)
            },
            async |observed| {
                assert_eq!(observed, proof_id);
                polls.fetch_add(1, Ordering::SeqCst);
                Err(ProofWaitError::Uncertain(anyhow!("temporary polling failure")))
            },
            |_| Ok(()),
        )
        .await;
        assert!(first.is_err());

        let proof = complete_request(
            &state,
            async || {
                submissions.fetch_add(1, Ordering::SeqCst);
                Ok(B256::repeat_byte(0xff))
            },
            async |observed| {
                assert_eq!(observed, proof_id);
                polls.fetch_add(1, Ordering::SeqCst);
                Ok(fulfilled_proof())
            },
            |_| Ok(()),
        )
        .await
        .unwrap();
        let cached = complete_request(
            &state,
            async || {
                submissions.fetch_add(1, Ordering::SeqCst);
                Ok(B256::repeat_byte(0xfe))
            },
            async |_| {
                polls.fetch_add(1, Ordering::SeqCst);
                Ok(fulfilled_proof())
            },
            |_| Ok(()),
        )
        .await
        .unwrap();

        assert!(Arc::ptr_eq(&proof, &cached));

        assert!(proof.public_values.as_slice().is_empty());
        assert_eq!(submissions.load(Ordering::SeqCst), 1);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn settled_terminal_request_can_be_replaced() {
        let proof_id = B256::repeat_byte(0x4c);
        let replacement_id = B256::repeat_byte(0x4d);
        let state = Mutex::new(RequestState::Submitted(proof_id));
        let submissions = AtomicUsize::new(0);

        let first = complete_request(
            &state,
            async || panic!("submitted request must not be replaced yet"),
            async |observed| {
                Err(ProofWaitError::Terminal {
                    proof_id: observed,
                    state: ProofTerminalState::Cancelled,
                    fulfillment_status: 0,
                    execution_status: 0,
                })
            },
            |_| Ok(()),
        )
        .await;
        assert!(first.is_err());
        assert!(matches!(*state.lock(), RequestState::Missing));

        complete_request(
            &state,
            async || {
                submissions.fetch_add(1, Ordering::SeqCst);
                Ok(replacement_id)
            },
            async |observed| {
                assert_eq!(observed, replacement_id);
                Ok(fulfilled_proof())
            },
            |_| Ok(()),
        )
        .await
        .unwrap();

        assert_eq!(submissions.load(Ordering::SeqCst), 1);
    }

    /// Pins that a local prover failure returns the slot to `Missing` and submits it again.
    #[tokio::test]
    async fn prover_failed_terminal_resubmits() {
        let proof_id = B256::repeat_byte(0x4a);
        let replacement_id = B256::repeat_byte(0x4b);
        let state = Mutex::new(RequestState::Missing);
        let submissions = AtomicUsize::new(0);
        let submit = async || {
            let id = if submissions.fetch_add(1, Ordering::SeqCst) == 0 {
                proof_id
            } else {
                replacement_id
            };
            Ok(id)
        };

        let first = complete_request(
            &state,
            submit,
            async |observed| {
                Err(ProofWaitError::Terminal {
                    proof_id: observed,
                    state: ProofTerminalState::ProverFailed,
                    fulfillment_status: 0,
                    execution_status: 0,
                })
            },
            |_| Ok(()),
        )
        .await;
        assert!(first.is_err());
        assert!(matches!(*state.lock(), RequestState::Missing));

        complete_request(
            &state,
            submit,
            async |observed| {
                assert_eq!(observed, replacement_id);
                Ok(fulfilled_proof())
            },
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(submissions.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn validation_failure_stays_terminal_without_resubmission() {
        let proof_id = B256::repeat_byte(0x4e);
        let state = Mutex::new(RequestState::Missing);

        let first = complete_request(
            &state,
            async || Ok(proof_id),
            async |_| Ok(fulfilled_proof()),
            |_| bail!("invalid proof"),
        )
        .await;
        assert!(first.is_err());
        assert!(matches!(
            *state.lock(),
            RequestState::Terminal(ProofTerminalState::ValidationFailed)
        ));

        let second = complete_request(
            &state,
            async || panic!("terminal request must not be resubmitted"),
            async |_| panic!("terminal request must not be polled"),
            |_| panic!("terminal proof must not be reverified"),
        )
        .await;
        assert!(second.unwrap_err().to_string().contains("terminal state"));
    }

    #[test]
    fn span_roots_reject_endpoint_mismatch() {
        let start = response_at(100, 0x01, 5);
        let end = response_at(103, 0x02, 5);
        let game = game_for(&start, &end, 10);
        let responses = [start.clone(), end.clone()];

        assert!(check_span_roots(&game, &[root_of(&start), root_of(&end)], &responses).is_ok());

        // A diverged starting root from a trusted response is permanently unprovable.
        let err = check_span_roots(&game, &[B256::repeat_byte(0xee), root_of(&end)], &responses)
            .unwrap_err();
        assert!(is_unprovable(&err), "expected GameUnprovable, got: {err}");

        // A diverged claim root from a trusted response is permanently unprovable.
        let err = check_span_roots(&game, &[root_of(&start), B256::repeat_byte(0xee)], &responses)
            .unwrap_err();
        assert!(is_unprovable(&err), "expected GameUnprovable, got: {err}");

        // The same mismatch from an untrusted response is transient.
        let end_root = root_of(&end);
        let untrusted_responses = [untrusted(start), untrusted(end)];
        let err =
            check_span_roots(&game, &[B256::repeat_byte(0xee), end_root], &untrusted_responses)
                .unwrap_err();
        assert!(!is_unprovable(&err), "untrusted mismatch must be transient, got: {err}");
    }

    #[test]
    fn unprovable_guard_triggers_on_required_l1_beyond_head() {
        let start = response_at(100, 0x01, 5);
        let end = response_at(103, 0x02, 42);
        let game = game_for(&start, &end, 41);

        // Trusted violation: permanent.
        let err = check_provable(&game, &end).unwrap_err();
        assert!(is_unprovable(&err), "expected GameUnprovable, got: {err}");

        // Untrusted violation (mid-rewind answer): transient.
        let err = check_provable(&game, &untrusted(end.clone())).unwrap_err();
        assert!(!is_unprovable(&err), "untrusted violation must be transient, got: {err}");

        // Boundary (current_l1 == required L1): that block may still be
        // mid-processing, so the verdict must stay transient.
        let err = check_provable(&game, &at_required_l1(end.clone())).unwrap_err();
        assert!(!is_unprovable(&err), "boundary violation must be transient, got: {err}");

        // At or below the game's L1 head is provable.
        let game = game_for(&start, &end, 42);
        assert!(check_provable(&game, &end).is_ok());
    }

    #[test]
    fn unavailable_data_is_transient_not_unprovable() {
        let err = anyhow::Error::new(SuperRootDataUnavailable(101));
        assert!(!is_unprovable(&err));
    }

    #[test]
    fn aggregation_assembly_validates_and_binds_prover() {
        // The canonical two-chain fixture validates and its public values
        // ABI-encode exactly the tuple ZKDisputeGame.prove() reconstructs:
        // abi.encode(l1Head, startingRootHash, rootClaim, l2SequenceNumber,
        // prover).
        let inputs = valid_aggregation_inputs();
        inputs.validate().unwrap();

        let encoded = inputs.zk_dispute_game_public_values();
        assert_eq!(encoded.len(), 160, "five ABI words");
        assert_eq!(&encoded[0..32], inputs.l1_head.as_slice());
        assert_eq!(&encoded[32..64], inputs.starting_root_hash.as_slice());
        assert_eq!(&encoded[64..96], inputs.root_claim.as_slice());
        assert_eq!(U256::from_be_slice(&encoded[96..128]), U256::from(inputs.l2_sequence_number));
        assert_eq!(&encoded[140..160], inputs.prover.as_slice());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn proof_replay_chunk_span_survives_unordered_execution() {
        let capture = Arc::new(StdMutex::new(TraceCapture::default()));
        let subscriber = CapturingSubscriber(capture.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let work = async {
            let tasks = (0..2usize).map(|index| {
                let agreed_timestamp = 100 + index as u64 * 10;
                let claimed_timestamp = agreed_timestamp + 10;
                with_proof_replay_chunk_span(
                    index,
                    2,
                    agreed_timestamp,
                    claimed_timestamp,
                    async move {
                        tokio::task::yield_now().await;
                        tracing::warn!(index, "nested derivation warning");
                    },
                )
            });
            futures::stream::iter(tasks).buffer_unordered(2).collect::<Vec<_>>().await;
        };
        work.instrument(tracing::info_span!("game", game_address = "0x1234")).await;

        let capture = capture.lock().unwrap();
        assert_eq!(capture.event_spans.len(), 2);
        let outer = capture.spans.values().find(|span| span.name == "game").unwrap();
        assert!(outer.fields.contains("game_address=\"0x1234\""));
        for index in 0..2 {
            let chunk = capture
                .event_spans
                .iter()
                .map(|span_id| &capture.spans[span_id])
                .find(|span| span.fields.contains(&format!("chunk_index={index} ")))
                .unwrap();
            assert_eq!(chunk.name, "proof_replay_chunk");
            assert_eq!(chunk.level, Some(Level::WARN));
            assert_eq!(capture.spans[&chunk.parent.unwrap()].name, "game");
            assert!(chunk.fields.contains("derivation_mode=\"proof_replay\""));
            assert!(chunk.fields.contains("chunk_count=2 "));
            assert!(chunk.fields.contains(&format!("agreed_timestamp={} ", 100 + index * 10)));
            assert!(chunk.fields.contains(&format!("claimed_timestamp={} ", 110 + index * 10)));
            assert!(
                chunk.fields.contains(&format!("guest_span_start_timestamp={} ", 101 + index * 10))
            );
            assert!(
                chunk.fields.contains(&format!("guest_span_end_timestamp={} ", 110 + index * 10))
            );
        }
    }

    #[tokio::test]
    async fn chunk_error_drains_admitted_siblings() {
        let admitted_started = Arc::new(tokio::sync::Notify::new());
        let error_reported = Arc::new(tokio::sync::Notify::new());
        let release_admitted = Arc::new(tokio::sync::Notify::new());
        let admitted_completed = Arc::new(AtomicBool::new(false));
        let queued_started = Arc::new(AtomicBool::new(false));
        let start = response_at(100, 1, 5);
        let end = response_at(102, 3, 5);
        let progress = Arc::new(GameProgress::new(attempt_identity(game_for(&start, &end, 10))));

        let tasks = (0..3).map(|index| {
            let admitted_started = Arc::clone(&admitted_started);
            let error_reported = Arc::clone(&error_reported);
            let release_admitted = Arc::clone(&release_admitted);
            let admitted_completed = Arc::clone(&admitted_completed);
            let queued_started = Arc::clone(&queued_started);
            let progress = Arc::clone(&progress);
            async move {
                match index {
                    0 => {
                        admitted_started.notify_one();
                        release_admitted.notified().await;
                        let result = complete_request(
                            &progress.chunks[0].range.request,
                            async || Ok(B256::repeat_byte(0x49)),
                            async |proof_id| {
                                Err(ProofWaitError::Terminal {
                                    proof_id,
                                    state: ProofTerminalState::Unexecutable,
                                    fulfillment_status: 0,
                                    execution_status: 0,
                                })
                            },
                            |_| Ok(()),
                        )
                        .await;
                        admitted_completed.store(true, Ordering::SeqCst);
                        result.map(|_| index)
                    }
                    1 => {
                        admitted_started.notified().await;
                        error_reported.notify_one();
                        Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
                    }
                    2 => {
                        queued_started.store(true, Ordering::SeqCst);
                        Ok(index)
                    }
                    _ => unreachable!(),
                }
            }
        });

        let controller_error_reported = Arc::clone(&error_reported);
        let controller_release_admitted = Arc::clone(&release_admitted);
        let controller = tokio::spawn(async move {
            controller_error_reported.notified().await;
            tokio::task::yield_now().await;
            controller_release_admitted.notify_one();
        });

        let result = run_chunk_tasks_until_error(tasks, 2).await;
        controller.await.unwrap();

        assert!(result.unwrap_err().downcast_ref::<std::io::Error>().is_some());
        assert!(progress.check_terminal_requests().is_err());
        assert!(
            admitted_completed.load(Ordering::SeqCst),
            "admitted sibling was dropped before completion"
        );
        assert!(!queued_started.load(Ordering::SeqCst), "queued chunk started after sibling error");
    }

    /// A batch prover that records each submit and poll, fails a batch's poll once with a
    /// retryable terminal state when the batch is in `cancel_once`, fails the verification of a
    /// batch in `fail_verify`, the submission of a batch in `too_large` with [`StdinTooLarge`], and
    /// every poll of a batch in `unexecutable` with `Unexecutable`.
    #[derive(Default)]
    struct ScriptedLogProver {
        events: StdMutex<Vec<String>>,
        cancel_once: StdMutex<std::collections::HashSet<B256>>,
        fail_verify: StdMutex<std::collections::HashSet<B256>>,
        too_large: StdMutex<std::collections::HashSet<B256>>,
        unexecutable: StdMutex<std::collections::HashSet<B256>>,
    }

    #[async_trait::async_trait]
    impl LogBatchProver for ScriptedLogProver {
        async fn submit(&self, batch: &LogBatch) -> Result<ProofId> {
            self.events.lock().unwrap().push(format!("submit {}", batch.blocks[0].number));
            if self.too_large.lock().unwrap().contains(&batch.id) {
                return Err(StdinTooLarge { kind: "log", bytes: 2, limit: 1 }.into());
            }
            Ok(batch.id)
        }

        async fn poll(
            &self,
            batch: &LogBatch,
            proof_id: ProofId,
        ) -> Result<SP1ProofWithPublicValues, ProofWaitError> {
            self.events.lock().unwrap().push(format!("poll {}", batch.blocks[0].number));
            if self.cancel_once.lock().unwrap().remove(&batch.id) {
                return Err(ProofWaitError::Terminal {
                    proof_id,
                    state: ProofTerminalState::Cancelled,
                    fulfillment_status: 0,
                    execution_status: 0,
                });
            }
            if self.unexecutable.lock().unwrap().contains(&batch.id) {
                return Err(ProofWaitError::Terminal {
                    proof_id,
                    state: ProofTerminalState::Unexecutable,
                    fulfillment_status: 0,
                    execution_status: 0,
                });
            }
            Ok(SP1ProofWithPublicValues {
                public_values: SP1PublicValues::from(&batch.expected),
                ..fulfilled_proof()
            })
        }

        fn verify(&self, batch: &LogBatch, proof: &SP1ProofWithPublicValues) -> Result<()> {
            ensure!(!self.fail_verify.lock().unwrap().contains(&batch.id), "scripted failure");
            ensure!(
                proof.public_values.as_slice() == batch.expected,
                "{batch} commits other entries"
            );
            Ok(())
        }
    }

    fn log_block(number: u64) -> kona_sp1_super_range_executor::LogBatchBlock {
        kona_sp1_super_range_executor::LogBatchBlock {
            chain_id: 1,
            number,
            hash: B256::repeat_byte(number as u8),
            receipts_root: B256::repeat_byte(number as u8),
            pgu: 1,
            witness_bytes: 1,
        }
    }

    fn log_batch(number: u64) -> LogBatch {
        LogBatch {
            id: B256::repeat_byte(number as u8),
            blocks: vec![log_block(number)],
            expected: vec![number as u8; 72],
        }
    }

    /// A batch of the blocks `numbers`, with one entry per block.
    fn multi_block_batch(numbers: impl IntoIterator<Item = u64>) -> LogBatch {
        let blocks: Vec<_> = numbers.into_iter().map(log_block).collect();
        let expected = blocks.iter().flat_map(|block| vec![block.number as u8; 72]).collect();
        LogBatch::new(blocks, expected)
    }

    fn game_identity() -> AttemptIdentity {
        attempt_identity(game_for(&response_at(100, 1, 5), &response_at(102, 3, 5), 10))
    }

    fn table_stage(batches: impl IntoIterator<Item = LogBatch>) -> LogStage {
        let batches = batch_progress(batches.into_iter().collect(), None);
        LogStage { table: true, game_batches: batches.len(), batches, ..Default::default() }
    }

    /// Pins every batch request submitted before the first poll.
    #[tokio::test]
    async fn all_batches_are_submitted_before_any_wait() {
        let stage = Arc::new(table_stage((1..=3).map(log_batch)));
        let prover = Arc::new(ScriptedLogProver::default());
        let proofs = start_log_batches(prover.clone(), Arc::clone(&stage)).await.unwrap();
        assert_eq!(*prover.events.lock().unwrap(), ["submit 1", "submit 2", "submit 3"]);
        let proofs = proofs.await.unwrap();
        assert_eq!(prover.events.lock().unwrap().len(), 6);
        let committed: Vec<_> =
            proofs.iter().map(|proven| proven.proof.public_values.to_vec()).collect();
        let expected: Vec<_> = stage.batches.iter().map(|b| b.batch.expected.clone()).collect();
        assert_eq!(committed, expected);
    }

    /// Pins a batch error after the admitted chunk ends, and no work in a chunk admitted later.
    #[tokio::test]
    async fn batch_failure_drains_admitted_chunks() {
        let stage = Arc::new(table_stage([log_batch(1)]));
        let failed = stage.batches[0].batch.to_string();
        let prover = Arc::new(ScriptedLogProver::default());
        prover.cancel_once.lock().unwrap().insert(stage.batches[0].batch.id);
        let proofs = start_log_batches(prover, stage).await.unwrap();
        let (release, released) = tokio::sync::oneshot::channel();
        let work = StdMutex::new(Vec::new());
        let admitted = async {
            released.await.unwrap();
            work.lock().unwrap().push(0);
            Ok(0)
        };
        let later = async {
            check_log_batches(&proofs)?;
            work.lock().unwrap().push(1);
            Ok(1)
        };
        let chunks = run_chunk_tasks_until_error([admitted.boxed_local(), later.boxed_local()], 1);
        let (result, ()) = tokio::join!(run_with_log_batches(chunks, proofs.clone()), async {
            proofs.clone().await.unwrap_err();
            release.send(()).unwrap();
        });
        let err = result.unwrap_err();
        assert!(err.to_string().contains(&failed), "{err}");
        assert_eq!(*work.lock().unwrap(), [0]);
    }

    /// Pins a retry that reuses a fulfilled batch and requests a cancelled one again.
    #[tokio::test]
    async fn retry_reuses_fulfilled_batches() {
        let progress = GameProgress::new(game_identity());
        let stage = progress.store_log_stage(table_stage((1..=2).map(log_batch)));
        let prover = Arc::new(ScriptedLogProver::default());
        prover.cancel_once.lock().unwrap().insert(stage.batches[1].batch.id);
        start_log_batches(prover.clone(), stage).await.unwrap().await.unwrap_err();

        prover.events.lock().unwrap().clear();
        let stage = progress.log_stage().expect("a batch failure keeps the stage");
        start_log_batches(prover.clone(), stage).await.unwrap().await.unwrap();
        assert_eq!(*prover.events.lock().unwrap(), ["submit 2", "poll 2"]);

        progress.log_stage().unwrap().mark_stale();
        assert!(progress.log_stage().unwrap().is_stale());
    }

    /// Pins a rescan that keeps the request of each batch with an unchanged ID.
    #[test]
    fn rescan_keeps_requests_of_unchanged_batches() {
        let previous = table_stage((1..=2).map(log_batch));
        *previous.batches[0].request.lock() = RequestState::Submitted(B256::repeat_byte(9));
        let batches = batch_progress(vec![log_batch(1), log_batch(3)], Some(&previous));
        assert!(
            matches!(*batches[0].request.lock(), RequestState::Submitted(id) if id == B256::repeat_byte(9))
        );
        assert!(matches!(*batches[1].request.lock(), RequestState::Missing));
    }

    /// Pins a batch that fails verification as a terminal log request until a retry signal.
    #[tokio::test]
    async fn failed_batch_verification_is_terminal_until_retry() {
        let cache = InMemoryProofProgress::default();
        let game_address = Address::repeat_byte(0x47);
        let progress = cache.load_or_create(game_address, game_identity());
        let stage = progress.store_log_stage(table_stage([log_batch(1)]));
        let failed = stage.batches[0].batch.to_string();
        let prover = Arc::new(ScriptedLogProver::default());
        prover.fail_verify.lock().unwrap().insert(stage.batches[0].batch.id);
        start_log_batches(prover, stage).await.unwrap().await.unwrap_err();

        let err = progress.check_terminal_requests().unwrap_err();
        assert!(err.to_string().contains(&failed), "{err}");
        assert_eq!(cache.request_counts().get(&("log", "terminal")), Some(&1));
        assert_eq!(cache.retry_terminal_requests(game_address), 1);
        progress.check_terminal_requests().unwrap();
    }

    /// Pins an unexecutable batch proved as its halves, and a consolidation that carries the split
    /// batch collected again against them, while one that carries a proven half is not.
    #[tokio::test]
    async fn unexecutable_log_batch_splits_and_consolidation_uses_leaves() {
        let parent = multi_block_batch(1..=4);
        let stage = Arc::new(table_stage([parent.clone()]));
        let prover = Arc::new(ScriptedLogProver::default());
        prover.unexecutable.lock().unwrap().insert(parent.id);

        let proven =
            start_log_batches(prover.clone(), Arc::clone(&stage)).await.unwrap().await.unwrap();

        let halves = parent.halves().unwrap();
        let ids =
            |batches: &[Arc<LogBatch>]| batches.iter().map(|batch| batch.id).collect::<Vec<_>>();
        let half_ids: Vec<_> = halves.iter().map(|half| half.id).collect();
        let proven_batches: Vec<_> =
            proven.iter().map(|proven| Arc::clone(&proven.batch)).collect();
        assert_eq!(ids(&proven_batches), half_ids);
        let span = ChunkSpan { agreed: 100, claimed: 102 };
        assert_eq!(ids(&stage.leaf_batches(span)), half_ids);
        assert_eq!([halves[0].blocks.len(), halves[1].blocks.len()], [2, 2]);
        assert_eq!(
            [halves[0].expected.clone(), halves[1].expected.clone()].concat(),
            parent.expected
        );
        assert!(matches!(
            *stage.batches[0].request.lock(),
            RequestState::Terminal(ProofTerminalState::Unexecutable)
        ));

        let consolidation = |covering| CheckedConsolidation {
            stdin: SP1Stdin::new(),
            outputs: valid_aggregation_inputs().consolidation_outputs[0].clone(),
            covering,
        };
        let (current, proofs) =
            with_batch_proofs(consolidation(proven_batches[1..].to_vec()), &proven, async || {
                Err(anyhow!("a consolidation of proven batches is collected again"))
            })
            .await
            .unwrap();
        assert_eq!(ids(&current.covering), half_ids[1..]);
        assert_eq!(proofs[0].public_values.as_slice(), halves[1].expected);

        let recollected = AtomicUsize::new(0);
        let (current, proofs) =
            with_batch_proofs(consolidation(vec![Arc::new(parent)]), &proven, async || {
                recollected.fetch_add(1, Ordering::SeqCst);
                Ok(consolidation(stage.leaf_batches(span)[1..].to_vec()))
            })
            .await
            .unwrap();
        assert_eq!(recollected.load(Ordering::SeqCst), 1);
        assert_eq!(ids(&current.covering), half_ids[1..]);
        assert_eq!(proofs[0].public_values.as_slice(), halves[1].expected);
    }

    /// Pins a timestamp's own batches chosen only for its single-timestamp span, and an own batch
    /// split after an unexecutable proof replaced by its halves.
    #[tokio::test]
    async fn leaf_batches_choose_own_batches_only_for_their_single_timestamp() {
        let game = [multi_block_batch(1..=2), multi_block_batch(3..=4)];
        let own = multi_block_batch(5..=8);
        let stage = Arc::new(LogStage {
            table: true,
            batches: batch_progress(vec![game[0].clone(), game[1].clone(), own.clone()], None),
            game_batches: 2,
            timestamp_batches: BTreeMap::from([(105, vec![2])]),
            ..Default::default()
        });
        let ids = |span| stage.leaf_batches(span).iter().map(|batch| batch.id).collect::<Vec<_>>();
        let game_ids = [game[0].id, game[1].id];
        let single = ChunkSpan { agreed: 104, claimed: 105 };
        let other_single = ChunkSpan { agreed: 105, claimed: 106 };
        assert_eq!(ids(single), [own.id]);
        assert_eq!(ids(ChunkSpan { agreed: 103, claimed: 105 }), game_ids);
        assert_eq!(ids(other_single), game_ids);

        let prover = Arc::new(ScriptedLogProver::default());
        prover.unexecutable.lock().unwrap().insert(own.id);
        start_log_batches(prover, Arc::clone(&stage)).await.unwrap().await.unwrap();
        let half_ids: Vec<_> = own.halves().unwrap().iter().map(|half| half.id).collect();
        assert_eq!(ids(single), half_ids);
        assert_eq!(ids(other_single), game_ids);
    }

    /// Pins own batches recorded only for a single timestamp without them, and only when they are
    /// fewer than the game's batches its consolidation carried.
    #[test]
    fn own_batches_are_recorded_only_when_fewer_for_a_single_timestamp() {
        let game = [multi_block_batch(1..=2), multi_block_batch(3..=4), multi_block_batch(5..=6)];
        let carried: Vec<&LogBatch> = game.iter().collect();
        let served = [1, 3, 5].map(|number| log_block(number).receipts_root);
        let stage = LogStage {
            timestamp_batches: BTreeMap::from([(106, vec![0])]),
            ..table_stage(game.clone())
        };
        let record = |agreed, claimed, budget| {
            stage.record_own_batches(ChunkSpan { agreed, claimed }, &carried, &served, budget, 9)
        };
        // One block per batch: as many own batches as carried ones.
        assert!(!record(104, 105, estimate_log_commitment_pgu([1])).unwrap());
        assert!(!record(103, 105, u64::MAX).unwrap());
        assert!(!record(105, 106, u64::MAX).unwrap());
        assert!(record(104, 105, u64::MAX).unwrap());
        assert_eq!(
            *stage.recorded_own_batches.lock(),
            BTreeMap::from([(105, vec![multi_block_batch([1, 3, 5])])])
        );
    }

    /// Pins recorded own batches added once by ID after the game's, two timestamps with the same
    /// blocks sharing them, with the game's batches keeping their requests.
    #[test]
    fn with_own_batches_adds_recorded_batches_once_and_keeps_requests() {
        let game = [multi_block_batch(1..=2), multi_block_batch(3..=4)];
        let carried: Vec<&LogBatch> = game.iter().collect();
        let served = [1, 3].map(|number| log_block(number).receipts_root);
        let stage = table_stage(game.clone());
        *stage.batches[0].request.lock() = RequestState::Submitted(B256::repeat_byte(9));
        assert!(stage.with_own_batches().is_none());
        for claimed in [105, 106] {
            let span = ChunkSpan { agreed: claimed - 1, claimed };
            assert!(stage.record_own_batches(span, &carried, &served, u64::MAX, 9).unwrap());
        }

        let extended = stage.with_own_batches().expect("own batches were recorded");
        assert!(stage.with_own_batches().is_none(), "the recorded batches are taken once");
        let own = multi_block_batch([1, 3]);
        let ids: Vec<_> = extended.batches.iter().map(|progress| progress.batch.id).collect();
        assert_eq!(ids, [game[0].id, game[1].id, own.id]);
        assert_eq!(extended.game_batches, 2);
        assert_eq!(extended.timestamp_batches, BTreeMap::from([(105, vec![2]), (106, vec![2])]));
        assert!(matches!(
            *extended.batches[0].request.lock(),
            RequestState::Submitted(id) if id == B256::repeat_byte(9)
        ));
        let leaves = extended.leaf_batches(ChunkSpan { agreed: 104, claimed: 105 });
        assert_eq!(leaves.iter().map(|batch| batch.id).collect::<Vec<_>>(), [own.id]);
    }

    /// Pins own batches, applied or recorded in any timestamp order, kept with their requests
    /// across a rescan, which builds the stage from a new cut of the game's batches.
    #[test]
    fn own_batches_survive_a_rescan_with_their_requests() {
        let game = [multi_block_batch(1..=2), multi_block_batch(3..=4)];
        let carried: Vec<&LogBatch> = game.iter().collect();
        let served = [1, 3].map(|number| log_block(number).receipts_root);
        let record = |stage: &LogStage, claimed| {
            let span = ChunkSpan { agreed: claimed - 1, claimed };
            assert!(stage.record_own_batches(span, &carried, &served, u64::MAX, 9).unwrap());
        };
        let stage = table_stage(game.clone());
        record(&stage, 105);
        let previous = stage.with_own_batches().expect("own batches were recorded");
        *previous.batches[2].request.lock() = RequestState::Submitted(B256::repeat_byte(9));
        record(&previous, 104);
        record(&previous, 106);

        // As `scan_log_stage` builds it, from a cut that also holds block 5.
        let rescanned = vec![multi_block_batch(1..=2), multi_block_batch(3..=5)];
        let stage = LogStage::new(
            true,
            Vec::new(),
            batch_progress(rescanned, Some(&previous)),
            previous.take_own_batches(),
        );
        assert_eq!(stage.batches[2].batch.id, multi_block_batch([1, 3]).id);
        let own_indices = BTreeMap::from([(104, vec![2]), (105, vec![2]), (106, vec![2])]);
        assert_eq!(stage.timestamp_batches, own_indices);
        assert!(matches!(
            *stage.batches[2].request.lock(),
            RequestState::Submitted(id) if id == B256::repeat_byte(9)
        ));
    }

    /// Pins, at production limits, a timestamp that references one block of every game batch: its
    /// consolidation over the game's batches is over the stdin limit, while the own batches
    /// recorded for it fit and serve only its single-timestamp span. The 40,000 uniform blocks cut
    /// into about 1,100 game batches, and the timestamp's own into about 25.
    #[test]
    fn timestamp_batches_keep_a_scattered_timestamp_under_the_stdin_limit() {
        const BLOCKS: u64 = 40_000;
        let limit = StdinByteLimit::default();
        let budget = request_budget(DEFAULT_LOG_GAS_LIMIT);
        let blocks: Vec<LogBatchBlock> = (0..BLOCKS)
            .map(|number| {
                let root = B256::left_padding_from(&number.to_be_bytes());
                LogBatchBlock {
                    chain_id: 1,
                    number,
                    hash: root,
                    receipts_root: root,
                    pgu: 1_766_488_300,
                    witness_bytes: 3_800_000,
                }
            })
            .collect();
        let game: Vec<LogBatch> = batch_log_blocks(blocks, budget, limit.get())
            .into_iter()
            .map(|blocks| {
                let expected = blocks
                    .iter()
                    .flat_map(|block| {
                        let mut entry = [0; LOG_COMMITMENT_ENTRY_LEN];
                        entry[..8].copy_from_slice(&block.number.to_be_bytes());
                        entry
                    })
                    .collect();
                LogBatch::new(blocks, expected)
            })
            .collect();
        let carried: Vec<&LogBatch> = game.iter().collect();
        let served: Vec<B256> = game.iter().map(|batch| batch.blocks[0].receipts_root).collect();
        let err = ensure_consolidation_fits(&SP1Stdin::new(), carried.len(), limit).unwrap_err();
        assert!(err.downcast_ref::<StdinTooLarge>().is_some(), "{err}");

        let scattered = ChunkSpan { agreed: 99, claimed: 100 };
        let stage = table_stage(game.clone());
        assert!(
            stage.record_own_batches(scattered, &carried, &served, budget, limit.get()).unwrap()
        );
        let stage = stage.with_own_batches().expect("own batches were recorded");
        let own = stage.leaf_batches(scattered);
        ensure_consolidation_fits(&SP1Stdin::new(), own.len(), limit).unwrap();
        let own_roots: BTreeSet<B256> = own
            .iter()
            .flat_map(|batch| batch.blocks.iter().map(|block| block.receipts_root))
            .collect();
        assert_eq!(own_roots, served.iter().copied().collect());

        let game_ids: Vec<_> = game.iter().map(|batch| batch.id).collect();
        let ids = |span| stage.leaf_batches(span).iter().map(|batch| batch.id).collect::<Vec<_>>();
        assert_eq!(ids(ChunkSpan { agreed: 100, claimed: 101 }), game_ids);
        assert_eq!(ids(ChunkSpan { agreed: 98, claimed: 100 }), game_ids);
    }

    /// Pins a slot whose submission is dropped mid-flight left missing, so a later attempt can
    /// submit it.
    #[tokio::test]
    async fn dropped_submission_can_be_submitted_again() {
        let state = Mutex::new(RequestState::Missing);
        let pending = ensure_submitted(&state, async || futures::future::pending().await);
        assert!(futures::poll!(Box::pin(pending)).is_pending());
        assert!(matches!(*state.lock(), RequestState::Missing));

        let proof_id = B256::repeat_byte(0x5a);
        ensure_submitted(&state, async || Ok(proof_id)).await.unwrap();
        assert!(matches!(*state.lock(), RequestState::Submitted(id) if id == proof_id));
    }

    /// Pins a batch whose stdin is over the limit split before any wait.
    #[tokio::test]
    async fn oversized_batch_stdin_splits_at_submit() {
        let parent = multi_block_batch(1..=4);
        let stage = Arc::new(table_stage([parent.clone()]));
        let prover = Arc::new(ScriptedLogProver::default());
        prover.too_large.lock().unwrap().insert(parent.id);

        let proofs = start_log_batches(prover.clone(), Arc::clone(&stage)).await.unwrap();

        assert_eq!(*prover.events.lock().unwrap(), ["submit 1", "submit 1", "submit 3"]);
        assert!(matches!(*stage.batches[0].request.lock(), RequestState::Missing));
        assert_eq!(proofs.await.unwrap().len(), 2);
    }

    /// Pins a retry that reuses a split batch's proven halves and does not submit it again.
    #[tokio::test]
    async fn split_parent_is_not_resubmitted() {
        let progress = GameProgress::new(game_identity());
        let parent = multi_block_batch(1..=4);
        let stage = progress.store_log_stage(table_stage([parent.clone()]));
        let prover = Arc::new(ScriptedLogProver::default());
        prover.unexecutable.lock().unwrap().insert(parent.id);
        start_log_batches(prover.clone(), Arc::clone(&stage)).await.unwrap().await.unwrap();
        progress.check_terminal_requests().unwrap();

        prover.events.lock().unwrap().clear();
        let proven = start_log_batches(prover.clone(), stage).await.unwrap().await.unwrap();

        assert!(prover.events.lock().unwrap().is_empty());
        assert_eq!(proven.len(), 2);
    }

    /// Pins a one-block batch that the prover cannot execute as a terminal log request.
    #[tokio::test]
    async fn single_block_unexecutable_batch_is_sticky() {
        let progress = GameProgress::new(game_identity());
        let stage = progress.store_log_stage(table_stage([log_batch(1)]));
        let prover = Arc::new(ScriptedLogProver::default());
        prover.unexecutable.lock().unwrap().insert(stage.batches[0].batch.id);

        let err = start_log_batches(prover, Arc::clone(&stage)).await.unwrap().await.unwrap_err();

        assert!(!is_unprovable(&err), "{err:#}");
        assert!(stage.batches[0].split.get().is_none());
        assert!(progress.check_terminal_requests().is_err());
    }

    /// Pins a one-block batch over the size limit as unprovable.
    #[tokio::test]
    async fn single_oversized_block_is_unprovable() {
        let stage = Arc::new(table_stage([log_batch(1)]));
        let prover = Arc::new(ScriptedLogProver::default());
        prover.too_large.lock().unwrap().insert(stage.batches[0].batch.id);

        let err = start_log_batches(prover, stage).await.err().unwrap();

        assert!(is_unprovable(&err), "{err:#}");
    }

    /// Pins a rescan that keeps a split batch's halves with their requests.
    #[test]
    fn rescan_carries_split_batch_by_id() {
        let parent = multi_block_batch(1..=4);
        let previous = table_stage([parent.clone()]);
        let halves = previous.batches[0].split_after(stdin_too_large()).unwrap();
        *halves[0].request.lock() = RequestState::Submitted(B256::repeat_byte(9));

        let batches = batch_progress(vec![parent, log_batch(9)], Some(&previous));

        let carried = batches[0].split.get().unwrap();
        assert!(
            matches!(*carried[0].request.lock(), RequestState::Submitted(id) if id == B256::repeat_byte(9))
        );
        assert!(batches[1].split.get().is_none());
    }

    /// Pins a split that leaves the batch error counter unset, and a failed batch that sets it.
    #[tokio::test]
    async fn split_does_not_count_as_log_batch_error() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let parent = multi_block_batch(1..=4);
        let prover = Arc::new(ScriptedLogProver::default());
        prover.unexecutable.lock().unwrap().insert(parent.id);
        let stage = Arc::new(table_stage([parent]));
        start_log_batches(prover.clone(), stage).await.unwrap().await.unwrap();
        assert!(!recorder.handle().render().contains("op_zk_proposer_log_batch_error"));

        let single = log_batch(9);
        prover.unexecutable.lock().unwrap().insert(single.id);
        let stage = Arc::new(table_stage([single]));
        start_log_batches(prover, stage).await.unwrap().await.unwrap_err();
        assert!(recorder.handle().render().contains("op_zk_proposer_log_batch_error 1"));
    }

    /// An L2 source whose every block has no receipts.
    struct EmptyReceiptsL2;

    #[async_trait::async_trait]
    impl L2BlockSource for EmptyReceiptsL2 {
        async fn header_by_hash(
            &self,
            _chain_id: u64,
            _hash: B256,
        ) -> Result<alloy_consensus::Header> {
            bail!("no header reads in this test")
        }

        async fn header_by_number(
            &self,
            _chain_id: u64,
            _number: u64,
        ) -> Result<alloy_consensus::Sealed<alloy_consensus::Header>> {
            bail!("no header reads in this test")
        }

        async fn receipts(
            &self,
            _chain_id: u64,
            _hash: B256,
            _receipts_root: B256,
        ) -> Result<Vec<op_alloy_consensus::OpReceiptEnvelope>> {
            Ok(Vec::new())
        }
    }

    /// Pins each prestate's log key on its batch request and arrival check.
    #[tokio::test]
    #[serial_test::serial]
    async fn real_elf_two_prestates_route_log_requests_by_vkey() {
        use crate::prover::{
            NetworkProofProvider,
            scripted::{ScriptedNetworkApi, fulfilled},
        };
        use sp1_sdk::network::NetworkMode;

        let Ok(dir) = std::env::var("KONA_SP1_ELF_DIR") else { return };
        let read = |name: &str| std::fs::read(Path::new(&dir).join(name)).unwrap();
        let programs = crate::config::PrestatePrograms {
            aggregation_elf: read("super-aggregation-elf"),
            range_elf: read("super-range-elf"),
            log_commitment_elf: read("log-commitment-elf"),
        };
        let first = crate::prover::setup_proof_keys(&programs).await.unwrap();
        let second = crate::prover::setup_proof_keys(&crate::config::PrestatePrograms {
            log_commitment_elf: programs.aggregation_elf.clone(),
            ..programs
        })
        .await
        .unwrap();
        assert_ne!(first.log_vk.hash_u32(), second.log_vk.hash_u32());

        let mut batch = log_batch(1);
        batch.blocks[0].receipts_root = alloy_consensus::EMPTY_ROOT_HASH;
        let api = Arc::new(ScriptedNetworkApi::new(Vec::new(), None));
        let config = crate::config::ProofProviderConfig::from_env().unwrap();
        let provider = ProofProvider::Network(NetworkProofProvider::scripted(
            api.clone(),
            config,
            NetworkMode::Reserved,
        ));
        for keys in [&first, &second] {
            let stage = Arc::new(table_stage([batch.clone()]));
            api.log_request_ids.lock().push_back(batch.id);
            api.statuses.lock().push_back(fulfilled(SP1ProofWithPublicValues {
                public_values: SP1PublicValues::from(&batch.expected),
                ..fulfilled_proof()
            }));
            let prover = Arc::new(Sp1LogProver {
                provider: &provider,
                keys,
                l2: &EmptyReceiptsL2,
                max_stdin_bytes: StdinByteLimit::default(),
                poll_interval: std::time::Duration::ZERO,
            });
            start_log_batches(prover, stage).await.unwrap().await.unwrap();
        }
        let requested: Vec<_> =
            api.log_requests.lock().iter().map(|request| request.vkey).collect();
        let expected = [first.log_vk.hash_u32(), second.log_vk.hash_u32()];
        assert_eq!(requested, expected);
        assert_eq!(*api.verified.lock(), expected);
    }

    #[tokio::test]
    async fn chunk_success_preserves_bounded_concurrency() {
        let first_pair_started = Arc::new(tokio::sync::Barrier::new(2));
        let started = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let tasks = (0..4).map(|index| {
            let first_pair_started = Arc::clone(&first_pair_started);
            let started = Arc::clone(&started);
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);

                if index < 2 {
                    first_pair_started.wait().await;
                }
                tokio::task::yield_now().await;

                active.fetch_sub(1, Ordering::SeqCst);
                Ok::<_, anyhow::Error>((index, index * 10))
            }
        });

        let results = run_chunk_tasks_until_error(tasks, 2).await.unwrap();

        assert_eq!(started.load(Ordering::SeqCst), 4);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(max_active.load(Ordering::SeqCst), 2);

        let values: Vec<_> =
            results.into_iter().collect::<BTreeMap<_, _>>().into_values().collect();
        assert_eq!(values, vec![0, 10, 20, 30]);
    }
}

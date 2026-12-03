use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, U256};
use async_trait::async_trait;
use kona_sp1_host_utils::metrics::MetricsListen;
use kona_sp1_super_range_executor::{
    BlockId as SuperBlockId, SuperRootAtTimestampResponse, SuperRootResponseData, SuperV1,
};
use tokio::sync::{Notify, oneshot};

use super::{NamedBarrier, ScenarioControl, ScenarioError, world::*};
use crate::{
    ZK_GAME_TYPE,
    config::{
        PrestatePrograms, ProofProviderConfig, ProofProviderKind, ProposalSafety, ProposerConfig,
        RangeSplitCount,
    },
    contract::{BondDistributionMode, GameStatus, ProposalStatus, ZKGameArgs},
    ports::{
        ActionExecutor, AnchorRoot, BondState, ClaimPreflight, FactoryGame, GameClaim,
        GameCreationReceipt, GameIdentity, GameLifecycle, GameStanding, GameValidity, L1BlockRef,
        L1View, NonceState, ProofEngine, ProofInputs, ProposalHorizon, QueryTime,
        SuperRootAtTimestamp, SuperRootSource, WithdrawalState,
    },
    prover::ProofKeys,
    proving::{GameProofInputs, ProofRequestCounts},
    superroot::{SuperRootAt, zk_extra_data},
    tx_sender::NUM_CONFIRMATIONS,
};

use crate::proposer::{
    CompactGameSummary, InFlightCreation, MAX_GAME_DEADLINE_LAG, OperationSummary, Proposer,
    ProvingPurpose, SyncDisposition, TaskClass, TaskCompletionOutcome, TaskFailureClass, TaskId,
    TaskSuccess,
};

mod fast_finality;

const HEAD_NUMBER: u64 = 1;
const HEAD_TIMESTAMP: u64 = 1_000;

#[derive(Default)]
struct ScenarioL1View {
    latest_head_calls: AtomicU64,
    latest_head_notify: Notify,
    fail_latest_head: AtomicBool,
    fail_respected_game_type: AtomicBool,
    fail_game_standing_on: AtomicU64,
    game_standing_calls: AtomicU64,
    release_barrier: StdMutex<Option<NamedBarrier>>,
    task_finished: StdMutex<Option<oneshot::Receiver<()>>>,
}

impl ScenarioL1View {
    fn new() -> Self {
        Self::default()
    }

    async fn wait_for_cycles(&self, expected: u64) {
        loop {
            let notified = self.latest_head_notify.notified();
            if self.latest_head_calls.load(Ordering::Relaxed) >= expected {
                return;
            }
            notified.await;
        }
    }
}

#[async_trait]
impl L1View for ScenarioL1View {
    async fn signer_balance(&self, _address: Address) -> anyhow::Result<U256> {
        Ok(U256::ZERO)
    }

    async fn latest_head(&self) -> anyhow::Result<Option<L1BlockRef>> {
        self.latest_head_calls.fetch_add(1, Ordering::Relaxed);
        self.latest_head_notify.notify_waiters();
        if self.fail_latest_head.load(Ordering::Relaxed) {
            anyhow::bail!("latest head unavailable")
        }
        Ok(Some(L1BlockRef { hash: B256::ZERO, number: HEAD_NUMBER, timestamp: HEAD_TIMESTAMP }))
    }

    async fn block_ref(&self, number: u64) -> anyhow::Result<Option<L1BlockRef>> {
        Ok(Some(L1BlockRef { hash: B256::ZERO, number, timestamp: HEAD_TIMESTAMP }))
    }

    async fn registered_game_args(&self, _block: BlockId) -> anyhow::Result<ZKGameArgs> {
        Ok(ZKGameArgs {
            absolute_prestate: B256::ZERO,
            verifier: Address::ZERO,
            max_challenge_duration: 3_600,
            max_prove_duration: 3_600,
            challenger_bond: U256::ZERO,
            anchor_state_registry: Address::ZERO,
            weth: Address::ZERO,
        })
    }

    async fn anchor_root(&self, _registry: Address, _block: BlockId) -> anyhow::Result<AnchorRoot> {
        Ok(AnchorRoot { root: canonical_super_root(0), sequence_number: U256::ZERO })
    }

    async fn latest_game_index(&self, _block: BlockId) -> anyhow::Result<Option<U256>> {
        Ok(None)
    }

    async fn registered_anchor_game(&self, _block: BlockId) -> anyhow::Result<Address> {
        Ok(Address::ZERO)
    }

    async fn game_type(&self, _game: Address, _block: BlockId) -> anyhow::Result<u32> {
        unreachable!("scenario fixture has no registered anchor game")
    }

    async fn factory_game(&self, _index: U256, _block: BlockId) -> anyhow::Result<FactoryGame> {
        unreachable!("scenario fixture does not discover factory games")
    }

    async fn game_claim(&self, _game: Address, _block: BlockId) -> anyhow::Result<GameClaim> {
        unreachable!("scenario fixture does not discover factory games")
    }

    async fn game_identity(&self, _game: Address, _block: BlockId) -> anyhow::Result<GameIdentity> {
        unreachable!("scenario fixture does not discover factory games")
    }

    async fn game_validity(&self, _game: Address, _block: BlockId) -> anyhow::Result<GameValidity> {
        unreachable!("scenario fixture does not discover factory games")
    }

    async fn game_l1_head_number(&self, _game: Address, _block: BlockId) -> anyhow::Result<u64> {
        unreachable!("scenario fixture does not discover factory games")
    }

    async fn game_lifecycle(
        &self,
        _game: Address,
        _registry: Address,
        _block: BlockId,
    ) -> anyhow::Result<GameLifecycle> {
        unreachable!("scenario fixture does not refresh factory games")
    }

    async fn parent_game_status(&self, _parent_index: u32, _block: BlockId) -> anyhow::Result<u8> {
        Ok(GameStatus::DefenderWins as u8)
    }

    async fn bond_state(
        &self,
        _game: Address,
        _weth: Address,
        _proposer: Address,
        _block: BlockId,
    ) -> anyhow::Result<BondState> {
        Ok(BondState {
            bond_distribution_mode: BondDistributionMode::Undecided,
            credit: U256::ZERO,
            refund_mode_credit: U256::ZERO,
            withdrawal_amount: U256::ZERO,
            withdrawal_timestamp: U256::ZERO,
            delay: U256::ZERO,
        })
    }

    async fn init_bond(&self) -> anyhow::Result<U256> {
        Ok(U256::ZERO)
    }

    async fn game_status(&self, _game: Address, _block: BlockId) -> anyhow::Result<u8> {
        Ok(GameStatus::InProgress as u8)
    }

    async fn claim_preflight(
        &self,
        _game: Address,
        _weth: Address,
        _proposer: Address,
    ) -> ClaimPreflight {
        ClaimPreflight {
            bond_distribution_mode: Ok(BondDistributionMode::Undecided),
            credit: Ok(U256::ZERO),
            refund_mode_credit: Ok(U256::ZERO),
            withdrawal: Ok(WithdrawalState { amount: U256::ZERO, timestamp: U256::ZERO }),
        }
    }

    async fn weth_delay(&self, _weth: Address) -> anyhow::Result<U256> {
        Ok(U256::ZERO)
    }

    async fn game_by_uuid(
        &self,
        _root_claim: B256,
        _extra_data: Vec<u8>,
    ) -> anyhow::Result<Address> {
        Ok(Address::ZERO)
    }

    async fn game_creator(&self, _game: Address) -> anyhow::Result<Address> {
        Ok(Address::ZERO)
    }

    async fn nonce_state(&self, _proposer: Address) -> anyhow::Result<NonceState> {
        Ok(NonceState { pending: 0, latest: 0 })
    }

    async fn respected_game_type(&self, _block: BlockId) -> anyhow::Result<u32> {
        let release_barrier = self.release_barrier.lock().unwrap().take();
        let task_finished = self.task_finished.lock().unwrap().take();
        if let Some(release_barrier) = release_barrier {
            release_barrier.release();
        }
        if let Some(task_finished) = task_finished {
            let _ = task_finished.await;
        }
        if self.fail_respected_game_type.load(Ordering::Relaxed) {
            anyhow::bail!("respected game type unavailable")
        }
        Ok(ZK_GAME_TYPE)
    }

    async fn parent_standing(
        &self,
        _game: Address,
        _registry: Address,
    ) -> anyhow::Result<GameStanding> {
        Ok(GameStanding { blacklisted: false, retired: false })
    }

    async fn game_standing(
        &self,
        _game: Address,
        _registry: Address,
        _block: BlockId,
    ) -> anyhow::Result<GameStanding> {
        let call = self.game_standing_calls.fetch_add(1, Ordering::Relaxed) + 1;
        if self.fail_game_standing_on.load(Ordering::Relaxed) == call {
            anyhow::bail!("game standing unavailable")
        }
        Ok(GameStanding { blacklisted: false, retired: false })
    }

    async fn proof_status(&self, _game: Address) -> anyhow::Result<u8> {
        Ok(ProposalStatus::Challenged as u8)
    }

    async fn proof_inputs(&self, _game: Address) -> anyhow::Result<ProofInputs> {
        Ok(ProofInputs::default())
    }

    async fn latest_l1_timestamp(&self) -> anyhow::Result<u64> {
        Ok(HEAD_TIMESTAMP)
    }

    async fn verifier_hash(&self, _verifier: Address) -> anyhow::Result<B256> {
        Ok(crate::verifier::expected_verifier_hash())
    }
}

struct FixedQueryTime;

impl QueryTime for FixedQueryTime {
    fn unix_timestamp(&self) -> anyhow::Result<u64> {
        Ok(3_600)
    }
}

struct FixedSuperRootSource;

#[async_trait]
impl SuperRootSource for FixedSuperRootSource {
    async fn proposal_horizon(&self, _timestamp: u64) -> anyhow::Result<ProposalHorizon> {
        Ok(ProposalHorizon { safe_timestamp: 3_600, finalized_timestamp: 3_600 })
    }

    async fn super_root_at_timestamp(
        &self,
        timestamp: u64,
    ) -> anyhow::Result<SuperRootAtTimestamp> {
        let root = canonical_super_root(timestamp);
        Ok(SuperRootAtTimestamp {
            response: SuperRootAtTimestampResponse {
                current_l1: SuperBlockId { number: 1, ..Default::default() },
                current_safe_timestamp: timestamp,
                current_local_safe_timestamp: timestamp,
                current_finalized_timestamp: timestamp,
                optimistic_at_timestamp: Default::default(),
                chain_ids: Vec::new(),
                data: Some(SuperRootResponseData {
                    verified_required_l1: SuperBlockId::default(),
                    super_v1: SuperV1 { timestamp, chains: Vec::new() },
                    super_root: root,
                }),
            },
            root: Some(SuperRootAt { proof_bytes: vec![1], super_root: root }),
        })
    }
}

struct NoopProofEngine;

#[async_trait]
impl ProofEngine for NoopProofEngine {
    async fn prove_balance(&self) -> anyhow::Result<Option<f64>> {
        Ok(None)
    }

    async fn prove(
        &self,
        _game_address: Address,
        _keys: Option<Arc<ProofKeys>>,
        _game: GameProofInputs,
        _responses: Vec<SuperRootAtTimestampResponse>,
    ) -> anyhow::Result<Vec<u8>> {
        Ok(vec![1])
    }

    fn clear(&self, _game_address: Address) {}

    fn retry_terminal_requests(&self, _game_address: Address) -> usize {
        0
    }

    fn request_counts(&self) -> ProofRequestCounts {
        ProofRequestCounts::new()
    }
}

struct NoopActionExecutor;

#[async_trait]
impl ActionExecutor for NoopActionExecutor {
    async fn create_game(
        &self,
        _root_claim: B256,
        _extra_data: Vec<u8>,
        _init_bond: U256,
    ) -> anyhow::Result<GameCreationReceipt> {
        Ok(GameCreationReceipt {
            game_address: Address::left_padding_from(&[0xc1]),
            transaction_hash: B256::left_padding_from(&[0xc2]),
        })
    }

    async fn prove_game(&self, _game: Address, _proof: Vec<u8>) -> anyhow::Result<B256> {
        Ok(B256::left_padding_from(&[0xc3]))
    }

    async fn resolve_game(&self, _game: Address) -> anyhow::Result<B256> {
        Ok(B256::ZERO)
    }

    async fn claim_credit(&self, _game: Address, _recipient: Address) -> anyhow::Result<B256> {
        Ok(B256::ZERO)
    }
}

fn test_config(fetch_interval: u64) -> ProposerConfig {
    ProposerConfig {
        l1_rpc: "http://127.0.0.1:1".parse().unwrap(),
        superroot_rpcs: vec!["http://127.0.0.1:1".parse().unwrap()],
        factory_address: Address::ZERO,
        prestates_url: "file:///nonexistent".parse().unwrap(),
        proposal_interval_seconds: 3_600,
        max_proposal_span_intervals: NonZeroU64::MIN,
        proposal_safety: ProposalSafety::Finalized,
        fetch_interval,
        metrics_listen: MetricsListen::Disabled,
        sync_l1_confirmations: 0,
        max_game_deadline_lag: MAX_GAME_DEADLINE_LAG,
        tx_confirmation_timeout: 60,
        max_fee_per_gas: None,
        max_priority_fee_per_gas: None,
        proof_provider: ProofProviderKind::Mock,
        l1_beacon_rpc: "http://127.0.0.1:1".parse().unwrap(),
        l2_rpcs: vec!["http://127.0.0.1:1".parse().unwrap()],
        rollup_config_paths: None,
        l1_config_path: None,
        dependency_set_path: None,
        range_split_count: RangeSplitCount::one(),
        max_stdin_bytes: Default::default(),
        testing_max_range_chains: None,
        max_concurrent_range_proofs: NonZeroUsize::MIN,
        max_concurrent_defense_tasks: NonZeroU64::new(8).unwrap(),
        fast_finality_mode: false,
        fast_finality_proving_limit: NonZeroU64::MIN,
        proof_provider_config: ProofProviderConfig {
            timeout: 14_400,
            network_calls_timeout: 15,
            auction_timeout: 60,
            range_proof_strategy: sp1_sdk::network::FulfillmentStrategy::Reserved,
            agg_proof_strategy: sp1_sdk::network::FulfillmentStrategy::Reserved,
            range_cycle_limit: 1,
            range_gas_limit: 1,
            agg_cycle_limit: 1,
            agg_gas_limit: 1,
            log_proof_strategy: sp1_sdk::network::FulfillmentStrategy::Reserved,
            log_cycle_limit: 1,
            log_gas_limit: 1,
            max_price_per_pgu: Some(NonZeroU64::MIN),
            min_auction_period: 1,
        },
        local_cuda: Default::default(),
        log_path: crate::config::LogPath::Table,
        data_dir: None,
        owned_creators: Vec::new(),
    }
}

/// A non-signer creator listed in `OP_ZK_PROPOSER_OWNED_CREATORS` by [`listed_creator_config`],
/// whose games are validated and defended without the signer-only retention paths.
const LISTED_CREATOR: Address = Address::repeat_byte(0x5a);

fn listed_creator_config() -> ProposerConfig {
    ProposerConfig { owned_creators: vec![LISTED_CREATOR], ..scenario_config() }
}

async fn proposer_with(config: ProposerConfig, l1_view: Arc<ScenarioL1View>) -> Arc<Proposer> {
    let prestates = Arc::new(crate::proposer::PrestateCache::new(config.prestates_url.clone()));
    prestates.insert_for_tests(B256::ZERO, PrestatePrograms::stub(1)).await;
    let proposer = Arc::new(
        Proposer::new_with_dependencies(
            config,
            Address::ZERO,
            l1_view,
            Arc::new(FixedQueryTime),
            Arc::new(FixedSuperRootSource),
            Arc::new(NoopProofEngine),
            Arc::new(NoopActionExecutor),
            prestates,
        )
        .await
        .unwrap(),
    );
    proposer.validate_and_init().await.unwrap();
    proposer
}

fn challenged_game(index: u64, deadline: u64) -> crate::proposer::Game {
    crate::proposer::Game {
        index: U256::from(index),
        address: Address::left_padding_from(&index.to_be_bytes()),
        parent_index: u32::MAX,
        l2_sequence_number: index * 3_600,
        status: GameStatus::InProgress,
        proposal_status: ProposalStatus::Challenged,
        deadline,
        should_attempt_to_resolve: false,
        should_attempt_to_claim_bond: false,
        absolute_prestate: B256::ZERO,
        creator: Address::ZERO,
        weth: Address::ZERO,
        anchor_state_registry: Address::ZERO,
        disallowed: false,
    }
}

async fn insert_task(
    proposer: &Proposer,
    operation: OperationSummary,
    handle: tokio::task::JoinHandle<anyhow::Result<TaskSuccess>>,
) -> TaskId {
    let task_id = allocate_task_id(proposer);
    insert_allocated_task(proposer, task_id, operation, handle).await;
    task_id
}

fn allocate_task_id(proposer: &Proposer) -> TaskId {
    TaskId::allocate(&proposer.next_task_id)
}

async fn insert_allocated_task(
    proposer: &Proposer,
    task_id: TaskId,
    operation: OperationSummary,
    handle: tokio::task::JoinHandle<anyhow::Result<TaskSuccess>>,
) {
    proposer.tasks.lock().await.insert(task_id, (handle, operation));
}

struct ParkedTask {
    task_id: TaskId,
    barrier: NamedBarrier,
}

impl ParkedTask {
    async fn insert(proposer: &Proposer, operation: OperationSummary, barrier_name: &str) -> Self {
        let task_id = allocate_task_id(proposer);
        let barrier = NamedBarrier::new(barrier_name);
        let task_barrier = barrier.clone();
        insert_allocated_task(
            proposer,
            task_id,
            operation,
            tokio::spawn(async move {
                task_barrier.park(task_id).await;
                Ok(TaskSuccess::Completed)
            }),
        )
        .await;
        barrier.wait_until_reached().await;
        Self { task_id, barrier }
    }

    async fn record(&self, control: &mut ScenarioControl) {
        control.record_parked(self.task_id, &self.barrier).await.unwrap();
    }

    fn release(&self) {
        self.barrier.release();
    }
}

#[tokio::test(start_paused = true)]
async fn manual_tick_runs_without_fetch_interval_delay() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(86_400), view).await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    let before = tokio::time::Instant::now();

    let result = control.tick().await.unwrap();

    assert_eq!(tokio::time::Instant::now(), before);
    assert_eq!(result.snapshot.sync_disposition, SyncDisposition::Advanced);
    assert!(
        result.scheduled.iter().any(|scheduled| {
            matches!(scheduled.operation, OperationSummary::ProposeGame { .. })
        })
    );
    assert!(matches!(result.scheduled[0].operation, OperationSummary::ProposeGame { .. }));
    assert!(matches!(result.scheduled[1].operation, OperationSummary::ResolutionSweep));
    assert!(matches!(result.scheduled[2].operation, OperationSummary::ClaimSweep));
    assert!(result.scheduled.iter().all(|scheduled| {
        result.snapshot.active_tasks.iter().all(|active| active.task_id != scheduled.task_id)
    }));
    let tasks = proposer.tasks.lock().await;
    for scheduled in result.scheduled {
        assert_eq!(
            tasks.get(&scheduled.task_id).map(|(_, operation)| operation),
            Some(&scheduled.operation)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sigusr1_requests_terminal_retry() {
    const CHILD_ENV: &str = "KONA_SP1_SIGNAL_TEST_CHILD";
    const CHILD_COMPLETED: &str = "__KONA_SP1_SIGUSR1_TERMINAL_RETRY_CHILD_COMPLETED__";
    if std::env::var_os(CHILD_ENV).is_none() {
        let (_, test_name) =
            concat!(module_path!(), "::", stringify!(sigusr1_requests_terminal_retry))
                .split_once("::")
                .unwrap();
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", test_name, "--nocapture"]).env(CHILD_ENV, "1").kill_on_drop(true);
        let output =
            tokio::time::timeout(Duration::from_secs(10), command.output()).await.unwrap().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(CHILD_COMPLETED),
            "signal subprocess failed or did not complete:\n{}\n{}",
            stdout,
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let mut proposer = proposer_with(test_config(30), Arc::new(ScenarioL1View::new())).await;
    let engine = Arc::new(crate::proposer::tests::RecordingProofEngine::default());
    Arc::get_mut(&mut proposer).unwrap().proof_engine = engine.clone();
    proposer.sync_state().await.unwrap();
    // An unchallenged game exercises recovery without scheduling proof work.
    let mut game = challenged_game(1, 5_000);
    game.proposal_status = ProposalStatus::Unchallenged;
    let address = game.address;
    proposer.state.write().await.games.insert(game.index, game);
    proposer.install_proof_retry_signal().unwrap();
    let status = tokio::process::Command::new("kill")
        .args(["-USR1", &std::process::id().to_string()])
        .status()
        .await
        .unwrap();
    assert!(status.success());
    tokio::time::timeout(Duration::from_secs(1), async {
        while !proposer.proof_retry_requested.load(Ordering::Relaxed) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    for _ in 0..2 {
        let tick = control.tick().await.unwrap();
        assert_eq!(
            *engine.retried.lock(),
            vec![address],
            "one signal authorizes one recovery pass"
        );
        let tasks = tick.scheduled.iter().map(|scheduled| scheduled.task_id).collect::<Vec<_>>();
        control.settle(&tasks).await.unwrap();
    }
    println!("{CHILD_COMPLETED}");
}

#[tokio::test(start_paused = true)]
async fn run_starts_immediately_then_waits_for_fetch_interval() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(600), view.clone()).await;
    let initial_calls = view.latest_head_calls.load(Ordering::Relaxed);
    let started = tokio::time::Instant::now();
    let runner = tokio::spawn(proposer.run());

    // run() reads the head once during startup, then once per cycle.
    view.wait_for_cycles(initial_calls + 2).await;
    assert_eq!(tokio::time::Instant::now(), started);

    tokio::time::advance(Duration::from_secs(600)).await;
    view.wait_for_cycles(initial_calls + 3).await;

    runner.abort();
    assert!(runner.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn finished_tasks_are_replaced_in_the_same_tick() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    proposer.sync_state().await.unwrap();
    let (release_tx, release_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    let completed = insert_task(
        &proposer,
        OperationSummary::ResolutionSweep,
        tokio::spawn(async move {
            let _ = release_rx.await;
            let _ = done_tx.send(());
            Ok(TaskSuccess::Completed)
        }),
    )
    .await;
    let _ = release_tx.send(());
    let _ = done_rx.await;

    let second = control.tick().await.unwrap();
    assert_eq!(second.snapshot.sync_disposition, SyncDisposition::UnchangedConfirmedHead);
    assert_eq!(
        second.snapshot.last_successful_pinned_l1,
        Some(L1BlockRef { hash: B256::ZERO, number: 1, timestamp: 1_000 })
    );
    assert_eq!(
        second.completions.iter().map(|completion| completion.task_id).collect::<Vec<_>>(),
        vec![completed]
    );
    assert!(!second.snapshot.active_tasks.iter().any(|active| active.task_id == completed));
    let replacement = second
        .scheduled
        .iter()
        .find(|scheduled| matches!(scheduled.operation, OperationSummary::ResolutionSweep))
        .expect("the reaped resolution sweep must be replaced in the same cycle");
    assert!(completed < replacement.task_id);
}

#[tokio::test]
async fn failed_sync_leaves_existing_tasks_untouched() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view.clone()).await;
    view.fail_latest_head.store(true, Ordering::Relaxed);
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    let (done_tx, done_rx) = oneshot::channel();
    let completed = insert_task(
        &proposer,
        OperationSummary::ResolutionSweep,
        tokio::spawn(async move {
            let _ = done_tx.send(());
            Ok(TaskSuccess::Completed)
        }),
    )
    .await;
    let _ = done_rx.await;
    let next_id_before = proposer.next_task_id.load(Ordering::Relaxed);

    assert!(matches!(control.tick().await, Err(ScenarioError::Cycle(_))));

    assert!(proposer.tasks.lock().await.contains_key(&completed));
    assert_eq!(proposer.next_task_id.load(Ordering::Relaxed), next_id_before);
}

#[tokio::test]
async fn failed_creation_planning_does_not_stop_other_work() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view.clone()).await;
    proposer.sync_state().await.unwrap();
    proposer.state.write().await.games.insert(U256::ONE, challenged_game(1, 5_000));
    view.fail_respected_game_type.store(true, Ordering::Relaxed);
    let mut control = ScenarioControl::new(proposer, Duration::from_secs(1));

    let result = control.tick().await.unwrap();
    assert!(result.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { purpose: ProvingPurpose::Defense, .. }
    )));
    assert!(
        result
            .scheduled
            .iter()
            .any(|scheduled| { matches!(scheduled.operation, OperationSummary::ResolutionSweep) })
    );
    assert!(
        result
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ClaimSweep))
    );
    assert!(
        !result.scheduled.iter().any(|scheduled| {
            matches!(scheduled.operation, OperationSummary::ProposeGame { .. })
        })
    );
}

#[tokio::test]
async fn failed_defense_planning_does_not_stop_resolution_or_claims() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view.clone()).await;
    proposer.sync_state().await.unwrap();
    {
        let mut state = proposer.state.write().await;
        state.games.insert(U256::ONE, challenged_game(1, 5_000));
        state.games.insert(U256::from(2), challenged_game(2, 6_000));
        state.games.insert(U256::from(3), challenged_game(3, 7_000));
    }
    view.fail_respected_game_type.store(true, Ordering::Relaxed);
    view.fail_game_standing_on.store(2, Ordering::Relaxed);
    let mut control = ScenarioControl::new(proposer, Duration::from_secs(1));

    let result = control.tick().await.unwrap();
    assert_eq!(
        result
            .scheduled
            .iter()
            .filter_map(|scheduled| match scheduled.operation {
                OperationSummary::ProveGame { address, .. } => Some(address),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![challenged_game(1, 5_000).address]
    );
    assert!(
        result
            .scheduled
            .iter()
            .any(|scheduled| { matches!(scheduled.operation, OperationSummary::ResolutionSweep) })
    );
    assert!(
        result
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ClaimSweep))
    );
}

#[tokio::test]
async fn snapshots_are_sorted_and_immutable() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view.clone()).await;
    proposer.sync_state().await.unwrap();
    view.fail_respected_game_type.store(true, Ordering::Relaxed);
    {
        let mut state = proposer.state.write().await;
        state.anchor_game = Some(challenged_game(9, 9_000));
        state.canonical_head_index = Some(U256::from(9));
        state.canonical_head_sequence_number = Some(32_400);
    }
    {
        let mut state = proposer.state.write().await;
        let pending = &mut state.pending_games;
        pending.insert(
            U256::from(7),
            CompactGameSummary {
                factory_index: U256::from(7),
                address: Address::left_padding_from(&[7]),
                parent_index: 6,
                sequence_number: 25_200,
            },
        );
        pending.insert(
            U256::from(3),
            CompactGameSummary {
                factory_index: U256::from(3),
                address: Address::left_padding_from(&[3]),
                parent_index: 2,
                sequence_number: 10_800,
            },
        );
    }
    let claim = ParkedTask::insert(&proposer, OperationSummary::ClaimSweep, "claim sweep").await;
    let resolution =
        ParkedTask::insert(&proposer, OperationSummary::ResolutionSweep, "resolution sweep").await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    claim.record(&mut control).await;
    resolution.record(&mut control).await;

    let result = control.tick().await.unwrap();
    assert_eq!(
        result.snapshot.last_successful_pinned_l1,
        Some(L1BlockRef { hash: B256::ZERO, number: 1, timestamp: 1_000 })
    );
    assert_eq!(result.snapshot.sync_disposition, SyncDisposition::UnchangedConfirmedHead);
    assert_eq!(
        result.snapshot.anchor,
        Some(CompactGameSummary {
            factory_index: U256::from(9),
            address: challenged_game(9, 9_000).address,
            parent_index: u32::MAX,
            sequence_number: 32_400,
        })
    );
    assert_eq!(result.snapshot.canonical_head_index, Some(U256::from(9)));
    assert_eq!(result.snapshot.canonical_head_sequence_number, Some(32_400));
    assert_eq!(
        result.snapshot.pending_games.iter().map(|game| game.factory_index).collect::<Vec<_>>(),
        vec![U256::from(3), U256::from(7)]
    );
    assert_eq!(
        result.snapshot.active_tasks.iter().map(|task| task.task_id).collect::<Vec<_>>(),
        vec![resolution.task_id, claim.task_id]
    );
    let snapshot = result.snapshot.clone();
    {
        let mut state = proposer.state.write().await;
        state.pending_games.clear();
        state.anchor_game = None;
    }
    assert_eq!(result.snapshot, snapshot);
    claim.release();
    resolution.release();
    control.settle(&[claim.task_id, resolution.task_id]).await.unwrap();
}

#[tokio::test]
async fn new_create_and_follow_up_check_have_distinct_task_summaries() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    let proposed = control.tick().await.unwrap();
    assert!(proposed.scheduled.iter().any(|scheduled| {
        matches!(
            scheduled.operation,
            OperationSummary::ProposeGame { sequence_number: 3_600, parent_game_index: u32::MAX }
        )
    }));
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    proposer.sync_state().await.unwrap();
    *proposer.in_flight_creation.lock().await = Some(InFlightCreation {
        root_claim: B256::left_padding_from(&[9]),
        extra_data: vec![1, 2, 3],
        sequence_number: 7_200,
        parent_game_index: 4,
    });
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    let reconciled = control.tick().await.unwrap();
    assert_eq!(
        reconciled.snapshot.in_flight_creation,
        Some(crate::proposer::InFlightCreationSummary {
            sequence_number: 7_200,
            parent_game_index: 4,
        })
    );
    let creation = reconciled
        .scheduled
        .iter()
        .find(|scheduled| matches!(scheduled.operation, OperationSummary::ReconcileCreation { .. }))
        .unwrap();
    assert!(matches!(
        creation.operation,
        OperationSummary::ReconcileCreation { sequence_number: 7_200, parent_game_index: 4 }
    ));
}

#[tokio::test]
async fn settle_reports_each_task_outcome() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    let operation = || OperationSummary::ResolutionSweep;
    let success =
        insert_task(&proposer, operation(), tokio::spawn(async { Ok(TaskSuccess::Completed) }))
            .await;
    let failed =
        insert_task(&proposer, operation(), tokio::spawn(async { anyhow::bail!("worker failed") }))
            .await;
    let terminal = insert_task(
        &proposer,
        OperationSummary::ProveGame {
            factory_index: U256::ONE,
            address: Address::left_padding_from(&[1]),
            purpose: ProvingPurpose::Defense,
        },
        tokio::spawn(async { Ok(TaskSuccess::TerminallyUnprovable) }),
    )
    .await;
    let panicked = insert_task(
        &proposer,
        operation(),
        tokio::spawn(async {
            panic!("worker panic");
            #[allow(unreachable_code)]
            Ok(TaskSuccess::Completed)
        }),
    )
    .await;

    let completions = control.settle(&[panicked, terminal, failed, success]).await.unwrap();
    assert_eq!(
        completions.iter().map(|completion| completion.task_id).collect::<Vec<_>>(),
        vec![success, failed, terminal, panicked]
    );
    assert_eq!(completions[0].outcome, TaskCompletionOutcome::Success);
    assert_eq!(
        completions[1].outcome,
        TaskCompletionOutcome::Failed(TaskFailureClass::ReturnedError("worker failed".into()))
    );
    assert_eq!(completions[2].outcome, TaskCompletionOutcome::TerminallyUnprovable);
    assert!(matches!(
        completions[3].outcome,
        TaskCompletionOutcome::Failed(TaskFailureClass::Panicked)
    ));
}

#[tokio::test]
async fn settle_rejects_unknown_and_finalized_task_ids() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    let success = insert_task(
        &proposer,
        OperationSummary::ResolutionSweep,
        tokio::spawn(async { Ok(TaskSuccess::Completed) }),
    )
    .await;
    control.settle(&[success]).await.unwrap();

    assert_eq!(
        control.settle(&[success]).await.unwrap_err(),
        ScenarioError::AlreadyFinalized { task_id: success }
    );
    let unknown =
        TaskId(NonZeroU64::new(proposer.next_task_id.load(Ordering::Relaxed) + 10).unwrap());
    assert_eq!(
        control.settle(&[unknown]).await.unwrap_err(),
        ScenarioError::UnknownTask { task_id: unknown }
    );
}

#[tokio::test(start_paused = true)]
async fn settlement_timeout_preserves_unfinished_tasks() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let operation = || OperationSummary::ResolutionSweep;
    let completed_before_timeout =
        insert_task(&proposer, operation(), tokio::spawn(async { Ok(TaskSuccess::Completed) }))
            .await;
    let blocked = ParkedTask::insert(&proposer, operation(), "partial settlement barrier").await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_millis(10));
    assert_eq!(
        control.settle(&[completed_before_timeout, blocked.task_id]).await.unwrap_err(),
        ScenarioError::SettlementWatchdog {
            task_ids: vec![completed_before_timeout, blocked.task_id],
            completions: vec![crate::proposer::TaskCompletion {
                task_id: completed_before_timeout,
                class: TaskClass::Resolution,
                target: crate::proposer::OperationTarget::AllGames,
                outcome: TaskCompletionOutcome::Success,
            }],
        }
    );
    assert_eq!(
        control.settle(&[completed_before_timeout]).await.unwrap_err(),
        ScenarioError::AlreadyFinalized { task_id: completed_before_timeout }
    );
    blocked.release();
    assert_eq!(control.settle(&[blocked.task_id]).await.unwrap()[0].task_id, blocked.task_id);
}

#[tokio::test]
async fn task_finishing_during_tick_remains_settleable() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view.clone()).await;
    proposer.sync_state().await.unwrap();
    let task_id = allocate_task_id(&proposer);
    let barrier = NamedBarrier::new("completion barrier");
    let (done_tx, done_rx) = oneshot::channel();
    *view.release_barrier.lock().unwrap() = Some(barrier.clone());
    *view.task_finished.lock().unwrap() = Some(done_rx);
    let task_barrier = barrier.clone();
    insert_allocated_task(
        &proposer,
        task_id,
        OperationSummary::ResolutionSweep,
        tokio::spawn(async move {
            task_barrier.park(task_id).await;
            let _ = done_tx.send(());
            Ok(TaskSuccess::Completed)
        }),
    )
    .await;
    barrier.wait_until_reached().await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    control.record_parked(task_id, &barrier).await.unwrap();

    let result = control.tick().await.unwrap();

    assert!(result.completions.is_empty());
    assert!(proposer.tasks.lock().await.get(&task_id).unwrap().0.is_finished());
    assert_eq!(control.settle(&[task_id]).await.unwrap()[0].task_id, task_id);
    let scheduled = result.scheduled.iter().map(|item| item.task_id).collect::<Vec<_>>();
    let completions = control.settle(&scheduled).await.unwrap();
    assert!(
        completions
            .iter()
            .all(|completion| matches!(&completion.outcome, TaskCompletionOutcome::Success))
    );
}

#[tokio::test]
async fn settlement_rejects_tasks_finalized_by_a_later_tick() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    let (done_tx, done_rx) = oneshot::channel();
    let reaped = insert_task(
        &proposer,
        OperationSummary::ResolutionSweep,
        tokio::spawn(async move {
            let _ = done_tx.send(());
            Ok(TaskSuccess::Completed)
        }),
    )
    .await;
    let _ = done_rx.await;
    assert!(control.tick().await.unwrap().completions.iter().any(|item| item.task_id == reaped));
    assert_eq!(
        control.settle(&[reaped]).await.unwrap_err(),
        ScenarioError::AlreadyFinalized { task_id: reaped }
    );
}

#[tokio::test]
async fn defense_tasks_respect_the_concurrency_limit() {
    let view = Arc::new(ScenarioL1View::new());
    let mut config = test_config(30);
    config.max_concurrent_defense_tasks = NonZeroU64::new(2).unwrap();
    let proposer = proposer_with(config, view).await;
    proposer.sync_state().await.unwrap();
    {
        let mut state = proposer.state.write().await;
        for (index, deadline) in [(1, 5_000), (2, 6_000), (3, 7_000)] {
            state.games.insert(U256::from(index), challenged_game(index, deadline));
        }
    }
    let game_one = challenged_game(1, 5_000);
    let active = ParkedTask::insert(
        &proposer,
        OperationSummary::ProveGame {
            factory_index: game_one.index,
            address: game_one.address,
            purpose: ProvingPurpose::Defense,
        },
        "active defense",
    )
    .await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));
    active.record(&mut control).await;

    let result = control.tick().await.unwrap();
    let proving = result
        .scheduled
        .iter()
        .filter_map(|scheduled| match scheduled.operation {
            OperationSummary::ProveGame { address, .. } => Some(address),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(proving, vec![challenged_game(2, 6_000).address]);
    assert_eq!(
        proposer
            .tasks
            .lock()
            .await
            .values()
            .filter(|(_, operation)| operation.class() == TaskClass::Proving)
            .count(),
        2
    );
    active.release();
    control.settle(&[active.task_id]).await.unwrap();
}

#[tokio::test]
async fn active_create_and_sweeps_are_not_duplicated() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    proposer.sync_state().await.unwrap();
    let creation = ParkedTask::insert(
        &proposer,
        OperationSummary::ReconcileCreation { sequence_number: 9, parent_game_index: 8 },
        "creation",
    )
    .await;
    let resolution =
        ParkedTask::insert(&proposer, OperationSummary::ResolutionSweep, "resolution").await;
    let claim = ParkedTask::insert(&proposer, OperationSummary::ClaimSweep, "claim").await;
    let mut control = ScenarioControl::new(proposer, Duration::from_secs(1));
    creation.record(&mut control).await;
    resolution.record(&mut control).await;
    claim.record(&mut control).await;

    let result = control.tick().await.unwrap();

    assert!(!result.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    assert!(
        !result
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ResolutionSweep))
    );
    assert!(
        !result
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ClaimSweep))
    );
    creation.release();
    resolution.release();
    claim.release();
    control.settle(&[creation.task_id, resolution.task_id, claim.task_id]).await.unwrap();
}

#[tokio::test]
async fn tick_rejects_running_tasks_without_a_reached_barrier() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let running =
        ParkedTask::insert(&proposer, OperationSummary::ResolutionSweep, "resolution barrier")
            .await;
    let mut control = ScenarioControl::new(proposer, Duration::from_secs(1));

    assert_eq!(
        control.tick().await.unwrap_err(),
        ScenarioError::RunningTask { task_id: running.task_id }
    );

    running.release();
    control.settle(&[running.task_id]).await.unwrap();
}

#[tokio::test]
async fn tick_accepts_tasks_parked_at_a_reached_barrier() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let running =
        ParkedTask::insert(&proposer, OperationSummary::ResolutionSweep, "resolution barrier")
            .await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));

    running.record(&mut control).await;
    let parked_tick = control.tick().await.unwrap();
    let scheduled_ids =
        parked_tick.scheduled.iter().map(|scheduled| scheduled.task_id).collect::<Vec<_>>();
    let completions = control.settle(&scheduled_ids).await.unwrap();
    assert!(
        completions
            .iter()
            .all(|completion| matches!(&completion.outcome, TaskCompletionOutcome::Success))
    );
    running.release();
    assert_eq!(control.settle(&[running.task_id]).await.unwrap()[0].task_id, running.task_id);
}

#[tokio::test]
async fn parked_task_must_reach_its_reported_barrier() {
    let view = Arc::new(ScenarioL1View::new());
    let proposer = proposer_with(test_config(30), view).await;
    let running =
        ParkedTask::insert(&proposer, OperationSummary::ResolutionSweep, "resolution barrier")
            .await;
    let mut control = ScenarioControl::new(proposer.clone(), Duration::from_secs(1));

    let mismatched = NamedBarrier::new("different task barrier");
    let mismatched_task =
        TaskId(NonZeroU64::new(proposer.next_task_id.load(Ordering::Relaxed)).unwrap());
    let mismatched_worker = {
        let mismatched = mismatched.clone();
        tokio::spawn(async move { mismatched.park(mismatched_task).await })
    };
    mismatched.wait_until_reached().await;
    assert_eq!(
        control.record_parked(running.task_id, &mismatched).await.unwrap_err(),
        ScenarioError::BarrierTaskMismatch {
            task_id: running.task_id,
            barrier: "different task barrier".into(),
            reached_by: mismatched_task,
        }
    );
    mismatched.release();
    mismatched_worker.await.unwrap();
    let unreached = NamedBarrier::new("not reached");
    unreached.bind_task(running.task_id);
    assert_eq!(
        control.record_parked(running.task_id, &unreached).await.unwrap_err(),
        ScenarioError::BarrierNotReached {
            task_id: running.task_id,
            barrier: "not reached".into(),
        }
    );
    running.release();
    assert_eq!(control.settle(&[running.task_id]).await.unwrap()[0].task_id, running.task_id);
}

#[test]
#[should_panic(expected = "a pre-submit failure cannot reach an after-submission barrier")]
fn after_submission_barrier_rejects_pre_submit_failure() {
    let world = ScenarioWorld::new();
    world.block_action(
        ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX },
        1,
        ActionBarrierPoint::AfterSubmission,
        ActionOutcome::PreSubmitFailure,
        "unreachable barrier",
    );
}

#[tokio::test(start_paused = true)]
async fn barrier_wait_fails_when_the_scripted_attempt_never_reaches_it() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.block_action(
        target.clone(),
        2,
        ActionBarrierPoint::AfterSubmission,
        ActionOutcome::Success,
        "unreached second attempt",
    );
    let mut scenario = ScenarioHarness::new(world, scenario_config()).await.unwrap();
    let result = scenario.tick().await.unwrap();
    let create_id =
        result.task_id_for(|operation| matches!(operation, OperationSummary::ProposeGame { .. }));

    let error = scenario
        .wait_for_action_barrier(create_id, &target, 2, ActionBarrierPoint::AfterSubmission)
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ScenarioError::BarrierWatchdog { barrier } if barrier == "unreached second attempt"
    ));
    scenario.settle_scheduled(&result).await.unwrap();
}

#[tokio::test]
async fn scenario_world_fallback_action_outcome_applies_to_each_game() {
    let world = ScenarioWorld::new();
    let first = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    let second = ScenarioGame::new(1, u32::MAX, 2, ScenarioWorld::default_prestate());
    let first_address = first.address;
    let second_address = second.address;
    let first_target = ActionTarget::Resolve(first.target());
    let second_target = ActionTarget::Resolve(second.target());
    world.add_game(first);
    world.add_game(second);
    world.script_action_fallback(ActionOutcome::PreSubmitFailure);
    let actions = world.action_executor();

    assert!(actions.resolve_game(first_address).await.is_err());
    assert!(actions.resolve_game(second_address).await.is_err());
    assert_eq!(
        world.action_record(&first_target, 1).unwrap().lifecycle,
        ActionLifecycle::PreSubmitFailed
    );
    assert_eq!(
        world.action_record(&second_target, 1).unwrap().lifecycle,
        ActionLifecycle::PreSubmitFailed
    );
}

#[tokio::test]
async fn proof_engine_rejects_inputs_for_a_different_game_address() {
    let world = ScenarioWorld::new();
    let first = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    let second = ScenarioGame::new(1, u32::MAX, 2, ScenarioWorld::default_prestate());
    let first_address = first.address;
    let second_address = second.address;
    world.add_game(first);
    world.add_game(second);
    let first =
        world.observation().games.into_iter().find(|game| game.address == first_address).unwrap();
    let inputs = GameProofInputs {
        l1_head: first.proof_inputs.l1_head,
        l1_head_number: first.proof_inputs.l1_head_number,
        starting_root: first.proof_inputs.starting_root,
        starting_ts: first.proof_inputs.starting_sequence_number,
        root_claim: first.proof_inputs.root_claim,
        claim_ts: first.proof_inputs.sequence_number,
        prestate: first.absolute_prestate,
        prover: ScenarioWorld::proposer_address(),
    };

    let error =
        world.proof_engine().prove(second_address, None, inputs, Vec::new()).await.unwrap_err();

    let error = error.to_string();
    assert!(
        error.starts_with(&format!("proof inputs do not match scenario game {second_address}"))
    );
    assert!(error.contains("expected GameProofInputs"));
    assert!(error.contains("claim_ts: 2"));
    assert!(error.contains("got GameProofInputs"));
    assert!(error.contains("claim_ts: 1"));
    assert!(world.proof_record(&first.target(), 1).is_none());
}

#[tokio::test]
async fn scenario_world_confirmed_action_updates_l1_without_changing_old_blocks_or_clocks() {
    let world = ScenarioWorld::new();
    world.configure_sync_confirmations(2).unwrap();
    world.set_host_time(7_000);
    world.set_horizons(6_000, 5_000);
    let before = world.observation();
    let extra_data = zk_extra_data(u32::MAX, &[0x01]);

    world
        .action_executor()
        .create_game(canonical_super_root(1), extra_data, U256::ONE)
        .await
        .unwrap();

    let after = world.observation();
    assert_eq!(after.latest_l1.number, before.latest_l1.number + NUM_CONFIRMATIONS + 2);
    assert_eq!(after.latest_l1.timestamp, before.latest_l1.timestamp);
    assert_eq!(after.host_time, before.host_time);
    assert_eq!(after.safe_time, before.safe_time);
    assert_eq!(after.finalized_time, before.finalized_time);
    assert_eq!(before.games, Vec::<ScenarioGame>::new());
    assert_eq!(after.games.len(), 1);

    let view = world.l1_view();
    assert_eq!(
        view.latest_game_index(BlockId::number(before.latest_l1.number)).await.unwrap(),
        None
    );
    assert_eq!(
        view.latest_game_index(BlockId::number(after.latest_l1.number - 2)).await.unwrap(),
        Some(U256::ZERO)
    );
}

#[tokio::test]
async fn created_game_resolution_credits_and_claims_initial_bond() {
    let world = ScenarioWorld::new();
    let actions = world.action_executor();
    let init_bond = U256::from(7);
    let root_claim = canonical_super_root(1);
    let extra_data = zk_extra_data(u32::MAX, &[0x01]);

    let receipt = actions.create_game(root_claim, extra_data, init_bond).await.unwrap();
    let game = world.observation().games.into_iter().next().unwrap();
    let target = game.target();
    let registry = game.anchor_state_registry;
    assert_eq!(game.bond.credit, U256::ZERO);
    assert_eq!(game.bond.refund_mode_credit, init_bond);
    assert_eq!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX },
                1,
            )
            .unwrap()
            .inputs,
        ActionInputs::Create {
            root_claim,
            parent_game_index: u32::MAX,
            sequence_number: 1,
            init_bond,
        }
    );

    actions.resolve_game(receipt.game_address).await.unwrap();
    let resolved_observation = world.observation();
    let resolved = resolved_observation.games.into_iter().next().unwrap();
    assert_eq!(resolved.bond.credit, init_bond);
    assert_eq!(resolved.bond.bond_distribution_mode, BondDistributionMode::Undecided);
    assert!(
        !world
            .l1_view()
            .game_lifecycle(receipt.game_address, registry, BlockId::latest())
            .await
            .unwrap()
            .is_finalized
    );

    world.set_latest_l1_time(
        resolved_observation.latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1,
    );
    assert!(world.observation().games[0].finalized);
    assert!(
        world
            .l1_view()
            .game_lifecycle(receipt.game_address, registry, BlockId::latest())
            .await
            .unwrap()
            .is_finalized
    );

    actions.claim_credit(receipt.game_address, ScenarioWorld::proposer_address()).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: receipt.game_address, amount: init_bond }
    );
    let claimed = world.observation().games.into_iter().next().unwrap();
    assert_eq!(claimed.bond.credit, U256::ZERO);
    assert_eq!(claimed.bond.bond_distribution_mode, BondDistributionMode::Normal);
    assert_eq!(claimed.bond.withdrawal_amount, init_bond);
}

#[tokio::test]
async fn blacklisted_created_game_closes_in_refund_mode_and_returns_initial_bond() {
    let world = ScenarioWorld::new();
    let mut game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate())
        .provable_for_resolution();
    game.creator = ScenarioWorld::proposer_address();
    game.standing = GameStanding { blacklisted: true, retired: false };
    let target = game.target();
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let resolution = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&resolution).await.unwrap();
    let resolved = world.observation();
    assert_eq!(resolved.games[0].status, GameStatus::DefenderWins);
    assert_eq!(resolved.games[0].bond.bond_distribution_mode, BondDistributionMode::Undecided);
    assert_eq!(resolved.games[0].bond.credit, U256::from(3));
    assert_eq!(resolved.games[0].bond.refund_mode_credit, U256::from(2));

    world.set_latest_l1_time(resolved.latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1);
    let unlock = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unlock).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target.clone()), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: address, amount: U256::from(2) }
    );
    let unlocked = world.observation();
    assert_eq!(unlocked.games[0].bond.bond_distribution_mode, BondDistributionMode::Refund);
    assert_eq!(unlocked.games[0].bond.credit, U256::ZERO);
    assert_eq!(unlocked.games[0].bond.withdrawal_amount, U256::from(2));

    world.set_latest_l1_time(
        unlocked.latest_l1.timestamp + unlocked.games[0].bond.delay.to::<u64>(),
    );
    let payout = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&payout).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target), 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game: address, amount: U256::from(2) }
    );
}

#[tokio::test]
async fn scenario_world_clocks_move_independently() {
    let world = ScenarioWorld::new();
    let initial = world.observation();
    world.mine_block();
    world.mine_block();
    world.set_host_time(9_000);
    world.set_safe_time(8_000);
    world.set_finalized_time(7_000);
    world.set_latest_l1_time(6_000);

    let current = world.observation();
    let pinned = world.l1_view().block_ref(current.latest_l1.number - 2).await.unwrap().unwrap();
    assert_eq!(pinned.timestamp, initial.latest_l1.timestamp);
    assert_eq!(current.latest_l1.timestamp, 6_000);
    assert_eq!(current.host_time, 9_000);
    assert_eq!(current.safe_time, 8_000);
    assert_eq!(current.finalized_time, 7_000);
}

#[tokio::test]
async fn confirming_a_later_nonce_first_includes_timed_out_lower_nonces() {
    let world = ScenarioWorld::new();
    let existing =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).challenged();
    let existing_address = existing.address;
    let resolve_target = ActionTarget::Resolve(existing.target());
    world.add_game(existing);
    let create_target = ActionTarget::Create { sequence_number: 2, parent_game_index: u32::MAX };
    world.script_action(create_target.clone(), 1, ActionOutcome::Timeout);
    let actions = world.action_executor();
    let extra_data = zk_extra_data(u32::MAX, &[0x01]);

    assert!(actions.create_game(canonical_super_root(2), extra_data, U256::ONE).await.is_err());
    assert_eq!(world.observation().nonce, NonceState { pending: 1, latest: 0 });

    actions.resolve_game(existing_address).await.unwrap();

    let observation = world.observation();
    assert_eq!(observation.nonce, NonceState { pending: 2, latest: 2 });
    assert!(observation.pending_transactions.is_empty());
    assert_eq!(observation.games.len(), 2);
    assert_eq!(
        world.action_record(&create_target, 1).unwrap().lifecycle,
        ActionLifecycle::IncludedLate
    );
    assert_eq!(
        world.action_record(&resolve_target, 1).unwrap().lifecycle,
        ActionLifecycle::Confirmed
    );
}

#[tokio::test]
async fn replacing_a_dropped_nonce_assigns_create_indices_in_inclusion_order() {
    let world = ScenarioWorld::new();
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();
    let first_target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    let queued_target = ActionTarget::Create { sequence_number: 2, parent_game_index: u32::MAX };
    world.script_action(first_target.clone(), 1, ActionOutcome::Timeout);
    world.script_action(queued_target.clone(), 1, ActionOutcome::Timeout);
    let actions = world.action_executor();
    let extra_data = zk_extra_data(u32::MAX, &[0x01]);

    assert!(
        actions.create_game(canonical_super_root(1), extra_data.clone(), U256::ONE).await.is_err()
    );
    assert!(
        actions.create_game(canonical_super_root(2), extra_data.clone(), U256::ONE).await.is_err()
    );
    scenario.drop_transaction(&first_target, 1).unwrap();

    let replacement =
        actions.create_game(canonical_super_root(3), extra_data, U256::ONE).await.unwrap();
    scenario.include_transaction(&queued_target, 1, InclusionDepth::LatestOnly).unwrap();

    let observation = world.observation();
    assert_eq!(observation.nonce, NonceState { pending: 2, latest: 2 });
    assert!(observation.pending_transactions.is_empty());
    assert_eq!(observation.games.len(), 2);
    assert_eq!(observation.games[0].factory_index, U256::ZERO);
    assert_eq!(observation.games[0].root_claim, canonical_super_root(3));
    assert_eq!(observation.games[0].address, replacement.game_address);
    assert_eq!(observation.games[1].factory_index, U256::ONE);
    assert_eq!(observation.games[1].root_claim, canonical_super_root(2));
    assert!(matches!(
        world.action_record(&queued_target, 1).unwrap().effect,
        CommittedEffect::Created { factory_index, .. } if factory_index == U256::ONE
    ));
}

#[tokio::test]
async fn blocked_creation_stays_single_until_its_task_is_released() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.block_action(
        target.clone(),
        1,
        ActionBarrierPoint::AfterSubmission,
        ActionOutcome::Success,
        "create submitted",
    );
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let first = scenario.tick().await.unwrap();
    let create_id =
        first.task_id_for(|operation| matches!(operation, OperationSummary::ProposeGame { .. }));
    assert_eq!(create_id.get(), 1);
    scenario
        .wait_for_action_barrier(create_id, &target, 1, ActionBarrierPoint::AfterSubmission)
        .await
        .unwrap();
    let submitted = world.observation();
    assert_eq!(submitted.nonce, NonceState { pending: 1, latest: 0 });
    assert!(submitted.games.is_empty());
    assert_eq!(
        submitted.pending_transactions,
        vec![PendingTransactionObservation { target: target.clone(), attempt: 1, nonce: 0 }]
    );
    let submitted_record = world.action_record(&target, 1).unwrap();
    assert_eq!(
        submitted_record.inputs,
        ActionInputs::Create {
            root_claim: canonical_super_root(1),
            parent_game_index: u32::MAX,
            sequence_number: 1,
            init_bond: U256::ONE,
        }
    );
    assert_eq!(submitted_record.lifecycle, ActionLifecycle::Submitted);
    assert!(submitted_record.transaction_hash.is_some());
    assert_eq!(submitted_record.effect, CommittedEffect::None);
    scenario.settle(&first.task_ids_except(create_id)).await.unwrap();

    let blocked = scenario.tick().await.unwrap();
    assert!(blocked.snapshot.active_tasks.iter().any(|task| task.task_id == create_id));
    assert!(!blocked.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    scenario.settle_scheduled(&blocked).await.unwrap();

    scenario.release_action_barrier(&target, 1, ActionBarrierPoint::AfterSubmission).unwrap();
    scenario.settle(&[create_id]).await.unwrap();
    let confirmed = world.observation();
    assert_eq!(confirmed.nonce, NonceState { pending: 1, latest: 1 });
    assert!(confirmed.pending_transactions.is_empty());
    assert_eq!(confirmed.games.len(), 1);
    let confirmed_record = world.action_record(&target, 1).unwrap();
    assert_eq!(confirmed_record.lifecycle, ActionLifecycle::Confirmed);
    assert!(matches!(
        confirmed_record.effect,
        CommittedEffect::Created { factory_index, .. } if factory_index == U256::ZERO
    ));
}

#[tokio::test]
async fn collision_advanced_creation_barrier_binds_to_its_original_task() {
    let world = ScenarioWorld::new();
    // A lost game at the planned uuid cannot be adopted, so creation walks one second past it.
    let mut lost =
        ScenarioGame::new(0, u32::MAX, 2, ScenarioWorld::default_prestate()).challenged();
    lost.status = GameStatus::ChallengerWins;
    world.add_game(lost);
    world.set_horizons(3, 3);
    let target = ActionTarget::Create { sequence_number: 3, parent_game_index: u32::MAX };
    world.block_action(
        target.clone(),
        1,
        ActionBarrierPoint::AfterSubmission,
        ActionOutcome::Success,
        "collision-advanced create",
    );
    let mut config = scenario_config();
    config.proposal_interval_seconds = 2;
    config.sync_l1_confirmations = 1;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let first = scenario.tick().await.unwrap();
    let create_id = first.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProposeGame { sequence_number: 2, parent_game_index: u32::MAX }
        )
    });
    scenario
        .wait_for_action_barrier(create_id, &target, 1, ActionBarrierPoint::AfterSubmission)
        .await
        .unwrap();
    scenario.settle(&first.task_ids_except(create_id)).await.unwrap();

    let parked = scenario.tick().await.unwrap();
    assert!(parked.snapshot.active_tasks.iter().any(|task| task.task_id == create_id));
    scenario.settle_scheduled(&parked).await.unwrap();

    scenario.release_action_barrier(&target, 1, ActionBarrierPoint::AfterSubmission).unwrap();
    scenario.settle(&[create_id]).await.unwrap();
    assert_eq!(world.action_record(&target, 1).unwrap().lifecycle, ActionLifecycle::Confirmed);
}

#[tokio::test]
async fn manual_transaction_updates_reject_an_active_submission() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.block_action(
        target.clone(),
        1,
        ActionBarrierPoint::AfterSubmission,
        ActionOutcome::Revert,
        "active reverted create",
    );
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let result = scenario.tick().await.unwrap();
    let create_id =
        result.task_id_for(|operation| matches!(operation, OperationSummary::ProposeGame { .. }));
    scenario
        .wait_for_action_barrier(create_id, &target, 1, ActionBarrierPoint::AfterSubmission)
        .await
        .unwrap();
    assert!(
        scenario
            .include_transaction(&target, 1, InclusionDepth::LatestOnly)
            .unwrap_err()
            .to_string()
            .contains("is Submitted")
    );
    assert!(
        scenario.drop_transaction(&target, 1).unwrap_err().to_string().contains("is Submitted")
    );
    assert_eq!(world.action_record(&target, 1).unwrap().lifecycle, ActionLifecycle::Submitted);
    assert_eq!(world.observation().pending_transactions.len(), 1);
    assert!(world.observation().games.is_empty());
    scenario.settle(&result.task_ids_except(create_id)).await.unwrap();

    scenario.release_action_barrier(&target, 1, ActionBarrierPoint::AfterSubmission).unwrap();
    scenario.settle(&[create_id]).await.unwrap();
    assert_eq!(world.action_record(&target, 1).unwrap().lifecycle, ActionLifecycle::Reverted);
    assert!(world.observation().pending_transactions.is_empty());
    assert!(world.observation().games.is_empty());
}

#[tokio::test]
async fn blocked_proof_uses_one_slot_without_blocking_another_game() {
    let world = ScenarioWorld::new();
    let mut first_game =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned().challenged();
    first_game.deadline = 5_000;
    let first_target = first_game.target();
    world.add_game(first_game);
    world.set_horizons(1, 1);
    world.block_proof(first_target.clone(), 1, ProofOutcome::Success, "first proof");
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let first = scenario.tick().await.unwrap();
    let first_id = first.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProveGame { address, .. } if *address == first_target.address
        )
    });
    assert_eq!(first_id.get(), 1);
    scenario.wait_for_proof_barrier(first_id, &first_target, 1).await.unwrap();
    scenario.settle(&first.task_ids_except(first_id)).await.unwrap();

    let mut second_game =
        ScenarioGame::new(1, 0, 2, ScenarioWorld::default_prestate()).owned().challenged();
    second_game.deadline = 6_000;
    let second_target = second_game.target();
    world.add_game(second_game);
    world.set_horizons(2, 2);
    let second = scenario.tick().await.unwrap();
    assert!(second.snapshot.active_tasks.iter().any(|task| task.task_id == first_id));
    assert!(!second.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == first_target.address
    )));
    let second_id = second.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProveGame { address, .. } if *address == second_target.address
        )
    });
    scenario.settle_scheduled(&second).await.unwrap();
    assert_eq!(world.proof_record(&second_target, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);

    scenario.release_proof_barrier(&first_target, 1).unwrap();
    scenario.settle(&[first_id]).await.unwrap();
    assert_eq!(world.proof_record(&first_target, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);
    assert!(world.action_record(&ActionTarget::Prove(first_target), 1).is_some());
    assert!(world.action_record(&ActionTarget::Prove(second_target), 1).is_some());
    assert!(second_id > first_id);
}

#[tokio::test]
async fn one_submission_finishes_before_the_next_one_starts() {
    let world = ScenarioWorld::new();
    let game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let game_target = game.target();
    world.add_game(game);
    world.set_horizons(2, 2);
    let create = ActionTarget::Create { sequence_number: 2, parent_game_index: 0 };
    let resolve = ActionTarget::Resolve(game_target);
    world.block_action(
        create.clone(),
        1,
        ActionBarrierPoint::AfterSubmission,
        ActionOutcome::Success,
        "create owns signer",
    );
    world.block_action(
        resolve.clone(),
        1,
        ActionBarrierPoint::BeforeSigner,
        ActionOutcome::Success,
        "resolve before signer",
    );
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let result = scenario.tick().await.unwrap();
    let create_id =
        result.task_id_for(|operation| matches!(operation, OperationSummary::ProposeGame { .. }));
    let resolve_id =
        result.task_id_for(|operation| matches!(operation, OperationSummary::ResolutionSweep));
    scenario
        .wait_for_action_barrier(resolve_id, &resolve, 1, ActionBarrierPoint::BeforeSigner)
        .await
        .unwrap();
    scenario
        .wait_for_action_barrier(create_id, &create, 1, ActionBarrierPoint::AfterSubmission)
        .await
        .unwrap();
    scenario.release_action_barrier(&resolve, 1, ActionBarrierPoint::BeforeSigner).unwrap();
    world.wait_for_signer_attempt(&resolve, 1).await.unwrap();
    assert!(world.action_record(&resolve, 1).is_none());

    scenario.release_action_barrier(&create, 1, ActionBarrierPoint::AfterSubmission).unwrap();
    assert_eq!(
        scenario.settle(&[create_id]).await.unwrap()[0].outcome,
        TaskCompletionOutcome::Success
    );
    assert_eq!(
        scenario.settle(&[resolve_id]).await.unwrap()[0].outcome,
        TaskCompletionOutcome::Success
    );
    let remaining = result
        .scheduled
        .iter()
        .map(|scheduled| scheduled.task_id)
        .filter(|task_id| *task_id != create_id && *task_id != resolve_id)
        .collect::<Vec<_>>();
    assert!(
        scenario
            .settle(&remaining)
            .await
            .unwrap()
            .iter()
            .all(|completion| completion.outcome == TaskCompletionOutcome::Success)
    );
    assert_eq!(world.action_record(&resolve, 1).unwrap().lifecycle, ActionLifecycle::Confirmed);
}

#[tokio::test]
async fn failed_create_before_submission_allows_a_later_create_without_consuming_a_nonce() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.script_action(target.clone(), 1, ActionOutcome::PreSubmitFailure);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let failed = scenario.tick().await.unwrap();
    let create_id =
        failed.task_id_for(|operation| matches!(operation, OperationSummary::ProposeGame { .. }));
    scenario.settle_scheduled(&failed).await.unwrap();
    assert_eq!(create_id.get(), 1);
    assert_eq!(world.observation().nonce, NonceState { pending: 0, latest: 0 });
    assert!(world.observation().games.is_empty());
    assert_eq!(
        world.action_record(&target, 1).unwrap().lifecycle,
        ActionLifecycle::PreSubmitFailed
    );

    let follow_up = scenario.tick().await.unwrap();
    assert!(follow_up.snapshot.in_flight_creation.is_some());
    assert!(follow_up.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ReconcileCreation { .. }
    )));
    assert!(
        !follow_up
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&follow_up).await.unwrap();

    world.set_horizons(0, 0);
    let ready = scenario.tick().await.unwrap();
    assert!(ready.snapshot.in_flight_creation.is_none());
    scenario.settle_scheduled(&ready).await.unwrap();

    world.set_horizons(1, 1);
    let later = scenario.tick().await.unwrap();
    assert!(later.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 1, parent_game_index: u32::MAX }
    )));
    scenario.settle_scheduled(&later).await.unwrap();
    assert_eq!(world.action_record(&target, 2).unwrap().lifecycle, ActionLifecycle::Confirmed);
    assert_eq!(world.observation().games.len(), 1);
}

#[tokio::test]
async fn creation_uses_an_available_root_at_the_current_l1_frontier() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    world.script_superroot(
        1,
        1,
        SuperRootOutcome::Root { root: canonical_super_root(1), current_l1: 1, required_l1: 1 },
    );
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let result = scenario.tick().await.unwrap();
    assert!(result.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 1, parent_game_index: u32::MAX }
    )));
    scenario.settle_scheduled(&result).await.unwrap();
    assert_eq!(world.action_record(&target, 1).unwrap().lifecycle, ActionLifecycle::Confirmed);
    assert_eq!(
        world
            .superroot_journal()
            .iter()
            .filter(|record| {
                record.kind == SuperRootQueryKind::AtTimestamp && record.requested_timestamp == 1
            })
            .map(|record| record.outcome.clone())
            .collect::<Vec<_>>(),
        vec![SuperRootQueryOutcome::Untrusted(canonical_super_root(1))]
    );
}

#[tokio::test]
async fn reverted_create_consumes_a_nonce_without_creating_a_game() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.script_action(target.clone(), 1, ActionOutcome::Revert);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let result = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&result).await.unwrap();
    let observation = world.observation();
    assert_eq!(observation.nonce, NonceState { pending: 1, latest: 1 });
    assert!(observation.games.is_empty());
    assert_eq!(world.action_record(&target, 1).unwrap().lifecycle, ActionLifecycle::Reverted);
    world.set_horizons(0, 0);
    let next = scenario.tick().await.unwrap();
    assert!(next.snapshot.in_flight_creation.is_none());
    scenario.settle_scheduled(&next).await.unwrap();
}

#[tokio::test]
async fn timed_out_create_that_lands_late_is_not_duplicated() {
    let world = ScenarioWorld::new();
    world.mine_block();
    world.mine_block();
    world.set_horizons(1, 1);
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.script_action(target.clone(), 1, ActionOutcome::Timeout);
    let mut config = scenario_config();
    config.sync_l1_confirmations = 2;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let timed_out = scenario.tick().await.unwrap();
    assert_eq!(timed_out.snapshot.sync_disposition, SyncDisposition::Advanced);
    assert_eq!(timed_out.snapshot.last_successful_pinned_l1.unwrap().number, 10);
    scenario.settle_scheduled(&timed_out).await.unwrap();
    assert_eq!(world.observation().nonce, NonceState { pending: 1, latest: 0 });
    assert!(world.observation().games.is_empty());
    assert_eq!(
        world.observation().pending_transactions,
        vec![PendingTransactionObservation { target: target.clone(), attempt: 1, nonce: 0 }]
    );
    assert_eq!(world.action_record(&target, 1).unwrap().lifecycle, ActionLifecycle::TimedOut);

    let held = scenario.tick().await.unwrap();
    assert_eq!(held.snapshot.sync_disposition, SyncDisposition::UnchangedConfirmedHead);
    assert_eq!(held.snapshot.last_successful_pinned_l1.unwrap().number, 10);
    assert!(held.snapshot.in_flight_creation.is_some());
    scenario.settle_scheduled(&held).await.unwrap();
    scenario.include_transaction(&target, 1, InclusionDepth::LatestOnly).unwrap();
    assert_eq!(world.action_record(&target, 1).unwrap().lifecycle, ActionLifecycle::IncludedLate);
    let included = world.observation();
    assert_eq!(included.nonce, NonceState { pending: 1, latest: 1 });
    assert!(included.pending_transactions.is_empty());
    assert_eq!(included.games.len(), 1);
    let adopted = scenario.tick().await.unwrap();
    assert_eq!(adopted.snapshot.sync_disposition, SyncDisposition::Advanced);
    let adopted_pin = adopted.snapshot.last_successful_pinned_l1.unwrap();
    assert_eq!(adopted_pin.number, 11);
    let view = world.l1_view();
    assert_eq!(view.latest_game_index(BlockId::number(adopted_pin.number)).await.unwrap(), None);
    assert_eq!(
        view.latest_game_index(BlockId::number(included.latest_l1.number)).await.unwrap(),
        Some(U256::ZERO)
    );
    assert!(adopted.snapshot.in_flight_creation.is_some());
    assert!(
        !adopted
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&adopted).await.unwrap();
    let learned = scenario.tick().await.unwrap();
    assert!(learned.snapshot.in_flight_creation.is_none());
    assert!(
        !learned
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&learned).await.unwrap();
}

#[tokio::test]
async fn dropped_create_does_not_block_a_later_create() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    let target = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.script_action(target.clone(), 1, ActionOutcome::Timeout);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let timed_out = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&timed_out).await.unwrap();
    assert_eq!(
        world.observation().pending_transactions,
        vec![PendingTransactionObservation { target: target.clone(), attempt: 1, nonce: 0 }]
    );
    scenario.drop_transaction(&target, 1).unwrap();
    let dropped = world.observation();
    assert_eq!(dropped.nonce, NonceState { pending: 0, latest: 0 });
    assert!(dropped.pending_transactions.is_empty());
    let dropped_record = world.action_record(&target, 1).unwrap();
    assert_eq!(dropped_record.lifecycle, ActionLifecycle::Dropped);
    assert_eq!(dropped_record.effect, CommittedEffect::None);

    let follow_up = scenario.tick().await.unwrap();
    assert!(follow_up.snapshot.in_flight_creation.is_some());
    scenario.settle_scheduled(&follow_up).await.unwrap();
    world.set_horizons(0, 0);
    let ready = scenario.tick().await.unwrap();
    assert!(ready.snapshot.in_flight_creation.is_none());
    assert!(world.observation().games.is_empty());
    scenario.settle_scheduled(&ready).await.unwrap();

    world.set_horizons(1, 1);
    let later = scenario.tick().await.unwrap();
    assert!(later.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 1, parent_game_index: u32::MAX }
    )));
    scenario.settle_scheduled(&later).await.unwrap();
    let replacement = world.action_record(&target, 2).unwrap();
    assert_eq!(replacement.lifecycle, ActionLifecycle::Confirmed);
    assert_eq!(
        replacement.inputs,
        ActionInputs::Create {
            root_claim: canonical_super_root(1),
            parent_game_index: u32::MAX,
            sequence_number: 1,
            init_bond: U256::ONE,
        }
    );
    assert!(matches!(
        replacement.effect,
        CommittedEffect::Created { factory_index, .. } if factory_index == U256::ZERO
    ));
    let observation = world.observation();
    assert!(observation.pending_transactions.is_empty());
    assert_eq!(observation.games.len(), 1);
    assert_eq!(observation.games[0].factory_index, U256::ZERO);
}

#[tokio::test]
async fn failed_proofs_are_retried_without_blocking_other_games() {
    let world = ScenarioWorld::new();
    let games = (0..3)
        .map(|index| {
            let mut game =
                ScenarioGame::new(index, u32::MAX, index + 1, ScenarioWorld::default_prestate())
                    .owned()
                    .challenged();
            game.deadline = 5_000 + index;
            game
        })
        .collect::<Vec<_>>();
    let failed = games[0].target();
    let panicked = games[1].target();
    let succeeded = games[2].target();
    for game in games {
        world.add_game(game);
    }
    world.set_horizons(3, 3);
    world.script_next_proof(failed.clone(), ProofOutcome::Failure);
    world.script_proof(panicked.clone(), 1, ProofOutcome::Panic);
    world.script_proof_fallback(ProofOutcome::Success);
    let mut config = scenario_config();
    config.max_concurrent_defense_tasks = NonZeroU64::new(3).unwrap();
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let first = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&first).await.unwrap();
    assert_eq!(world.proof_record(&failed, 1).unwrap().lifecycle, ProofLifecycle::Failed);
    assert_eq!(world.proof_record(&panicked, 1).unwrap().lifecycle, ProofLifecycle::Panicked);
    assert_eq!(world.proof_record(&succeeded, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);
    assert!(world.action_record(&ActionTarget::Prove(failed.clone()), 1).is_none());
    assert!(world.action_record(&ActionTarget::Prove(panicked.clone()), 1).is_none());
    assert_eq!(
        world.action_record(&ActionTarget::Prove(succeeded.clone()), 1).unwrap().effect,
        CommittedEffect::Proven { game: succeeded.address }
    );

    let retry = scenario.tick().await.unwrap();
    assert!(retry.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == failed.address
    )));
    assert!(retry.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == panicked.address
    )));
    scenario.settle_scheduled(&retry).await.unwrap();
    assert_eq!(world.proof_record(&failed, 2).unwrap().lifecycle, ProofLifecycle::Succeeded);
    assert_eq!(world.proof_record(&panicked, 2).unwrap().lifecycle, ProofLifecycle::Succeeded);
}

#[tokio::test]
async fn failed_resolution_does_not_stop_other_games() {
    let world = ScenarioWorld::new();
    let failed_game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let succeeded_game = ScenarioGame::new(1, u32::MAX, 2, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let failed = ActionTarget::Resolve(failed_game.target());
    let succeeded = ActionTarget::Resolve(succeeded_game.target());
    let succeeded_address = succeeded_game.address;
    world.add_game(failed_game);
    world.add_game(succeeded_game);
    world.set_horizons(2, 2);
    world.script_action(failed.clone(), 1, ActionOutcome::PreSubmitFailure);
    world.script_action_fallback(ActionOutcome::Success);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let result = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&result).await.unwrap();
    assert_eq!(
        world.action_record(&failed, 1).unwrap().lifecycle,
        ActionLifecycle::PreSubmitFailed
    );
    assert_eq!(
        world.action_record(&succeeded, 1).unwrap().effect,
        CommittedEffect::Resolved { game: succeeded_address }
    );
}

#[tokio::test]
async fn foreign_game_proven_by_the_signer_is_claimed_after_a_third_party_resolves_it() {
    let world = ScenarioWorld::new();
    let game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate())
        .provable_for_resolution();
    let target = game.target();
    let claim = ActionTarget::ClaimCredit(target.clone());
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let unresolved = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unresolved).await.unwrap();
    assert!(world.action_record(&ActionTarget::Resolve(target.clone()), 1).is_none());

    // The creator resolves its game: the signer, as prover, is owed the challenger bond.
    world.update_game(&target, |game| {
        game.status = GameStatus::DefenderWins;
        game.proposal_status = ProposalStatus::Resolved;
        game.bond.credit = U256::ONE;
    });
    let waiting = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&waiting).await.unwrap();
    assert!(world.action_record(&claim, 1).is_none());

    world.update_game(&target, |game| game.finalized = true);
    let unlock = scenario.tick().await.unwrap();
    assert!(
        unlock
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ClaimSweep))
    );
    scenario.settle_scheduled(&unlock).await.unwrap();
    assert_eq!(
        world.action_record(&claim, 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: address, amount: U256::ONE }
    );

    let unlocked = world.observation();
    world.set_latest_l1_time(
        unlocked.latest_l1.timestamp + unlocked.games[0].bond.delay.to::<u64>(),
    );
    let payout = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&payout).await.unwrap();
    assert_eq!(
        world.action_record(&claim, 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game: address, amount: U256::ONE }
    );
}

#[tokio::test]
async fn failed_claim_does_not_stop_other_games() {
    let world = ScenarioWorld::new();
    let failed_game =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).claimable(10);
    let succeeded_game =
        ScenarioGame::new(1, u32::MAX, 2, ScenarioWorld::default_prestate()).claimable(20);
    let failed = ActionTarget::ClaimCredit(failed_game.target());
    let succeeded = ActionTarget::ClaimCredit(succeeded_game.target());
    world.add_game(failed_game);
    world.add_game(succeeded_game);
    world.set_horizons(2, 2);
    world.script_action(failed.clone(), 1, ActionOutcome::PreSubmitFailure);
    world.script_action_fallback(ActionOutcome::Success);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let result = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&result).await.unwrap();
    assert_eq!(
        world.action_record(&failed, 1).unwrap().lifecycle,
        ActionLifecycle::PreSubmitFailed
    );
    assert_eq!(world.action_record(&succeeded, 1).unwrap().lifecycle, ActionLifecycle::Confirmed);
}

#[tokio::test]
async fn claim_success_unlocks_then_pays_out() {
    let world = ScenarioWorld::new();
    let game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).claimable(20);
    let target = ActionTarget::ClaimCredit(game.target());
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let unlock = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unlock).await.unwrap();
    assert_eq!(
        world.action_record(&target, 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: address, amount: U256::from(20) }
    );

    world.set_latest_l1_time(world.observation().latest_l1.timestamp + 20);
    let payout = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&payout).await.unwrap();
    assert_eq!(
        world.action_record(&target, 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game: address, amount: U256::from(20) }
    );
}

#[tokio::test(start_paused = true)]
async fn initialization_sets_proving_duration_and_returns_failures_immediately() {
    let world = ScenarioWorld::new();
    let before = tokio::time::Instant::now();
    let scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();
    assert_eq!(scenario.max_prove_duration(), Some(DEFAULT_MAX_DURATION));
    assert_eq!(tokio::time::Instant::now(), before);

    let conflicting_world = ScenarioWorld::new();
    conflicting_world.configure_sync_confirmations(2).unwrap();
    let error = match ScenarioHarness::new(conflicting_world, scenario_config()).await {
        Ok(_) => panic!("conflicting sync-confirmation configuration should fail"),
        Err(error) => error,
    };
    assert_eq!(
        error,
        ScenarioError::Initialization(
            "scenario sync confirmations already configured as 2, cannot reconfigure as 0".into()
        )
    );

    let failing_world = ScenarioWorld::new();
    failing_world.clear_anchor_root();
    let before_failure = tokio::time::Instant::now();
    assert!(matches!(
        ScenarioHarness::new(failing_world, scenario_config()).await,
        Err(ScenarioError::Initialization(_))
    ));
    assert_eq!(tokio::time::Instant::now(), before_failure);
}

#[tokio::test]
async fn publishing_a_rotated_prestate_enables_defense_on_the_next_tick() {
    let world = ScenarioWorld::new();
    let rotated = B256::repeat_byte(0x33);
    world.rotate_registered_prestate(rotated, 7_200);
    let mut game = ScenarioGame::new(0, u32::MAX, 1, rotated).owned().challenged();
    game.deadline = 5_000;
    let target = game.target();
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();
    assert_eq!(scenario.max_prove_duration(), Some(7_200));

    let missing = scenario.tick().await.unwrap();
    assert!(!missing.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == target.address
    )));
    scenario.settle_scheduled(&missing).await.unwrap();

    world.publish_prestate(rotated);
    let recovered = scenario.tick().await.unwrap();
    assert!(recovered.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == target.address
    )));
    scenario.settle_scheduled(&recovered).await.unwrap();
    assert_eq!(world.proof_record(&target, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);
}

/// Rotating the registered prestate does not stop defense of an owned game created on the old
/// one while its artifacts stay published; a foreign game on the old prestate is still not proven.
#[tokio::test]
async fn owned_game_on_a_rotated_out_prestate_is_still_defended() {
    let world = ScenarioWorld::new();
    let old = ScenarioWorld::default_prestate();
    let mut owned = ScenarioGame::new(0, u32::MAX, 1, old).owned().challenged();
    owned.deadline = 5_000;
    let owned_address = owned.address;
    let mut foreign = ScenarioGame::new(1, u32::MAX, 2, old).challenged();
    foreign.deadline = 5_000;
    world.add_game(owned);
    world.add_game(foreign);
    let rotated = B256::repeat_byte(0x33);
    world.rotate_registered_prestate(rotated, 7_200);
    world.publish_prestate(rotated);
    world.set_horizons(2, 2);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    let proofs = tick
        .scheduled
        .iter()
        .filter_map(|scheduled| match scheduled.operation {
            OperationSummary::ProveGame { address, purpose, .. } => Some((address, purpose)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(proofs, vec![(owned_address, ProvingPurpose::Defense)]);
}

/// A game that resolved `DefenderWins` cannot lose anymore, so an ancestor below it that is
/// still pending (here, super-root data a restarted node cannot fetch) does not stop the
/// defense of our challenged game above it.
#[tokio::test]
async fn pending_ancestor_below_a_won_link_does_not_block_defense() {
    let world = ScenarioWorld::new();
    let old = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    let old_address = old.address;
    world.add_game(old);
    let mut won = ScenarioGame::new(1, 0, 2, ScenarioWorld::default_prestate()).owned();
    won.status = GameStatus::DefenderWins;
    won.proposal_status = ProposalStatus::Resolved;
    world.add_game(won);
    let tip = ScenarioGame::new(2, 1, 3, ScenarioWorld::default_prestate()).owned().challenged();
    let tip_target = tip.target();
    world.add_game(tip);
    world.script_next_superroot(1, SuperRootOutcome::TransportFailure);
    world.set_horizons(3, 3);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    assert!(tick.snapshot.pending_games.iter().any(|game| game.address == old_address));
    tick.task_id_for(|operation| {
        matches!(operation, OperationSummary::ProveGame {
            address, purpose: ProvingPurpose::Defense, ..
        } if *address == tip_target.address)
    });
    scenario.settle_scheduled(&tick).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::Prove(tip_target.clone()), 1).unwrap().effect,
        CommittedEffect::Proven { game: tip_target.address }
    );
}

fn add_hourly_stall_history(
    world: &ScenarioWorld,
    challenged_head: bool,
    owned_history: bool,
) -> (GameTarget, Vec<GameTarget>) {
    let mut head = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    if challenged_head {
        head.proposal_status = ProposalStatus::Challenged;
    }
    let head_target = head.target();
    world.add_game(head);

    let mut history = Vec::new();
    for hour in 1..=24 {
        let mut game =
            ScenarioGame::new(hour, hour as u32 - 1, 1 + hour * 3_600, B256::repeat_byte(0x44));
        if owned_history {
            game = game.owned();
        }
        history.push(game.target());
        world.add_game(game);
    }
    world.set_horizons(1, 1);
    (head_target, history)
}

#[tokio::test]
async fn frozen_horizon_keeps_twenty_four_hourly_owned_games_pending() {
    let world = ScenarioWorld::new();
    let (head, history) = add_hourly_stall_history(&world, false, true);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 3_600;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let stalled = scenario.tick().await.unwrap();

    assert_eq!(stalled.snapshot.canonical_head_index, Some(head.factory_index));
    assert_eq!(stalled.snapshot.canonical_head_sequence_number, Some(1));
    assert_eq!(stalled.snapshot.pending_games.len(), 24);
    assert_eq!(
        stalled.snapshot.pending_games.iter().map(|game| game.factory_index).collect::<Vec<_>>(),
        history.iter().map(|game| game.factory_index).collect::<Vec<_>>()
    );
    assert!(!stalled.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    scenario.settle_scheduled(&stalled).await.unwrap();

    assert!(world.superroot_journal().iter().any(|record| {
        record.kind == SuperRootQueryKind::ProposalHorizon &&
            record.requested_timestamp == world.observation().host_time &&
            record.safe_timestamp == 1 &&
            record.finalized_timestamp == 1 &&
            record.outcome == SuperRootQueryOutcome::Horizon
    }));
    assert!(world.action_records().iter().all(|record| !matches!(
        record.target,
        ActionTarget::Create { sequence_number, .. } if sequence_number > 1
    )));
}

#[tokio::test]
async fn creation_stall_does_not_starve_defense_of_an_older_owned_game() {
    let world = ScenarioWorld::new();
    let (head, _) = add_hourly_stall_history(&world, true, true);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 3_600;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let stalled = scenario.tick().await.unwrap();

    assert_eq!(stalled.snapshot.pending_games.len(), 24);
    assert!(
        !stalled
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    assert!(stalled.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, purpose: ProvingPurpose::Defense, .. }
            if address == head.address
    )));
    scenario.settle_scheduled(&stalled).await.unwrap();
    assert_eq!(world.proof_record(&head, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);
}

#[tokio::test]
async fn superroot_recovery_does_not_adopt_a_higher_foreign_tip() {
    let world = ScenarioWorld::new();
    let (head, foreign) = add_hourly_stall_history(&world, false, false);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 3_600;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();
    let stalled = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&stalled).await.unwrap();

    let tip_sequence = 1 + 24 * 3_600;
    world.set_horizons(tip_sequence + 3_600, tip_sequence + 3_600);
    world.mine_block();
    let recovered = scenario.tick().await.unwrap();

    assert_eq!(recovered.snapshot.canonical_head_index, Some(head.factory_index));
    let foreign_indices = foreign
        .iter()
        .map(|game| game.factory_index.to::<u32>())
        .collect::<std::collections::HashSet<_>>();
    assert!(recovered.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { parent_game_index, .. }
            if parent_game_index == head.factory_index.to::<u32>()
    )));
    scenario.settle_scheduled(&recovered).await.unwrap();
    assert!(world.action_records().iter().all(|record| !matches!(
        record.target,
        ActionTarget::Create { parent_game_index, .. } if foreign_indices.contains(&parent_game_index)
    )));
}

/// Owned root `0`, game `1` held pending by a failed first super-root query, and valid child `2`
/// of the pending game.
fn add_pending_parent_branch(world: &ScenarioWorld) -> (GameTarget, GameTarget, GameTarget) {
    let root = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned();
    let pending = ScenarioGame::new(1, 0, 15, ScenarioWorld::default_prestate()).owned();
    let child = ScenarioGame::new(2, 1, 20, ScenarioWorld::default_prestate()).owned();
    let targets = (root.target(), pending.target(), child.target());
    for game in [root, pending, child] {
        world.add_game(game);
    }
    world.script_superroot(15, 1, SuperRootOutcome::TransportFailure);
    targets
}

fn creates_from(world: &ScenarioWorld, parent: &GameTarget) -> bool {
    let parent_index = parent.factory_index.to::<u32>();
    world.action_records().iter().any(|record| {
        matches!(record.target, ActionTarget::Create { parent_game_index, .. }
            if parent_game_index == parent_index)
    })
}

#[tokio::test]
async fn valid_child_of_a_pending_game_is_never_extended() {
    let world = ScenarioWorld::new();
    let (root, pending, child) = add_pending_parent_branch(&world);
    // Attempt 1 is the discovery query; each later tick revalidates once.
    world.script_superroot(15, 2, SuperRootOutcome::TransportFailure);
    world.script_superroot(
        15,
        3,
        SuperRootOutcome::Root { root: B256::repeat_byte(0xee), current_l1: 2, required_l1: 1 },
    );
    world.set_horizons(30, 30);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 10;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let discovered = scenario.tick().await.unwrap();
    assert_eq!(
        discovered.snapshot.pending_games.iter().map(|game| game.address).collect::<Vec<_>>(),
        vec![pending.address]
    );
    assert_eq!(discovered.snapshot.canonical_head_index, Some(root.factory_index));
    assert!(discovered.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 20, parent_game_index: 0 }
    )));
    scenario.settle_scheduled(&discovered).await.unwrap();

    // Revalidation fails again: the child stays blocked behind its still-pending parent.
    world.mine_block();
    let still_pending = scenario.tick().await.unwrap();
    assert_eq!(
        still_pending.snapshot.pending_games.iter().map(|game| game.address).collect::<Vec<_>>(),
        vec![pending.address]
    );
    assert_eq!(still_pending.snapshot.canonical_head_index, Some(U256::from(3)));
    scenario.settle_scheduled(&still_pending).await.unwrap();

    // The parent turns out invalid, so the child must never have been extended.
    world.mine_block();
    let invalidated = scenario.tick().await.unwrap();
    assert!(invalidated.snapshot.pending_games.is_empty());
    assert_eq!(invalidated.snapshot.canonical_head_index, Some(U256::from(4)));
    scenario.settle_scheduled(&invalidated).await.unwrap();
    assert_eq!(
        world
            .superroot_journal()
            .iter()
            .filter(|record| {
                record.kind == SuperRootQueryKind::AtTimestamp && record.requested_timestamp == 15
            })
            .map(|record| record.outcome.clone())
            .collect::<Vec<_>>(),
        vec![
            SuperRootQueryOutcome::TransportFailure,
            SuperRootQueryOutcome::TransportFailure,
            SuperRootQueryOutcome::Trusted(B256::repeat_byte(0xee)),
        ]
    );

    assert!(!creates_from(&world, &pending));
    assert!(!creates_from(&world, &child));
}

#[tokio::test]
async fn valid_child_of_a_pending_game_is_extended_once_the_parent_validates() {
    let world = ScenarioWorld::new();
    let (root, _, child) = add_pending_parent_branch(&world);
    // The child validates against the safe horizon; the finalized horizon holds creation back.
    world.set_horizons(20, 19);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 10;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let blocked = scenario.tick().await.unwrap();
    assert_eq!(
        blocked.snapshot.pending_games.iter().map(|game| game.factory_index).collect::<Vec<_>>(),
        vec![U256::from(1)]
    );
    assert_eq!(blocked.snapshot.canonical_head_index, Some(root.factory_index));
    assert!(
        !blocked
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&blocked).await.unwrap();

    world.set_horizons(30, 30);
    world.mine_block();
    let validated = scenario.tick().await.unwrap();
    assert!(validated.snapshot.pending_games.is_empty());
    assert_eq!(validated.snapshot.canonical_head_index, Some(child.factory_index));
    assert!(validated.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 30, parent_game_index: 2 }
    )));
    scenario.settle_scheduled(&validated).await.unwrap();
    let extension = ActionTarget::Create { sequence_number: 30, parent_game_index: 2 };
    assert_eq!(world.action_record(&extension, 1).unwrap().lifecycle, ActionLifecycle::Confirmed);
}

#[tokio::test]
async fn rejected_topology_never_becomes_a_create_parent() {
    let world = ScenarioWorld::new();
    let mut invalid = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    invalid.creator = LISTED_CREATOR;
    invalid.root_claim = B256::repeat_byte(0xa1);
    let invalid_target = invalid.target();
    // Keep the invalid descendant ahead of the healthy branch so it would become canonical if
    // pruning failed to remove the whole rejected subtree.
    let mut child = ScenarioGame::new(1, 0, 5, ScenarioWorld::default_prestate());
    child.creator = LISTED_CREATOR;
    let child_target = child.target();
    let valid_root = ScenarioGame::new(2, u32::MAX, 3, ScenarioWorld::default_prestate()).owned();
    let valid_tip = ScenarioGame::new(3, 2, 4, ScenarioWorld::default_prestate()).owned();
    let valid_tip_target = valid_tip.target();
    for game in [invalid, child, valid_root, valid_tip] {
        world.add_game(game);
    }
    world.set_horizons(6, 6);
    let mut scenario = ScenarioHarness::new(world.clone(), listed_creator_config()).await.unwrap();

    let result = scenario.tick().await.unwrap();

    assert_eq!(result.snapshot.canonical_head_index, Some(valid_tip_target.factory_index));
    assert!(result.snapshot.pending_games.is_empty());
    assert!(result.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 5, parent_game_index: 3 }
    )));
    scenario.settle_scheduled(&result).await.unwrap();
    assert!(world.action_records().iter().all(|record| !matches!(
        record.target,
        ActionTarget::Create { parent_game_index, .. }
            if parent_game_index == invalid_target.factory_index.to::<u32>() ||
                parent_game_index == child_target.factory_index.to::<u32>()
    )));
}

#[tokio::test]
async fn claim_mismatch_outcome_depends_on_trust_for_owned_creators() {
    let world = ScenarioWorld::new();
    let mut own = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    own.root_claim = B256::repeat_byte(0xb1);
    let own_target = own.target();
    let mut foreign = ScenarioGame::new(1, u32::MAX, 1, ScenarioWorld::default_prestate());
    foreign.root_claim = B256::repeat_byte(0xb2);
    let foreign_target = foreign.target();
    world.add_game(own);
    world.add_game(foreign);
    world.set_horizons(1, 1);
    let canonical = canonical_super_root(1);
    // The foreign record is never validated, so the first query belongs to own index 0.
    world.script_superroot(
        1,
        1,
        SuperRootOutcome::Root { root: canonical, current_l1: 1, required_l1: 1 },
    );
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let first = scenario.tick().await.unwrap();
    assert_eq!(
        first.snapshot.pending_games.iter().map(|game| game.factory_index).collect::<Vec<_>>(),
        vec![own_target.factory_index]
    );
    assert!(
        !first.snapshot.pending_games.iter().any(|game| game.address == foreign_target.address)
    );
    scenario.settle_scheduled(&first).await.unwrap();

    world.mine_block();
    let retried = scenario.tick().await.unwrap();
    assert!(retried.snapshot.pending_games.is_empty());
    assert_eq!(retried.snapshot.canonical_head_index, None);
    scenario.settle_scheduled(&retried).await.unwrap();
    assert_eq!(
        world
            .superroot_journal()
            .iter()
            .filter(|record| {
                record.kind == SuperRootQueryKind::AtTimestamp && record.requested_timestamp == 1
            })
            .count(),
        2
    );
}

#[tokio::test]
async fn beyond_horizon_game_is_terminal_without_wedging_discovery() {
    let world = ScenarioWorld::new();
    let mut far = ScenarioGame::new(
        0,
        u32::MAX,
        1 + MAX_GAME_DEADLINE_LAG + 1,
        ScenarioWorld::default_prestate(),
    );
    far.creator = LISTED_CREATOR;
    let far_target = far.target();
    let valid = ScenarioGame::new(1, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    let valid_target = valid.target();
    world.add_game(far);
    world.add_game(valid);
    world.set_horizons(1, 1);
    let mut config = listed_creator_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let first = scenario.tick().await.unwrap();
    assert_eq!(first.snapshot.canonical_head_index, Some(valid_target.factory_index));
    assert!(first.snapshot.pending_games.is_empty());
    scenario.settle_scheduled(&first).await.unwrap();

    let later = ScenarioGame::new(2, 1, 2, ScenarioWorld::default_prestate()).owned();
    let later_target = later.target();
    world.add_game(later);
    world.set_horizons(2, 2);
    let resumed = scenario.tick().await.unwrap();
    assert_eq!(resumed.snapshot.canonical_head_index, Some(later_target.factory_index));
    assert!(!resumed.snapshot.pending_games.iter().any(|game| game.address == far_target.address));
    scenario.settle_scheduled(&resumed).await.unwrap();
}

#[tokio::test]
async fn far_future_foreign_game_is_a_record_until_it_loses() {
    let world = ScenarioWorld::new();
    let far_sequence = 1 + MAX_GAME_DEADLINE_LAG + 1;
    let far = ScenarioGame::new(0, u32::MAX, far_sequence, ScenarioWorld::default_prestate())
        .challenged();
    let far_target = far.target();
    world.add_game(far);
    world.set_horizons(1, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let first = scenario.tick().await.unwrap();
    assert!(first.snapshot.pending_games.is_empty());
    scenario.settle_scheduled(&first).await.unwrap();
    assert!(!world.superroot_journal().iter().any(|record| {
        record.kind == SuperRootQueryKind::AtTimestamp && record.requested_timestamp == far_sequence
    }));
    assert!(world.proof_record(&far_target, 1).is_none());
    let far = L1ReadTarget::Game(far_target.clone());
    for boundary in [L1ReadBoundary::GameStanding, L1ReadBoundary::GameL1HeadNumber] {
        assert!(world.l1_read_record(boundary, &far, 1).is_none(), "{boundary:?}");
    }

    world.update_game(&far_target, |game| {
        game.status = GameStatus::ChallengerWins;
        game.proposal_status = ProposalStatus::Resolved;
    });
    let lost = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&lost).await.unwrap();
    assert!(world.l1_read_record(L1ReadBoundary::GameLifecycle, &far, 2).is_some());
    world.mine_block();
    let after = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&after).await.unwrap();
    assert!(world.l1_read_record(L1ReadBoundary::GameLifecycle, &far, 3).is_none());
    assert!(!scenario.proposer.state.read().await.games.contains_key(&far_target.factory_index));
}

#[tokio::test]
async fn superroot_journal_preserves_query_boundaries_and_trust_metadata() {
    let world = ScenarioWorld::new();
    world.set_horizons(10, 9);
    let trusted = B256::repeat_byte(0xc1);
    let untrusted = B256::repeat_byte(0xc2);
    world.script_superroot(
        2,
        1,
        SuperRootOutcome::Root { root: trusted, current_l1: 10, required_l1: 9 },
    );
    world.script_superroot(
        3,
        1,
        SuperRootOutcome::Root { root: untrusted, current_l1: 9, required_l1: 9 },
    );
    world.script_superroot(4, 1, SuperRootOutcome::Unavailable);
    world.script_superroot(5, 1, SuperRootOutcome::TransportFailure);
    world.script_superroot(6, 1, SuperRootOutcome::Malformed);
    let source = world.superroot_source();

    assert_eq!(
        source.proposal_horizon(77).await.unwrap(),
        ProposalHorizon { safe_timestamp: 10, finalized_timestamp: 9 }
    );
    assert_eq!(source.super_root_at_timestamp(2).await.unwrap().root.unwrap().super_root, trusted);
    assert_eq!(
        source.super_root_at_timestamp(3).await.unwrap().root.unwrap().super_root,
        untrusted
    );
    assert!(source.super_root_at_timestamp(4).await.unwrap().root.is_none());
    assert!(source.super_root_at_timestamp(5).await.unwrap_err().to_string().contains("transport"));
    assert!(source.super_root_at_timestamp(6).await.unwrap_err().to_string().contains("malformed"));

    let journal = world.superroot_journal();
    assert!(journal.contains(&SuperRootQueryRecord {
        kind: SuperRootQueryKind::ProposalHorizon,
        requested_timestamp: 77,
        attempt: 1,
        safe_timestamp: 10,
        finalized_timestamp: 9,
        current_l1: None,
        required_l1: None,
        outcome: SuperRootQueryOutcome::Horizon,
    }));
    for (timestamp, current_l1, required_l1, outcome) in [
        (2, Some(10), Some(9), SuperRootQueryOutcome::Trusted(trusted)),
        (3, Some(9), Some(9), SuperRootQueryOutcome::Untrusted(untrusted)),
        (4, Some(2), None, SuperRootQueryOutcome::Unavailable),
        (5, None, None, SuperRootQueryOutcome::TransportFailure),
        (6, None, None, SuperRootQueryOutcome::Malformed),
    ] {
        assert!(journal.contains(&SuperRootQueryRecord {
            kind: SuperRootQueryKind::AtTimestamp,
            requested_timestamp: timestamp,
            attempt: 1,
            safe_timestamp: 10,
            finalized_timestamp: 9,
            current_l1,
            required_l1,
            outcome,
        }));
    }
}

async fn discover_then_challenge(world: &ScenarioWorld) -> (ScenarioHarness, GameTarget) {
    let mut game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    game.creator = ScenarioWorld::proposer_address();
    let target = game.target();
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();
    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();
    world.update_game(&target, |game| {
        game.proposal_status = ProposalStatus::Challenged;
        game.deadline = 5_000;
    });
    (scenario, target)
}

#[tokio::test]
async fn trusted_superroot_contradiction_is_suppressed_without_proof_execution() {
    let world = ScenarioWorld::new();
    let (mut scenario, target) = discover_then_challenge(&world).await;
    let mismatch = B256::repeat_byte(0xd1);
    world.script_next_superroot(
        1,
        SuperRootOutcome::Root { root: mismatch, current_l1: 10, required_l1: 9 },
    );

    let contradicted = scenario.tick().await.unwrap();
    let prove_id = contradicted.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProveGame { address, .. } if *address == target.address
        )
    });
    let completions = scenario.settle_scheduled(&contradicted).await.unwrap();
    assert!(completions.iter().any(|completion| {
        completion.task_id == prove_id &&
            completion.outcome == TaskCompletionOutcome::TerminallyUnprovable
    }));
    assert!(world.proof_record(&target, 1).is_none());
    assert!(world.superroot_journal().iter().any(|record| {
        record.kind == SuperRootQueryKind::AtTimestamp &&
            record.requested_timestamp == 1 &&
            record.current_l1 == Some(10) &&
            record.required_l1 == Some(9) &&
            record.outcome == SuperRootQueryOutcome::Trusted(mismatch)
    }));

    world.mine_block();
    let suppressed = scenario.tick().await.unwrap();
    assert!(!suppressed.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == target.address
    )));
    scenario.settle_scheduled(&suppressed).await.unwrap();
    assert!(world.proof_record(&target, 1).is_none());
}

#[tokio::test]
async fn untrusted_superroot_contradiction_retries_and_reaches_the_proof_engine() {
    let world = ScenarioWorld::new();
    let (mut scenario, target) = discover_then_challenge(&world).await;
    let mismatch = B256::repeat_byte(0xd2);
    world.script_next_superroot(
        1,
        SuperRootOutcome::Root { root: mismatch, current_l1: 9, required_l1: 9 },
    );

    let contradicted = scenario.tick().await.unwrap();
    let completions = scenario.settle_scheduled(&contradicted).await.unwrap();
    assert!(completions.iter().any(|completion| {
        matches!(
            completion.outcome,
            TaskCompletionOutcome::Failed(TaskFailureClass::ReturnedError(_))
        ) && completion.target ==
            crate::proposer::OperationTarget::Game {
                factory_index: target.factory_index,
                address: target.address,
            }
    }));
    assert!(world.proof_record(&target, 1).is_none());
    assert!(world.superroot_journal().iter().any(|record| {
        record.requested_timestamp == 1 &&
            record.current_l1 == Some(9) &&
            record.required_l1 == Some(9) &&
            record.outcome == SuperRootQueryOutcome::Untrusted(mismatch)
    }));

    let retry = scenario.tick().await.unwrap();
    assert!(retry.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == target.address
    )));
    scenario.settle_scheduled(&retry).await.unwrap();
    assert_eq!(world.proof_record(&target, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);
}

#[tokio::test]
async fn own_creation_guard_survives_confirmation_lag_until_the_pin_catches_up() {
    let world = ScenarioWorld::new();
    world.set_horizons(2, 2);
    world.mine_block();
    world.mine_block();
    let create = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.script_action(create.clone(), 1, ActionOutcome::Timeout);
    let mut config = scenario_config();
    config.sync_l1_confirmations = 2;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let submitted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&submitted).await.unwrap();
    scenario.include_transaction(&create, 1, InclusionDepth::LatestOnly).unwrap();

    let adopted = scenario.tick().await.unwrap();
    assert_eq!(adopted.snapshot.sync_disposition, SyncDisposition::Advanced);
    assert!(adopted.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ReconcileCreation { sequence_number: 1, .. }
    )));
    scenario.settle_scheduled(&adopted).await.unwrap();

    let guarded = scenario.tick().await.unwrap();
    assert!(guarded.snapshot.in_flight_creation.is_none());
    assert!(!guarded.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    scenario.settle_scheduled(&guarded).await.unwrap();
    assert!(world.action_record(&create, 2).is_none());

    world.set_horizons(1, 1);
    world.mine_block();
    let lagged_empty = scenario.tick().await.unwrap();
    assert_eq!(lagged_empty.snapshot.sync_disposition, SyncDisposition::Advanced);
    assert_eq!(lagged_empty.snapshot.canonical_head_index, None);
    assert!(!lagged_empty.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    scenario.settle_scheduled(&lagged_empty).await.unwrap();
    assert!(world.action_record(&create, 2).is_none());

    world.set_horizons(2, 2);
    world.mine_block();
    let caught_up = scenario.tick().await.unwrap();
    assert_eq!(caught_up.snapshot.canonical_head_index, Some(U256::ZERO));
    assert_eq!(caught_up.snapshot.canonical_head_sequence_number, Some(1));
    scenario.settle_scheduled(&caught_up).await.unwrap();
}

/// Pins that a guard whose game is reorged out before the pin caches it is released.
#[tokio::test]
async fn creation_guard_releases_when_its_game_is_reorged_out() {
    let world = ScenarioWorld::new();
    world.set_horizons(2, 2);
    world.mine_block();
    world.mine_block();
    let create = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.script_action(create.clone(), 1, ActionOutcome::Timeout);
    let mut config = scenario_config();
    config.sync_l1_confirmations = 2;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let submitted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&submitted).await.unwrap();
    scenario.include_transaction(&create, 1, InclusionDepth::LatestOnly).unwrap();
    let adopted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&adopted).await.unwrap();

    let guarded = scenario.tick().await.unwrap();
    assert!(
        !guarded
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&guarded).await.unwrap();
    world.clear_factory();
    for _ in 0..3 {
        world.mine_block();
    }
    let released = scenario.tick().await.unwrap();
    assert!(released.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 1, parent_game_index: u32::MAX }
    )));
    scenario.settle_scheduled(&released).await.unwrap();
}

/// Pins that the guard follows a create a reorg re-includes at a new address and holds
/// creation until the pin caches it there.
#[tokio::test]
async fn creation_guard_follows_a_create_re_included_at_a_new_address() {
    let world = ScenarioWorld::new();
    world.set_horizons(2, 2);
    world.mine_block();
    world.mine_block();
    let create = ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX };
    world.script_action(create.clone(), 1, ActionOutcome::Timeout);
    let mut config = scenario_config();
    config.sync_l1_confirmations = 2;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let submitted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&submitted).await.unwrap();
    scenario.include_transaction(&create, 1, InclusionDepth::LatestOnly).unwrap();
    let adopted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&adopted).await.unwrap();

    let mut moved = world.observation().games.last().cloned().unwrap();
    moved.address = Address::repeat_byte(0x4e);
    world.replace_factory(vec![moved.clone()]);
    let followed = scenario.tick().await.unwrap();
    assert!(
        !followed
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&followed).await.unwrap();
    assert_eq!(
        scenario.proposer.creation_guard.lock().await.as_ref().map(|guard| guard.address),
        Some(moved.address)
    );

    world.mine_block();
    world.mine_block();
    let cached = scenario.tick().await.unwrap();
    cached.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProposeGame { sequence_number: 2, parent_game_index: 0 }
        )
    });
}

#[tokio::test]
async fn pending_trusted_mismatch_releases_the_address_matched_creation_guard() {
    let world = ScenarioWorld::new();
    world.add_game(ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned());
    world.set_horizons(2, 2);
    let create = ActionTarget::Create { sequence_number: 2, parent_game_index: 0 };
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let created = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&created).await.unwrap();
    assert!(matches!(
        world.action_record(&create, 1).unwrap().effect,
        CommittedEffect::Created { .. }
    ));

    let created_game = world.observation().games.last().unwrap().target();
    world.update_game(&created_game, |game| game.root_claim = B256::repeat_byte(0xe3));
    world.script_next_superroot(
        2,
        SuperRootOutcome::Root { root: canonical_super_root(2), current_l1: 2, required_l1: 2 },
    );
    let learned = scenario.tick().await.unwrap();
    assert_eq!(learned.snapshot.canonical_head_index, Some(U256::ZERO));
    assert!(learned.snapshot.pending_games.iter().any(|game| game.address == created_game.address));
    assert!(!learned.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    scenario.settle_scheduled(&learned).await.unwrap();

    let unchanged = scenario.tick().await.unwrap();
    assert_eq!(unchanged.snapshot.sync_disposition, SyncDisposition::UnchangedConfirmedHead);
    assert!(!unchanged.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    scenario.settle_scheduled(&unchanged).await.unwrap();
    assert!(world.action_record(&create, 2).is_none());

    world.mine_block();
    let terminal = scenario.tick().await.unwrap();
    assert!(terminal.snapshot.pending_games.is_empty());
    assert!(terminal.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 2, parent_game_index: 0 }
    )));
    scenario.settle_scheduled(&terminal).await.unwrap();
    assert_eq!(world.action_record(&create, 2).unwrap().lifecycle, ActionLifecycle::Confirmed);
}

#[tokio::test]
async fn challenger_wins_removal_resets_the_address_matched_creation_guard() {
    let world = ScenarioWorld::new();
    let root = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    let root_target = root.target();
    world.add_game(root);
    world.set_horizons(2, 2);
    let first_create = ActionTarget::Create { sequence_number: 2, parent_game_index: 0 };
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let created = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&created).await.unwrap();
    let guarded_game = world.observation().games.last().unwrap().target();
    assert!(matches!(
        world.action_record(&first_create, 1).unwrap().effect,
        CommittedEffect::Created { address, .. } if address == guarded_game.address
    ));

    let learned = scenario.tick().await.unwrap();
    assert_eq!(learned.snapshot.canonical_head_index, Some(guarded_game.factory_index));
    scenario.settle_scheduled(&learned).await.unwrap();

    // Park a descendant after it is confirmed on L1 but before its receipt task can replace the
    // guard. The losing parent is then removed while that receipt remains live.
    world.set_horizons(3, 3);
    let descendant_create = ActionTarget::Create {
        sequence_number: 3,
        parent_game_index: guarded_game.factory_index.to::<u32>(),
    };
    world.block_action(
        descendant_create.clone(),
        1,
        ActionBarrierPoint::AfterInclusion,
        ActionOutcome::Success,
        "descendant receipt after inclusion",
    );
    let descendant = scenario.tick().await.unwrap();
    let descendant_id = descendant.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProposeGame { sequence_number: 3, parent_game_index }
                if *parent_game_index == guarded_game.factory_index.to::<u32>()
        )
    });
    scenario
        .wait_for_action_barrier(
            descendant_id,
            &descendant_create,
            1,
            ActionBarrierPoint::AfterInclusion,
        )
        .await
        .unwrap();

    world.update_game(&guarded_game, |game| game.status = GameStatus::ChallengerWins);
    let removed = scenario.tick().await.unwrap();
    assert_eq!(removed.snapshot.canonical_head_index, Some(root_target.factory_index));
    assert!(
        !removed
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );

    scenario
        .release_action_barrier(&descendant_create, 1, ActionBarrierPoint::AfterInclusion)
        .unwrap();
    scenario.settle(&[descendant_id]).await.unwrap();
    scenario.settle_scheduled(&removed).await.unwrap();

    // The fallback plans one interval past the root, the lost game's UUID, and walks to the next
    // timestamp. It is possible only if subtree removal cleared the old guard, the delayed receipt
    // did not arm a stale replacement guard, and the collision did not adopt the lost game.
    let fallback = scenario.tick().await.unwrap();
    assert!(fallback.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 2, parent_game_index: 0 }
    )));
    scenario.settle_scheduled(&fallback).await.unwrap();
    assert!(matches!(
        world
            .action_record(&ActionTarget::Create { sequence_number: 3, parent_game_index: 0 }, 1)
            .unwrap()
            .effect,
        CommittedEffect::Created { .. }
    ));
}

#[tokio::test]
async fn disallowed_parent_does_not_rearm_delayed_creation_guard() {
    let world = ScenarioWorld::new();
    let root = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    let root_target = root.target();
    world.add_game(root);
    world.set_horizons(2, 2);
    let first_create = ActionTarget::Create { sequence_number: 2, parent_game_index: 0 };
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let created = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&created).await.unwrap();
    let guarded_game = world.observation().games.last().unwrap().target();
    assert!(matches!(
        world.action_record(&first_create, 1).unwrap().effect,
        CommittedEffect::Created { address, .. } if address == guarded_game.address
    ));

    let learned = scenario.tick().await.unwrap();
    assert_eq!(learned.snapshot.canonical_head_index, Some(guarded_game.factory_index));
    scenario.settle_scheduled(&learned).await.unwrap();

    // Confirm a descendant, but hold its receipt while the parent becomes
    // disallowed and the old creation guard is cleared.
    world.set_horizons(3, 3);
    let descendant_create = ActionTarget::Create {
        sequence_number: 3,
        parent_game_index: guarded_game.factory_index.to::<u32>(),
    };
    world.block_action(
        descendant_create.clone(),
        1,
        ActionBarrierPoint::AfterInclusion,
        ActionOutcome::Success,
        "descendant receipt after inclusion",
    );
    let descendant = scenario.tick().await.unwrap();
    let descendant_id = descendant.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProposeGame { sequence_number: 3, parent_game_index }
                if *parent_game_index == guarded_game.factory_index.to::<u32>()
        )
    });
    scenario
        .wait_for_action_barrier(
            descendant_id,
            &descendant_create,
            1,
            ActionBarrierPoint::AfterInclusion,
        )
        .await
        .unwrap();

    world.update_game(&guarded_game, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    let blocked = scenario.tick().await.unwrap();
    assert_eq!(blocked.snapshot.canonical_head_index, Some(root_target.factory_index));
    assert!(
        !blocked
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );

    scenario
        .release_action_barrier(&descendant_create, 1, ActionBarrierPoint::AfterInclusion)
        .unwrap();
    scenario.settle(&[descendant_id]).await.unwrap();
    scenario.settle_scheduled(&blocked).await.unwrap();

    // One interval past the root collides with the blacklisted game; creation walks past it
    // instead of adopting it.
    let fallback = scenario.tick().await.unwrap();
    assert!(fallback.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 2, parent_game_index: 0 }
    )));
    scenario.settle_scheduled(&fallback).await.unwrap();
    assert!(matches!(
        world
            .action_record(&ActionTarget::Create { sequence_number: 3, parent_game_index: 0 }, 1)
            .unwrap()
            .effect,
        CommittedEffect::Created { .. }
    ));
}

#[tokio::test]
async fn stale_pending_game_without_a_usable_prestate_is_evicted_but_owned_post_defense_game_is_retained()
 {
    let world = ScenarioWorld::new();
    let anchor_deadline = 2_000_000;
    let stale_deadline = anchor_deadline - MAX_GAME_DEADLINE_LAG - 1;
    let mut unusable = ScenarioGame::new(0, 2, 11, B256::repeat_byte(0xe1));
    unusable.creator = LISTED_CREATOR;
    unusable.deadline = stale_deadline;
    let unusable_target = unusable.target();
    let mut owned = ScenarioGame::new(1, 2, 12, ScenarioWorld::default_prestate()).owned();
    owned.proposal_status = ProposalStatus::ChallengedAndValidProofProvided;
    owned.deadline = stale_deadline;
    let owned_target = owned.target();
    let mut anchor = ScenarioGame::new(2, u32::MAX, 10, ScenarioWorld::default_prestate());
    anchor.deadline = anchor_deadline;
    let anchor_target = anchor.target();
    let mut foreign = ScenarioGame::new(3, 2, 13, B256::repeat_byte(0xe1));
    foreign.deadline = anchor_deadline;
    let foreign_target = foreign.target();
    for game in [unusable, owned, anchor, foreign] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(10, 10);
    let mut config = listed_creator_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let discovered = scenario.tick().await.unwrap();
    assert_eq!(discovered.snapshot.pending_games.len(), 2);
    assert!(
        !discovered
            .snapshot
            .pending_games
            .iter()
            .any(|game| game.address == foreign_target.address)
    );
    scenario.settle_scheduled(&discovered).await.unwrap();

    world.mine_block();
    let evicted = scenario.tick().await.unwrap();
    assert_eq!(evicted.snapshot.pending_games.len(), 1);
    assert_eq!(evicted.snapshot.pending_games[0].address, owned_target.address);
    assert!(
        !evicted.snapshot.pending_games.iter().any(|game| game.address == unusable_target.address)
    );
    scenario.settle_scheduled(&evicted).await.unwrap();
}

#[tokio::test]
async fn incremental_discovery_stops_before_old_history_and_resumes_for_new_entries() {
    let world = ScenarioWorld::new();
    let mut oldest = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    oldest.deadline = 1;
    let oldest_target = oldest.target();
    let mut skipped = ScenarioGame::new(1, u32::MAX, 2, ScenarioWorld::default_prestate());
    skipped.deadline = 2;
    let skipped_target = skipped.target();
    let mut boundary =
        ScenarioGame::new(2, u32::MAX, 3, ScenarioWorld::default_prestate()).owned().challenged();
    boundary.deadline = 2_000_000 - MAX_GAME_DEADLINE_LAG - 1;
    let boundary_target = boundary.target();
    let mut anchor = ScenarioGame::new(3, u32::MAX, 4, ScenarioWorld::default_prestate());
    anchor.deadline = 2_000_000;
    let anchor_target = anchor.target();
    for game in [oldest, skipped, boundary, anchor] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(4, 4);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let bounded = scenario.tick().await.unwrap();
    assert_eq!(bounded.snapshot.canonical_head_index, Some(anchor_target.factory_index));
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::FactoryGame,
                &L1ReadTarget::Game(boundary_target.clone()),
                1,
            )
            .is_some()
    );
    assert!(
        world
            .l1_read_record(L1ReadBoundary::FactoryGame, &L1ReadTarget::Game(skipped_target), 1,)
            .is_none()
    );
    assert!(
        world
            .l1_read_record(L1ReadBoundary::FactoryGame, &L1ReadTarget::Game(oldest_target), 1,)
            .is_none()
    );
    assert!(bounded.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == boundary_target.address
    )));
    scenario.settle_scheduled(&bounded).await.unwrap();

    world.update_game(&anchor_target, |game| game.deadline += 100);
    let next = ScenarioGame::new(4, 3, 5, ScenarioWorld::default_prestate()).owned();
    let next_target = next.target();
    world.add_game(next);
    world.set_horizons(5, 5);
    let resumed = scenario.tick().await.unwrap();
    assert_eq!(resumed.snapshot.canonical_head_index, Some(next_target.factory_index));
    assert!(
        world
            .l1_read_record(L1ReadBoundary::FactoryGame, &L1ReadTarget::Game(next_target), 1,)
            .is_some()
    );
    scenario.settle_scheduled(&resumed).await.unwrap();
}

#[tokio::test]
async fn widened_startup_discovery_keeps_old_ancestor_until_bond_payout() {
    let world = ScenarioWorld::new();
    let root =
        ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned().claimable(0);
    let mut ancestor = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    ancestor.deadline = 2_000_000 - MAX_GAME_DEADLINE_LAG - 1;
    let ancestor_target = ancestor.target();
    let child = ScenarioGame::new(2, 1, 22, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let child_target = child.target();
    let mut boundary = ScenarioGame::new(3, u32::MAX, 25, ScenarioWorld::default_prestate());
    boundary.deadline = ancestor.deadline;
    let mut anchor = ScenarioGame::new(4, u32::MAX, 30, ScenarioWorld::default_prestate());
    anchor.deadline = 2_000_000;
    let anchor_target = anchor.target();
    for game in [root, ancestor, child, boundary, anchor] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(30, 30);

    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.max_game_deadline_lag = 28 * 24 * 60 * 60;
    let mut widened = ScenarioHarness::new(world.clone(), config).await.unwrap();
    let discovered = widened.tick().await.unwrap();
    widened.settle_scheduled(&discovered).await.unwrap();
    assert!(world.action_record(&ActionTarget::Resolve(child_target.clone()), 1).is_none());

    world.set_latest_l1_time(
        world.observation().latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1,
    );
    let finalized = widened.tick().await.unwrap();
    widened.settle_scheduled(&finalized).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(child_target), 1).unwrap().effect,
        CommittedEffect::Resolved { .. }
    ));
    assert!(matches!(
        world.action_record(&ActionTarget::ClaimCredit(ancestor_target.clone()), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game, .. } if game == ancestor_target.address
    ));

    world.set_latest_l1_time(world.observation().latest_l1.timestamp + 20);
    let matured = widened.tick().await.unwrap();
    widened.settle_scheduled(&matured).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::ClaimCredit(ancestor_target.clone()), 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game, .. } if game == ancestor_target.address
    ));
}

#[tokio::test]
async fn empty_and_truncated_factories_reset_cached_history() {
    let empty_world = ScenarioWorld::new();
    let valid = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    let pending = ScenarioGame::new(1, 0, 2, ScenarioWorld::default_prestate()).owned();
    empty_world.add_game(valid);
    empty_world.add_game(pending);
    empty_world.set_horizons(1, 1);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut empty_scenario =
        ScenarioHarness::new(empty_world.clone(), config.clone()).await.unwrap();
    let seeded = empty_scenario.tick().await.unwrap();
    assert_eq!(seeded.snapshot.pending_games.len(), 1);
    empty_scenario.settle_scheduled(&seeded).await.unwrap();

    empty_world.clear_factory();
    let cleared = empty_scenario.tick().await.unwrap();
    assert_eq!(cleared.snapshot.canonical_head_index, None);
    assert!(cleared.snapshot.pending_games.is_empty());
    empty_scenario.settle_scheduled(&cleared).await.unwrap();

    let truncated_world = ScenarioWorld::new();
    for index in 0..=2 {
        truncated_world.add_game(
            ScenarioGame::new(index, u32::MAX, index + 1, ScenarioWorld::default_prestate())
                .owned(),
        );
    }
    truncated_world.set_horizons(10, 10);
    let mut truncated = ScenarioHarness::new(truncated_world.clone(), config).await.unwrap();
    let initial = truncated.tick().await.unwrap();
    truncated.settle_scheduled(&initial).await.unwrap();

    truncated_world.replace_factory(vec![
        ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned(),
    ]);
    let reset = truncated.tick().await.unwrap();
    assert_eq!(reset.snapshot.canonical_head_index, Some(U256::ZERO));
    assert_eq!(reset.snapshot.canonical_head_sequence_number, Some(10));
    assert!(reset.snapshot.pending_games.is_empty());
    truncated.settle_scheduled(&reset).await.unwrap();
}

#[tokio::test]
async fn respected_game_type_pause_recovers_on_the_next_tick() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    world.set_respected_game_type(ZK_GAME_TYPE + 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let paused = scenario.tick().await.unwrap();
    assert!(
        !paused
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&paused).await.unwrap();

    world.set_respected_game_type(ZK_GAME_TYPE);
    let resumed = scenario.tick().await.unwrap();
    assert!(resumed.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 1, parent_game_index: u32::MAX }
    )));
    scenario.settle_scheduled(&resumed).await.unwrap();
}

#[tokio::test]
async fn missing_registered_prestate_pauses_creation_and_self_heals() {
    let world = ScenarioWorld::new();
    let missing = B256::repeat_byte(0xe2);
    world.rotate_registered_prestate(missing, DEFAULT_MAX_DURATION);
    world.set_horizons(1, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let paused = scenario.tick().await.unwrap();
    assert!(
        !paused
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&paused).await.unwrap();

    world.publish_prestate(missing);
    let resumed = scenario.tick().await.unwrap();
    assert!(resumed.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 1, .. }
    )));
    scenario.settle_scheduled(&resumed).await.unwrap();
}

#[tokio::test]
async fn resolution_filters_candidates_and_isolates_preflight_and_transaction_failures() {
    let world = ScenarioWorld::new();
    let mut parent =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned().claimable(0);
    parent.deadline = 1_500;
    let parent_target = parent.target();
    let eligible = ScenarioGame::new(1, 0, 2, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let eligible_target = eligible.target();
    let unowned =
        ScenarioGame::new(2, 0, 3, B256::repeat_byte(0xf1)).owned().provable_for_resolution();
    let unowned_target = unowned.target();
    let mut elapsed = ScenarioGame::new(3, u32::MAX, 4, ScenarioWorld::default_prestate()).owned();
    elapsed.deadline = 1_500;
    let elapsed_target = elapsed.target();
    let mut future = ScenarioGame::new(4, u32::MAX, 5, ScenarioWorld::default_prestate()).owned();
    future.deadline = 2_000;
    let future_target = future.target();
    let already_resolved = ScenarioGame::new(5, u32::MAX, 6, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let already_resolved_target = already_resolved.target();
    let status_failure = ScenarioGame::new(6, u32::MAX, 7, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let status_failure_target = status_failure.target();
    let invalid_status = ScenarioGame::new(7, u32::MAX, 8, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let invalid_status_target = invalid_status.target();
    let tx_failure = ScenarioGame::new(8, u32::MAX, 9, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let tx_failure_target = tx_failure.target();
    let success = ScenarioGame::new(9, u32::MAX, 10, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let success_target = success.target();
    let mut foreign_elapsed =
        ScenarioGame::new(10, u32::MAX, 11, ScenarioWorld::default_prestate());
    foreign_elapsed.deadline = 1_500;
    let foreign_elapsed_target = foreign_elapsed.target();
    for game in [
        parent,
        eligible,
        unowned,
        elapsed,
        future,
        already_resolved,
        status_failure,
        invalid_status,
        tx_failure,
        success,
        foreign_elapsed,
    ] {
        world.add_game(game);
    }
    world.set_latest_l1_time(2_000);
    world.update_game(&already_resolved_target, |game| {
        game.status = GameStatus::DefenderWins;
        game.proposal_status = ProposalStatus::Resolved;
        game.finalized = true;
    });
    world.set_horizons(11, 11);
    world.script_l1_fault(
        L1ReadBoundary::GameStatus,
        L1ReadTarget::Game(status_failure_target.clone()),
        1,
    );
    world.script_game_status(invalid_status_target.clone(), 1, u8::MAX);
    world.script_action(
        ActionTarget::Resolve(tx_failure_target.clone()),
        1,
        ActionOutcome::PreSubmitFailure,
    );
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.sync_l1_confirmations = 1;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let result = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&result).await.unwrap();

    for target in
        [&eligible_target, &elapsed_target, &status_failure_target, &invalid_status_target]
    {
        assert!(matches!(
            world.action_record(&ActionTarget::Resolve(target.clone()), 1).unwrap().effect,
            CommittedEffect::Resolved { game } if game == target.address
        ));
    }
    assert_eq!(
        world
            .action_record(&ActionTarget::Resolve(tx_failure_target.clone()), 1)
            .unwrap()
            .lifecycle,
        ActionLifecycle::PreSubmitFailed
    );
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(success_target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game } if game == success_target.address
    ));
    for target in [
        unowned_target,
        future_target,
        already_resolved_target,
        parent_target,
        foreign_elapsed_target,
    ] {
        assert!(world.action_record(&ActionTarget::Resolve(target), 1).is_none());
    }
    assert_eq!(
        world
            .l1_read_record(
                L1ReadBoundary::GameStatus,
                &L1ReadTarget::Game(status_failure_target),
                1,
            )
            .unwrap()
            .outcome,
        L1ReadOutcome::Failure
    );
    assert_eq!(
        world
            .l1_read_record(
                L1ReadBoundary::GameStatus,
                &L1ReadTarget::Game(invalid_status_target),
                1,
            )
            .unwrap()
            .outcome,
        L1ReadOutcome::Status(u8::MAX)
    );
}

#[tokio::test]
async fn claim_flow_uses_owned_game_state_and_tolerates_degraded_preflights() {
    let world = ScenarioWorld::new();
    let games = (0..=5)
        .map(|index| {
            let prestate = if index == 5 {
                B256::repeat_byte(0xf2)
            } else {
                ScenarioWorld::default_prestate()
            };
            let mut game = ScenarioGame::new(index, u32::MAX, index + 1, prestate)
                .claimable(if index == 4 { 0 } else { 10 + index });
            game.weth = Address::left_padding_from(&[0x60, index as u8 + 1]);
            game.anchor_state_registry = Address::left_padding_from(&[0x70, index as u8 + 1]);
            game
        })
        .collect::<Vec<_>>();
    let unlock = games[0].target();
    let degraded_credit = games[1].target();
    let degraded_withdrawal = games[2].target();
    let failed = games[3].target();
    let drained = games[4].target();
    let unknown_prestate_credit = games[5].target();
    for game in games {
        world.add_game(game);
    }
    world.set_horizons(6, 6);
    world.script_l1_fault(
        L1ReadBoundary::ClaimCredit,
        L1ReadTarget::Game(degraded_credit.clone()),
        1,
    );
    world.script_l1_fault(
        L1ReadBoundary::ClaimWithdrawal,
        L1ReadTarget::Game(degraded_withdrawal.clone()),
        1,
    );
    world.script_action(
        ActionTarget::ClaimCredit(failed.clone()),
        1,
        ActionOutcome::PreSubmitFailure,
    );
    world.mine_block();
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.sync_l1_confirmations = 1;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let first = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&first).await.unwrap();

    for target in [&unlock, &degraded_credit, &degraded_withdrawal, &unknown_prestate_credit] {
        assert!(matches!(
            world.action_record(&ActionTarget::ClaimCredit(target.clone()), 1)
                .unwrap()
                .effect,
            CommittedEffect::ClaimUnlocked { game, .. } if game == target.address
        ));
    }
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(failed.clone()), 1).unwrap().lifecycle,
        ActionLifecycle::PreSubmitFailed
    );
    assert!(world.action_record(&ActionTarget::ClaimCredit(drained), 1).is_none());
    assert_eq!(
        world
            .l1_read_record(L1ReadBoundary::ClaimCredit, &L1ReadTarget::Game(degraded_credit), 1,)
            .unwrap()
            .outcome,
        L1ReadOutcome::Failure
    );
    assert_eq!(
        world
            .l1_read_record(
                L1ReadBoundary::ClaimWithdrawal,
                &L1ReadTarget::Game(degraded_withdrawal),
                1,
            )
            .unwrap()
            .outcome,
        L1ReadOutcome::Failure
    );

    let unlock_time = world.observation().latest_l1.timestamp;
    world.set_latest_l1_time(unlock_time + 20);
    let pinned_immature = scenario.tick().await.unwrap();
    assert_eq!(
        pinned_immature.snapshot.last_successful_pinned_l1.unwrap().timestamp,
        unlock_time,
        "candidate selection must use the pinned L1 timestamp"
    );
    assert_eq!(world.observation().latest_l1.timestamp, unlock_time + 20);
    scenario.settle_scheduled(&pinned_immature).await.unwrap();
    assert!(world.action_record(&ActionTarget::ClaimCredit(unlock.clone()), 2).is_none());

    world.mine_block();
    let payout = scenario.tick().await.unwrap();
    assert_eq!(payout.snapshot.last_successful_pinned_l1.unwrap().timestamp, unlock_time + 20);
    scenario.settle_scheduled(&payout).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::ClaimCredit(unlock.clone()), 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game, amount }
            if game == unlock.address && amount == U256::from(10)
    ));
    assert_eq!(
        world
            .l1_read_record(L1ReadBoundary::LatestL1Timestamp, &L1ReadTarget::Global, 1)
            .unwrap()
            .outcome,
        L1ReadOutcome::Success,
        "payout maturity must recheck latest L1 time"
    );
}

#[tokio::test]
async fn resolution_eligibility_uses_the_pinned_l1_timestamp() {
    let world = ScenarioWorld::new();
    let mut elapsed = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    elapsed.deadline = 1_500;
    let elapsed_target = elapsed.target();
    world.add_game(elapsed);
    world.set_latest_l1_time(2_000);
    world.set_horizons(1, 1);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.sync_l1_confirmations = 1;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let pinned_old = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&pinned_old).await.unwrap();
    assert!(world.action_record(&ActionTarget::Resolve(elapsed_target.clone()), 1).is_none());
    world.mine_block();
    let pinned_new = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&pinned_new).await.unwrap();
    assert!(world.action_record(&ActionTarget::Resolve(elapsed_target), 1).is_some());
}

#[tokio::test]
async fn proof_deadlines_use_latest_l1_time_independently_of_host_time() {
    let world = ScenarioWorld::new();
    let mut challenged =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned().challenged();
    challenged.deadline = 1_500;
    let challenged_target = challenged.target();
    world.add_game(challenged);
    world.set_host_time(2_000);
    world.set_horizons(1, 1);
    world.block_proof(challenged_target.clone(), 1, ProofOutcome::Success, "chain deadline");
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let before_chain_deadline = scenario.tick().await.unwrap();
    assert!(before_chain_deadline.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == challenged_target.address
    )));
    let proof_id = before_chain_deadline.task_id_for(|operation| {
        matches!(operation, OperationSummary::ProveGame { address, .. } if *address == challenged_target.address)
    });
    scenario.wait_for_proof_barrier(proof_id, &challenged_target, 1).await.unwrap();
    scenario.settle(&before_chain_deadline.task_ids_except(proof_id)).await.unwrap();
    world.set_latest_l1_time(1_501);
    scenario.release_proof_barrier(&challenged_target, 1).unwrap();
    scenario.settle(&[proof_id]).await.unwrap();
    assert_eq!(
        world.proof_record(&challenged_target, 1).unwrap().lifecycle,
        ProofLifecycle::Succeeded
    );
    assert!(world.action_record(&ActionTarget::Prove(challenged_target.clone()), 1).is_none());

    let after_chain_deadline = scenario.tick().await.unwrap();
    assert!(!after_chain_deadline.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == challenged_target.address
    )));
    scenario.settle_scheduled(&after_chain_deadline).await.unwrap();
}

#[tokio::test]
async fn proposal_safety_horizon_uses_host_time_without_conflating_safe_and_finalized() {
    let world = ScenarioWorld::new();
    let head = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    world.add_game(head);
    world.set_host_time(9_000);
    world.set_horizons(2, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();
    let finalized_bound = scenario.tick().await.unwrap();
    assert!(
        !finalized_bound
            .scheduled
            .iter()
            .any(|scheduled| matches!(scheduled.operation, OperationSummary::ProposeGame { .. }))
    );
    scenario.settle_scheduled(&finalized_bound).await.unwrap();
    world.set_finalized_time(2);
    let advanced_bound = scenario.tick().await.unwrap();
    assert!(advanced_bound.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 2, .. }
    )));
    scenario.settle_scheduled(&advanced_bound).await.unwrap();
    assert!(world.superroot_journal().iter().any(|record| {
        record.kind == SuperRootQueryKind::ProposalHorizon &&
            record.requested_timestamp == 9_000 &&
            record.safe_timestamp == 2 &&
            record.finalized_timestamp == 1
    }));
}

#[tokio::test]
async fn restart_reconstructs_world_state_but_resets_all_proposer_local_memory() {
    let world = ScenarioWorld::new();
    let mut game =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).challenged();
    game.creator = ScenarioWorld::proposer_address();
    let game_target = game.target();
    world.add_game(game);
    world.set_horizons(2, 2);
    let create_target = ActionTarget::Create { sequence_number: 2, parent_game_index: 0 };
    world.script_action(create_target.clone(), 1, ActionOutcome::Timeout);
    world.script_superroot(
        1,
        2,
        SuperRootOutcome::Root { root: B256::repeat_byte(0xf3), current_l1: 10, required_l1: 9 },
    );
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let before_restart = scenario.tick().await.unwrap();
    let old_max_task = before_restart.task_ids().into_iter().max().unwrap();
    let first_unsettled = before_restart.task_ids().into_iter().min().unwrap();
    assert_eq!(
        scenario.restart().await.unwrap_err(),
        ScenarioError::UnsettledTask { task_id: first_unsettled }
    );
    let completions = scenario.settle_scheduled(&before_restart).await.unwrap();
    assert!(
        completions
            .iter()
            .any(|completion| completion.outcome == TaskCompletionOutcome::TerminallyUnprovable)
    );
    assert!(before_restart.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 2, parent_game_index: 0 }
    )));
    assert_eq!(world.observation().games.len(), 1);
    scenario.drop_transaction(&create_target, 1).unwrap();

    scenario.restart().await.unwrap();
    let reconstructed = scenario.tick().await.unwrap();
    assert_eq!(reconstructed.snapshot.canonical_head_index, Some(game_target.factory_index));
    assert_eq!(reconstructed.snapshot.canonical_head_sequence_number, Some(1));
    assert!(reconstructed.snapshot.active_tasks.is_empty());
    assert_eq!(reconstructed.scheduled.iter().map(|task| task.task_id.get()).min(), Some(1));
    assert!(old_max_task.get() > 1);
    assert!(reconstructed.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 2, parent_game_index: 0 }
    )));
    assert!(reconstructed.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { address, .. } if address == game_target.address
    )));
    scenario.settle_scheduled(&reconstructed).await.unwrap();
    assert_eq!(world.proof_record(&game_target, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);
    assert_eq!(world.observation().games.len(), 2);
}

#[tokio::test]
async fn factory_discovery_fault_retries_the_same_uncommitted_range() {
    let world = ScenarioWorld::new();
    let first = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    let first_target = first.target();
    let second = ScenarioGame::new(1, 0, 2, ScenarioWorld::default_prestate()).owned();
    let second_target = second.target();
    world.add_game(first);
    world.add_game(second);
    world.set_horizons(2, 2);
    world.script_l1_fault(
        L1ReadBoundary::FactoryGame,
        L1ReadTarget::Game(second_target.clone()),
        1,
    );
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let error = scenario.tick().await.unwrap_err();
    assert!(matches!(error, ScenarioError::Cycle(message) if message.contains("FactoryGame")));
    assert_eq!(
        world
            .l1_read_record(
                L1ReadBoundary::FactoryGame,
                &L1ReadTarget::Game(second_target.clone()),
                1,
            )
            .unwrap()
            .outcome,
        L1ReadOutcome::Failure
    );
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::FactoryGame,
                &L1ReadTarget::Game(first_target.clone()),
                1,
            )
            .is_none()
    );

    let retried = scenario.tick().await.unwrap();
    assert_eq!(retried.snapshot.canonical_head_index, Some(second_target.factory_index));
    assert_eq!(
        world
            .l1_read_record(L1ReadBoundary::FactoryGame, &L1ReadTarget::Game(second_target), 2,)
            .unwrap()
            .outcome,
        L1ReadOutcome::Success
    );
    assert!(
        world
            .l1_read_record(L1ReadBoundary::FactoryGame, &L1ReadTarget::Game(first_target), 1,)
            .is_some()
    );
    scenario.settle_scheduled(&retried).await.unwrap();
}

#[tokio::test]
async fn pending_game_read_fault_keeps_unrelated_resolution_actionable() {
    let world = ScenarioWorld::new();
    let actionable = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let actionable_target = actionable.target();
    let pending = ScenarioGame::new(1, 0, 2, B256::repeat_byte(0xf4)).owned();
    let pending_target = pending.target();
    world.add_game(actionable);
    world.add_game(pending);
    world.set_horizons(1, 1);
    world.script_action(
        ActionTarget::Resolve(actionable_target.clone()),
        1,
        ActionOutcome::PreSubmitFailure,
    );
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();
    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();
    assert_eq!(discovered.snapshot.pending_games.len(), 1);

    world.script_l1_fault(L1ReadBoundary::GameClaim, L1ReadTarget::Game(pending_target.clone()), 2);
    world.mine_block();
    let isolated = scenario.tick().await.unwrap();
    assert_eq!(isolated.snapshot.pending_games.len(), 1);
    scenario.settle_scheduled(&isolated).await.unwrap();
    assert_eq!(
        world
            .l1_read_record(L1ReadBoundary::GameClaim, &L1ReadTarget::Game(pending_target), 2,)
            .unwrap()
            .outcome,
        L1ReadOutcome::Failure
    );
    assert!(matches!(
        world
            .action_record(&ActionTarget::Resolve(actionable_target.clone()), 2)
            .unwrap()
            .effect,
        CommittedEffect::Resolved { game } if game == actionable_target.address
    ));
}

#[tokio::test]
async fn cached_game_refresh_fault_is_isolated_from_other_targets() {
    let world = ScenarioWorld::new();
    let failed_refresh = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let failed_target = failed_refresh.target();
    let actionable = ScenarioGame::new(1, u32::MAX, 2, ScenarioWorld::default_prestate())
        .owned()
        .provable_for_resolution();
    let actionable_target = actionable.target();
    world.add_game(failed_refresh);
    world.add_game(actionable);
    world.set_horizons(2, 2);
    world.script_action(
        ActionTarget::Resolve(failed_target.clone()),
        1,
        ActionOutcome::PreSubmitFailure,
    );
    world.script_action(
        ActionTarget::Resolve(actionable_target.clone()),
        1,
        ActionOutcome::PreSubmitFailure,
    );
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();
    let initial = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&initial).await.unwrap();

    world.script_l1_fault(
        L1ReadBoundary::GameLifecycle,
        L1ReadTarget::Game(failed_target.clone()),
        2,
    );
    world.mine_block();
    let isolated = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&isolated).await.unwrap();
    assert_eq!(
        world
            .l1_read_record(L1ReadBoundary::GameLifecycle, &L1ReadTarget::Game(failed_target), 2,)
            .unwrap()
            .outcome,
        L1ReadOutcome::Failure
    );
    assert!(matches!(
        world
            .action_record(&ActionTarget::Resolve(actionable_target.clone()), 2)
            .unwrap()
            .effect,
        CommittedEffect::Resolved { game } if game == actionable_target.address
    ));
}

#[tokio::test]
async fn lifecycle_refresh_does_not_touch_unused_status_branches() {
    let world = ScenarioWorld::new();
    let progress_parent =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).owned();
    let progress_parent_target = progress_parent.target();
    let in_progress = ScenarioGame::new(1, 0, 2, ScenarioWorld::default_prestate()).owned();
    let in_progress_target = in_progress.target();
    let defender_parent =
        ScenarioGame::new(2, u32::MAX, 3, ScenarioWorld::default_prestate()).owned();
    let defender_parent_target = defender_parent.target();
    let defender_wins =
        ScenarioGame::new(3, 2, 4, ScenarioWorld::default_prestate()).owned().claimable(0);
    let defender_target = defender_wins.target();
    for game in [progress_parent, in_progress, defender_parent, defender_wins] {
        world.add_game(game);
    }
    world.set_horizons(4, 4);
    world.script_l1_fault(
        L1ReadBoundary::BondState,
        L1ReadTarget::Game(in_progress_target.clone()),
        1,
    );
    world.script_l1_fault(
        L1ReadBoundary::ParentGameStatus,
        L1ReadTarget::Game(defender_parent_target.clone()),
        1,
    );
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let result = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&result).await.unwrap();

    assert!(
        world
            .l1_read_record(L1ReadBoundary::BondState, &L1ReadTarget::Game(in_progress_target), 1,)
            .is_none()
    );
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::ParentGameStatus,
                &L1ReadTarget::Game(defender_parent_target),
                1,
            )
            .is_none()
    );
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::ParentGameStatus,
                &L1ReadTarget::Game(progress_parent_target),
                1,
            )
            .is_some()
    );
    assert!(
        world
            .l1_read_record(L1ReadBoundary::BondState, &L1ReadTarget::Game(defender_target), 1,)
            .is_some()
    );
}

#[tokio::test]
async fn disallowed_ancestor_blocks_the_branch_and_reparents_creation() {
    for standing in [
        GameStanding { blacklisted: true, retired: false },
        GameStanding { blacklisted: false, retired: true },
    ] {
        let world = ScenarioWorld::new();
        let anchor =
            ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
        let anchor_target = anchor.target();
        let branch_root = ScenarioGame::new(1, 0, 15, ScenarioWorld::default_prestate()).owned();
        let ancestor = ScenarioGame::new(2, 1, 20, ScenarioWorld::default_prestate()).owned();
        let ancestor_target = ancestor.target();
        let descendant = ScenarioGame::new(3, 2, 25, B256::repeat_byte(0xf1)).owned();
        let descendant_target = descendant.target();
        for game in [anchor, branch_root, ancestor, descendant] {
            world.add_game(game);
        }
        world.set_anchor_game(&anchor_target);
        world.set_horizons(125, 125);
        let mut config = scenario_config();
        config.proposal_interval_seconds = 100;
        let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

        let settled = scenario.tick().await.unwrap();
        assert_eq!(settled.snapshot.canonical_head_index, Some(U256::from(3)));
        assert!(settled.scheduled.iter().any(|scheduled| matches!(
            scheduled.operation,
            OperationSummary::ProposeGame { sequence_number: 125, parent_game_index: 3 }
        )));
        scenario.settle_scheduled(&settled).await.unwrap();

        world.update_game(&ancestor_target, |game| game.standing = standing);
        let blocked = scenario.tick().await.unwrap();
        assert_eq!(blocked.snapshot.canonical_head_index, Some(U256::from(1)));
        assert!(!blocked.scheduled.iter().any(|scheduled| {
            matches!(
                scheduled.operation,
                OperationSummary::ProposeGame { parent_game_index: 2 | 3, .. }
            ) || matches!(
                scheduled.operation,
                OperationSummary::ProveGame { factory_index, .. }
                    if factory_index == U256::from(3)
            )
        }));
        assert_eq!(
            blocked
                .scheduled
                .iter()
                .filter(|scheduled| matches!(
                    scheduled.operation,
                    OperationSummary::ProposeGame { sequence_number: 115, parent_game_index: 1 }
                ))
                .count(),
            1
        );
        scenario.settle_scheduled(&blocked).await.unwrap();

        world.mine_block();
        let quiet = scenario.tick().await.unwrap();
        scenario.settle_scheduled(&quiet).await.unwrap();
        assert!(
            world
                .l1_read_record(
                    L1ReadBoundary::GameLifecycle,
                    &L1ReadTarget::Game(descendant_target),
                    3,
                )
                .is_some()
        );
    }
}

#[tokio::test]
async fn disallowed_ancestor_keeps_owned_descendant_as_future_ancestry() {
    let world = ScenarioWorld::new();
    let anchor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
    let anchor_target = anchor.target();
    let root = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
    let root_target = root.target();
    let mut own_child =
        ScenarioGame::new(2, 1, 40, ScenarioWorld::default_prestate()).provable_for_resolution();
    own_child.creator = ScenarioWorld::proposer_address();
    let own_child_target = own_child.target();
    for game in [anchor, root, own_child] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(50, 50);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let initial = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&initial).await.unwrap();

    world.update_game(&root_target, |game| {
        game.status = GameStatus::DefenderWins;
        game.proposal_status = ProposalStatus::Resolved;
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    let blocked = scenario.tick().await.unwrap();
    assert!(!blocked.scheduled.iter().any(|scheduled| {
        matches!(
            scheduled.operation,
            OperationSummary::ProposeGame { parent_game_index: 1 | 2, .. }
        ) || matches!(
            scheduled.operation,
            OperationSummary::ProveGame { factory_index, .. }
                if factory_index == U256::from(2)
        )
    }));
    scenario.settle_scheduled(&blocked).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(own_child_target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game } if game == own_child_target.address
    ));

    world.set_latest_l1_time(
        world.observation().latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1,
    );
    let unlocked = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unlocked).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::ClaimCredit(own_child_target.clone()), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game, .. } if game == own_child_target.address
    ));

    world.set_latest_l1_time(world.observation().latest_l1.timestamp + 20);
    let paid = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&paid).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::ClaimCredit(own_child_target.clone()), 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game, .. } if game == own_child_target.address
    ));

    world.mine_block();
    let settled = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&settled).await.unwrap();
    world.mine_block();
    let retained = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&retained).await.unwrap();
    // Although its bond lifecycle is complete, this game remains cached
    // because a future factory game may still name it as a parent.
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameLifecycle,
                &L1ReadTarget::Game(own_child_target),
                6,
            )
            .is_some()
    );
}

#[tokio::test]
async fn standing_refresh_fault_isolates_one_game_without_losing_resolution() {
    let world = ScenarioWorld::new();
    let anchor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
    let anchor_target = anchor.target();
    let root = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).owned();
    let root_target = root.target();
    let mut own_child =
        ScenarioGame::new(2, 1, 30, ScenarioWorld::default_prestate()).provable_for_resolution();
    own_child.creator = ScenarioWorld::proposer_address();
    let own_child_target = own_child.target();
    for game in [anchor, root, own_child] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(30, 30);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let initial = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&initial).await.unwrap();

    world.update_game(&root_target, |game| {
        game.status = GameStatus::DefenderWins;
        game.proposal_status = ProposalStatus::Resolved;
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    world.script_l1_fault(L1ReadBoundary::GameStanding, L1ReadTarget::Game(root_target.clone()), 2);
    let faulted = scenario.tick().await.unwrap();
    assert!(
        faulted
            .scheduled
            .iter()
            .any(|scheduled| { matches!(scheduled.operation, OperationSummary::ResolutionSweep) })
    );
    scenario.settle_scheduled(&faulted).await.unwrap();
    assert_eq!(
        world
            .l1_read_record(
                L1ReadBoundary::GameStanding,
                &L1ReadTarget::Game(root_target.clone()),
                2,
            )
            .unwrap()
            .outcome,
        L1ReadOutcome::Failure
    );
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(own_child_target), 1).unwrap().effect,
        CommittedEffect::Resolved { .. }
    ));

    world.mine_block();
    let recovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&recovered).await.unwrap();
    assert_eq!(
        world
            .l1_read_record(L1ReadBoundary::GameStanding, &L1ReadTarget::Game(root_target), 3,)
            .unwrap()
            .outcome,
        L1ReadOutcome::Success
    );
}

#[tokio::test]
async fn anchor_promotion_restores_eligibility_below_the_new_boundary() {
    let world = ScenarioWorld::new();
    let mut root =
        ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
    root.standing = GameStanding { blacklisted: true, retired: false };
    let promoted = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
    let promoted_target = promoted.target();
    let mut trusted_child = ScenarioGame::new(2, 1, 30, ScenarioWorld::default_prestate());
    trusted_child.creator = ScenarioWorld::proposer_address();
    for game in [root, promoted, trusted_child] {
        world.add_game(game);
    }
    world.set_horizons(30, 30);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let unanchored = scenario.tick().await.unwrap();
    assert!(!unanchored.scheduled.iter().any(|scheduled| {
        matches!(
            scheduled.operation,
            OperationSummary::ProposeGame { parent_game_index: 0..=2, .. }
        ) || matches!(
            scheduled.operation,
            OperationSummary::ProveGame { factory_index, .. } if factory_index <= U256::from(2)
        )
    }));
    assert!(unanchored.snapshot.canonical_head_index.is_none());
    scenario.settle_scheduled(&unanchored).await.unwrap();

    world.set_anchor_game(&promoted_target);
    world.set_horizons(130, 130);
    let promoted_tick = scenario.tick().await.unwrap();
    assert_eq!(
        promoted_tick.snapshot.anchor.as_ref().map(|anchor| anchor.factory_index),
        Some(U256::from(1))
    );
    assert_eq!(promoted_tick.snapshot.canonical_head_index, Some(U256::from(2)));
    assert!(promoted_tick.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { parent_game_index: 2, .. }
    )));
    scenario.settle_scheduled(&promoted_tick).await.unwrap();
    assert!(
        world
            .l1_read_record(L1ReadBoundary::GameStanding, &L1ReadTarget::Game(promoted_target), 2,)
            .is_none()
    );
}

#[tokio::test]
async fn pending_game_promoted_to_anchor_is_installed_in_the_same_cycle() {
    let world = ScenarioWorld::new();
    let anchor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned();
    let anchor_target = anchor.target();
    world.add_game(anchor);
    world.set_horizons(0, 0);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let pending = scenario.tick().await.unwrap();
    assert!(pending.snapshot.anchor.is_none());
    assert_eq!(pending.snapshot.pending_games.len(), 1);
    scenario.settle_scheduled(&pending).await.unwrap();

    world.set_anchor_game(&anchor_target);
    world.set_horizons(120, 120);
    world.mine_block();
    let promoted = scenario.tick().await.unwrap();

    assert_eq!(
        promoted.snapshot.anchor.as_ref().map(|anchor| anchor.factory_index),
        Some(U256::ZERO)
    );
    assert!(promoted.snapshot.pending_games.is_empty());
    assert!(promoted.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { parent_game_index: u32::MAX, .. }
    )));
    scenario.settle_scheduled(&promoted).await.unwrap();
}

#[tokio::test]
async fn unsupported_registered_anchor_blocks_extension_but_allows_lifecycle_work() {
    let world = ScenarioWorld::new();
    let valid =
        ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned().challenged();
    let valid_target = valid.target();
    let mut unsupported = ScenarioGame::new(1, u32::MAX, 20, ScenarioWorld::default_prestate());
    unsupported.game_type = ZK_GAME_TYPE + 1;
    let unsupported_target = unsupported.target();
    for game in [valid, unsupported] {
        world.add_game(game);
    }
    world.set_horizons(10, 10);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let initial = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&initial).await.unwrap();

    world.set_anchor_game(&unsupported_target);
    world.set_horizons(120, 120);
    world.mine_block();
    let blocked = scenario.tick().await.unwrap();

    assert_eq!(blocked.snapshot.canonical_head_index, Some(valid_target.factory_index));
    assert!(blocked.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 120, parent_game_index: u32::MAX }
    )));
    assert!(!blocked.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { parent_game_index: 0, .. }
    )));
    scenario.settle_scheduled(&blocked).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(valid_target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game } if game == valid_target.address
    ));
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::FactoryGame,
                &L1ReadTarget::Game(unsupported_target.clone()),
                2,
            )
            .is_none()
    );
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameType,
                &L1ReadTarget::Game(unsupported_target.clone()),
                1,
            )
            .is_some()
    );

    world.mine_block();
    let repeated = scenario.tick().await.unwrap();
    assert!(!repeated.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { parent_game_index: 0, .. }
    )));
    scenario.settle_scheduled(&repeated).await.unwrap();
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::FactoryGame,
                &L1ReadTarget::Game(unsupported_target.clone()),
                2,
            )
            .is_none()
    );
    assert!(
        world
            .l1_read_record(L1ReadBoundary::GameType, &L1ReadTarget::Game(unsupported_target), 2,)
            .is_some()
    );
}

#[tokio::test]
async fn unsupported_anchor_spaces_root_creation_across_lag_and_restart() {
    let world = ScenarioWorld::new();
    let mut old_anchor = ScenarioGame::new(0, u32::MAX, 20, ScenarioWorld::default_prestate());
    old_anchor.game_type = ZK_GAME_TYPE + 1;
    let old_anchor_target = old_anchor.target();
    world.add_game(old_anchor);
    world.set_anchor_game(&old_anchor_target);
    world.set_horizons(220, 220);
    world.mine_block();
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.sync_l1_confirmations = 1;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    assert!(tick.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 220, parent_game_index: u32::MAX }
    )));
    scenario.settle_scheduled(&tick).await.unwrap();
    assert!(matches!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 220, parent_game_index: u32::MAX },
                1,
            )
            .unwrap()
            .effect,
        CommittedEffect::Created { .. }
    ));

    world.set_horizons(221, 221);
    let lagged = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&lagged).await.unwrap();
    assert!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 221, parent_game_index: u32::MAX },
                1,
            )
            .is_none()
    );

    scenario.restart().await.unwrap();
    world.set_horizons(222, 222);
    // Planning before sync models a restarted proposer whose confirmed pin still lacks the root.
    let mut planned = Vec::new();
    let mut active = std::collections::HashSet::new();
    let (should_create, timestamp, parent) = scenario
        .proposer
        .plan_game_creation_decision(
            &mut planned,
            &mut active,
            crate::proposer::AncestryDecision::UnsupportedAnchor,
        )
        .await
        .unwrap();
    assert_eq!((should_create, timestamp, parent), (true, 220, u32::MAX));
    scenario.proposer.handle_game_creation(timestamp, parent).await.unwrap();
    assert!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 220, parent_game_index: u32::MAX },
                2,
            )
            .is_none()
    );
    let restarted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&restarted).await.unwrap();
    assert!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 222, parent_game_index: u32::MAX },
                1,
            )
            .is_none()
    );

    world.mine_block();
    world.set_horizons(223, 223);
    let cached = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&cached).await.unwrap();
    assert!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 223, parent_game_index: u32::MAX },
                1,
            )
            .is_none()
    );

    world.set_horizons(320, 320);
    let due = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&due).await.unwrap();
    assert!(matches!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 320, parent_game_index: u32::MAX },
                1,
            )
            .unwrap()
            .effect,
        CommittedEffect::Created { .. }
    ));
}

/// While the anchor is not a ZK game the proposer creates roots; a copy of our next root from
/// another creator is adopted like any copy, so it cannot stop creation.
#[tokio::test]
async fn unsupported_anchor_adopts_a_foreign_root_copy() {
    let world = ScenarioWorld::new();
    let mut old_anchor = ScenarioGame::new(0, u32::MAX, 20, ScenarioWorld::default_prestate());
    old_anchor.game_type = ZK_GAME_TYPE + 1;
    let old_anchor_target = old_anchor.target();
    world.add_game(old_anchor);
    world.set_anchor_game(&old_anchor_target);
    let copy = ScenarioGame::new(1, u32::MAX, 220, ScenarioWorld::default_prestate());
    let copy_address = copy.address;
    world.add_game(copy);
    world.set_horizons(221, 221);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    scenario.proposer.handle_game_creation(220, u32::MAX).await.unwrap();
    assert!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 221, parent_game_index: u32::MAX },
                1,
            )
            .is_none()
    );
    assert!(scenario.proposer.state.read().await.adopted.contains(&copy_address));
}

/// A root starts from the anchor registered when it is created, which the uuid does not fix. A
/// root copy made before the anchor moved spans more than our root would, so creation walks past
/// it.
#[tokio::test]
async fn root_copy_from_an_older_anchor_is_walked_past() {
    let world = ScenarioWorld::new();
    let mut old_anchor = ScenarioGame::new(0, u32::MAX, 20, ScenarioWorld::default_prestate());
    old_anchor.game_type = ZK_GAME_TYPE + 1;
    let old_anchor_target = old_anchor.target();
    world.add_game(old_anchor);
    world.set_anchor_game(&old_anchor_target);
    let copy = ScenarioGame::new(1, u32::MAX, 220, ScenarioWorld::default_prestate());
    let copy_address = copy.address;
    world.add_game(copy);
    let mut new_anchor = ScenarioGame::new(2, u32::MAX, 120, ScenarioWorld::default_prestate());
    new_anchor.game_type = ZK_GAME_TYPE + 1;
    let new_anchor_target = new_anchor.target();
    world.add_game(new_anchor);
    world.set_anchor_game(&new_anchor_target);
    world.set_horizons(221, 221);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    scenario.proposer.handle_game_creation(220, u32::MAX).await.unwrap();
    assert!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 221, parent_game_index: u32::MAX },
                1,
            )
            .is_some()
    );
    assert!(!scenario.proposer.state.read().await.adopted.contains(&copy_address));
}

/// The proposer adopts a game from another creator at our next create's uuid instead of walking
/// past it, so one copy per attempt cannot delay creation.
#[tokio::test]
async fn foreign_copy_of_the_next_game_is_adopted() {
    let world = ScenarioWorld::new();
    world.add_game(ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned());
    let copy = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
    let copy_target = copy.target();
    world.add_game(copy);
    world.set_horizons(21, 21);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 10;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let collided = scenario.tick().await.unwrap();
    assert_eq!(collided.snapshot.canonical_head_index, Some(U256::ZERO));
    collided.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProposeGame { sequence_number: 20, parent_game_index: 0 }
        )
    });
    scenario.settle_scheduled(&collided).await.unwrap();
    assert!(
        world
            .action_record(&ActionTarget::Create { sequence_number: 21, parent_game_index: 0 }, 1)
            .is_none()
    );

    world.set_horizons(30, 30);
    world.mine_block();
    let extended = scenario.tick().await.unwrap();
    assert_eq!(extended.snapshot.canonical_head_index, Some(copy_target.factory_index));
    extended.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProposeGame { sequence_number: 30, parent_game_index: 1 }
        )
    });
}

/// A create whose confirmation timed out can find a copy at its uuid instead of our game. A
/// usable copy is adopted and guarded like our own game; one whose l1Head predates its root's L1
/// data only clears the record.
#[tokio::test]
async fn timed_out_create_adopts_only_a_usable_copy_at_its_uuid() {
    for stale_l1_head in [false, true] {
        let world = ScenarioWorld::new();
        world.add_game(
            ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned(),
        );
        world.set_horizons(20, 20);
        let create = ActionTarget::Create { sequence_number: 20, parent_game_index: 0 };
        world.script_action(create, 1, ActionOutcome::Timeout);
        let mut config = scenario_config();
        config.proposal_interval_seconds = 10;
        let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

        let submitted = scenario.tick().await.unwrap();
        scenario.settle_scheduled(&submitted).await.unwrap();
        let copy = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
        let copy_target = copy.target();
        world.add_game(copy);
        if stale_l1_head {
            // The root at 20 needs L1 block 1.
            world.update_game(&copy_target, |game| game.proof_inputs.l1_head_number = 0);
        }

        let reconciled = scenario.tick().await.unwrap();
        reconciled.task_id_for(|operation| {
            matches!(operation, OperationSummary::ReconcileCreation { sequence_number: 20, .. })
        });
        scenario.settle_scheduled(&reconciled).await.unwrap();
        assert!(scenario.proposer.in_flight_creation.lock().await.is_none());
        assert_eq!(
            scenario.proposer.creation_guard.lock().await.as_ref().map(|guard| guard.address),
            (!stale_l1_head).then_some(copy_target.address)
        );
        assert_eq!(
            scenario.proposer.state.read().await.adopted.contains(&copy_target.address),
            !stale_l1_head
        );
    }
}

/// The uuid does not fix everything that lets a copy carry our chain. The proposer walks past a
/// copy that binds an l1Head before the L1 data its root needs, one created while ZK games were
/// not respected, one challenged with less than half its prove window left, and one with a
/// prestate it cannot prove.
#[tokio::test]
async fn copies_that_cannot_carry_our_chain_are_walked_past() {
    let unusable: [fn(&mut ScenarioGame); 4] = [
        // The root at 20 needs L1 block 1.
        |game| game.proof_inputs.l1_head_number = 0,
        |game| game.was_respected = false,
        |game| {
            game.proposal_status = ProposalStatus::Challenged;
            game.deadline -= DEFAULT_MAX_DURATION / 2 + 1;
        },
        |game| game.absolute_prestate = B256::repeat_byte(0xee),
    ];
    for make_unusable in unusable {
        let world = ScenarioWorld::new();
        world.add_game(
            ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned(),
        );
        let copy = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
        let copy_target = copy.target();
        world.add_game(copy);
        world.update_game(&copy_target, make_unusable);
        world.set_horizons(21, 21);
        let mut config = scenario_config();
        config.proposal_interval_seconds = 10;
        let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

        let collided = scenario.tick().await.unwrap();
        scenario.settle_scheduled(&collided).await.unwrap();
        assert!(
            world
                .action_record(
                    &ActionTarget::Create { sequence_number: 21, parent_game_index: 0 },
                    1
                )
                .is_some()
        );
        assert!(!scenario.proposer.state.read().await.adopted.contains(&copy_target.address));
    }
}

/// A proposer that restarts after building on an adopted copy finds the copy again through our
/// child that names it as parent: the child stays the head and the challenged copy is defended,
/// or its loss would take our child's bond with it.
#[tokio::test]
async fn restart_keeps_an_adopted_copy_under_our_child() {
    let world = ScenarioWorld::new();
    world.add_game(ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned());
    let copy = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).challenged();
    let copy_address = copy.address;
    world.add_game(copy);
    world.add_game(ScenarioGame::new(2, 1, 30, ScenarioWorld::default_prestate()).owned());
    world.set_horizons(30, 30);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 10;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    assert_eq!(tick.snapshot.canonical_head_index, Some(U256::from(2)));
    tick.task_id_for(|operation| {
        matches!(operation, OperationSummary::ProveGame {
            address, purpose: ProvingPurpose::Defense, ..
        } if *address == copy_address)
    });
}

#[tokio::test]
async fn unsupported_anchor_does_not_stop_existing_zk_defense() {
    let world = ScenarioWorld::new();
    let mut challenged =
        ScenarioGame::new(0, u32::MAX, 30, ScenarioWorld::default_prestate()).owned().challenged();
    challenged.deadline = 5_000;
    let challenged_target = challenged.target();
    world.add_game(challenged);
    let mut old_anchor = ScenarioGame::new(1, u32::MAX, 20, ScenarioWorld::default_prestate());
    old_anchor.game_type = ZK_GAME_TYPE + 1;
    let old_anchor_target = old_anchor.target();
    world.add_game(old_anchor);
    world.set_anchor_game(&old_anchor_target);
    world.set_horizons(30, 30);
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    assert!(tick.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame {
            address,
            purpose: ProvingPurpose::Defense,
            ..
        } if address == challenged_target.address
    )));
    scenario.settle_scheduled(&tick).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Prove(challenged_target.clone()), 1).unwrap().effect,
        CommittedEffect::Proven { game } if game == challenged_target.address
    ));
}

#[tokio::test]
async fn proof_waits_for_sync_when_a_cached_zk_anchor_becomes_unsupported() {
    let world = ScenarioWorld::new();
    let anchor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate());
    let anchor_target = anchor.target();
    let mut challenged =
        ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).owned().challenged();
    challenged.deadline = 5_000;
    let challenged_target = challenged.target();
    world.add_game(anchor);
    world.add_game(challenged);
    world.set_anchor_game(&anchor_target);
    world.set_horizons(20, 20);
    world.block_proof(challenged_target.clone(), 1, ProofOutcome::Success, "anchor changes");
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let started = scenario.tick().await.unwrap();
    let proof_id = started.task_id_for(|operation| {
        matches!(operation, OperationSummary::ProveGame { address, .. } if *address == challenged_target.address)
    });
    scenario.wait_for_proof_barrier(proof_id, &challenged_target, 1).await.unwrap();
    scenario.settle(&started.task_ids_except(proof_id)).await.unwrap();

    let mut old_game = ScenarioGame::new(2, u32::MAX, 15, ScenarioWorld::default_prestate());
    old_game.game_type = ZK_GAME_TYPE + 1;
    let old_game_target = old_game.target();
    world.add_game(old_game);
    world.set_anchor_game(&old_game_target);
    world.update_game(&anchor_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });

    scenario.release_proof_barrier(&challenged_target, 1).unwrap();
    scenario.settle(&[proof_id]).await.unwrap();
    assert!(world.action_record(&ActionTarget::Prove(challenged_target), 1).is_none());
}

#[tokio::test]
async fn running_anchor_root_creation_checks_new_unsupported_anchor_boundary() {
    for (anchor_sequence_number, should_create) in [(0, true), (2, false)] {
        let world = ScenarioWorld::new();
        world.set_horizons(1, 1);
        let root_barrier = world.block_superroot(
            1,
            1,
            SuperRootOutcome::Root { root: canonical_super_root(1), current_l1: 2, required_l1: 1 },
            "creation waits for anchor sync",
        );
        let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

        let started = scenario.tick().await.unwrap();
        let create_id = started
            .task_id_for(|operation| matches!(operation, OperationSummary::ProposeGame { .. }));
        root_barrier.wait_until_reached().await;

        let mut unsupported = ScenarioGame::new(
            0,
            u32::MAX,
            anchor_sequence_number,
            ScenarioWorld::default_prestate(),
        );
        unsupported.game_type = ZK_GAME_TYPE + 1;
        let unsupported_target = unsupported.target();
        world.add_game(unsupported);
        world.set_anchor_game(&unsupported_target);
        scenario.proposer.sync_state().await.unwrap();

        root_barrier.release();
        let completions = scenario.settle(&[create_id]).await.unwrap();
        assert_eq!(completions[0].outcome, TaskCompletionOutcome::Success);
        assert_eq!(
            world
                .action_record(
                    &ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX },
                    1,
                )
                .is_some(),
            should_create
        );

        let remaining = started.task_ids_except(create_id);
        scenario.settle(&remaining).await.unwrap();
    }
}

#[tokio::test]
async fn running_root_creation_stops_when_a_supported_anchor_changes() {
    let world = ScenarioWorld::new();
    world.set_horizons(1, 1);
    let root_barrier = world.block_superroot(
        1,
        1,
        SuperRootOutcome::Root { root: canonical_super_root(1), current_l1: 2, required_l1: 1 },
        "creation waits for anchor change",
    );
    let mut scenario = ScenarioHarness::new(world.clone(), scenario_config()).await.unwrap();

    let started = scenario.tick().await.unwrap();
    let create_id =
        started.task_id_for(|operation| matches!(operation, OperationSummary::ProposeGame { .. }));
    root_barrier.wait_until_reached().await;

    let anchor = ScenarioGame::new(0, u32::MAX, 0, ScenarioWorld::default_prestate());
    let anchor_target = anchor.target();
    world.add_game(anchor);
    world.set_anchor_game(&anchor_target);

    root_barrier.release();
    let completions = scenario.settle(&[create_id]).await.unwrap();
    assert_eq!(completions[0].outcome, TaskCompletionOutcome::Success);
    assert!(
        world
            .action_record(
                &ActionTarget::Create { sequence_number: 1, parent_game_index: u32::MAX },
                1,
            )
            .is_none()
    );

    let remaining = started.task_ids_except(create_id);
    scenario.settle(&remaining).await.unwrap();
}

#[tokio::test]
async fn pending_anchor_revalidation_fault_preserves_cache_for_retry() {
    let world = ScenarioWorld::new();
    let cached = ScenarioGame::new(0, u32::MAX, 0, ScenarioWorld::default_prestate()).owned();
    let cached_target = cached.target();
    let anchor = ScenarioGame::new(1, 0, 10, ScenarioWorld::default_prestate()).owned();
    let anchor_target = anchor.target();
    world.add_game(cached);
    world.add_game(anchor);
    world.set_horizons(0, 0);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let pending = scenario.tick().await.unwrap();
    assert!(pending.snapshot.anchor.is_none());
    assert_eq!(pending.snapshot.canonical_head_index, Some(cached_target.factory_index));
    assert_eq!(pending.snapshot.pending_games.len(), 1);
    scenario.settle_scheduled(&pending).await.unwrap();

    world.set_anchor_game(&anchor_target);
    world.set_horizons(120, 120);
    world.script_l1_fault(L1ReadBoundary::GameClaim, L1ReadTarget::Game(anchor_target.clone()), 2);
    world.mine_block();
    let faulted = scenario.tick().await.unwrap_err();

    assert!(
        matches!(faulted, ScenarioError::Cycle(message) if message.contains("registered anchor re-validation failed"))
    );
    {
        let state = scenario.proposer.state.read().await;
        assert!(state.games.contains_key(&cached_target.factory_index));
        assert!(state.pending_games.contains_key(&anchor_target.factory_index));
    }
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::FactoryGame,
                &L1ReadTarget::Game(anchor_target.clone()),
                3,
            )
            .is_none()
    );

    let recovered = scenario.tick().await.unwrap();
    assert_eq!(
        recovered.snapshot.anchor.as_ref().map(|anchor| anchor.factory_index),
        Some(anchor_target.factory_index)
    );
    assert!(recovered.snapshot.pending_games.is_empty());
    scenario.settle_scheduled(&recovered).await.unwrap();
}

#[tokio::test]
async fn lagging_head_catches_up_by_at_most_the_max_span() {
    let world = ScenarioWorld::new();
    world.add_game(ScenarioGame::new(0, u32::MAX, 100, ScenarioWorld::default_prestate()).owned());
    world.set_horizons(1_000, 1_000);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.max_proposal_span_intervals = NonZeroU64::new(4).unwrap();
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    assert!(tick.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 500, parent_game_index: 0 }
    )));
    scenario.settle_scheduled(&tick).await.unwrap();
}

/// A third party can move the anchor to its own valid game, after which our chain's root lies
/// beyond the discovery horizon. A won game of ours ends the lineage walk, so the proposer keeps
/// extending its chain instead of starting a new one from the foreign anchor.
#[tokio::test]
async fn foreign_anchor_keeps_the_own_chain_as_head_after_restart() {
    let world = ScenarioWorld::new();
    // Discovery stops at the first game past the anchor's deadline lag, so `old` is cached and
    // `root` is not.
    let mut root = ScenarioGame::new(0, u32::MAX, 5, ScenarioWorld::default_prestate()).owned();
    root.deadline = 1;
    let mut old = ScenarioGame::new(1, 0, 10, ScenarioWorld::default_prestate()).owned();
    old.deadline = 1;
    let mut won =
        ScenarioGame::new(2, 1, 20, ScenarioWorld::default_prestate()).owned().claimable(0);
    won.deadline = 2_000_000 - 1;
    let mut tip = ScenarioGame::new(3, 2, 30, ScenarioWorld::default_prestate()).owned();
    tip.deadline = 2_000_000 + MAX_GAME_DEADLINE_LAG;
    let tip_target = tip.target();
    let mut foreign_anchor =
        ScenarioGame::new(4, u32::MAX, 15, ScenarioWorld::default_prestate()).claimable(0);
    foreign_anchor.deadline = 2_000_000;
    let foreign_anchor_target = foreign_anchor.target();
    for game in [root, old, won, tip, foreign_anchor] {
        world.add_game(game);
    }
    world.set_anchor_game(&foreign_anchor_target);
    world.set_horizons(130, 130);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    assert_eq!(tick.snapshot.canonical_head_index, Some(tip_target.factory_index));
    assert!(tick.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 130, parent_game_index: 3 }
    )));
    scenario.settle_scheduled(&tick).await.unwrap();
}

#[tokio::test]
async fn anchor_deadline_cutoff_never_skips_games_newer_than_the_anchor() {
    let world = ScenarioWorld::new();
    let mut old = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate());
    old.deadline = 1;
    let old_target = old.target();
    let mut anchor = ScenarioGame::new(1, u32::MAX, 20, ScenarioWorld::default_prestate());
    anchor.deadline = 2_000_000;
    let anchor_target = anchor.target();
    let mut newer = ScenarioGame::new(2, 1, 30, ScenarioWorld::default_prestate()).owned();
    newer.deadline = 2_000_000 + MAX_GAME_DEADLINE_LAG + 1;
    let newer_target = newer.target();
    for game in [old, anchor, newer] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(30, 30);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let bounded = scenario.tick().await.unwrap();
    assert!(
        world
            .l1_read_record(L1ReadBoundary::FactoryGame, &L1ReadTarget::Game(newer_target), 1,)
            .is_some()
    );
    assert_eq!(bounded.snapshot.canonical_head_index, Some(U256::from(2)));
    // The cutoff arms only once the walk reaches the anchor, behind which
    // old is permanently excluded: no later cycle ever re-reads it.
    scenario.settle_scheduled(&bounded).await.unwrap();
    world.mine_block();
    let resumed = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&resumed).await.unwrap();
    assert!(
        world
            .l1_read_record(L1ReadBoundary::FactoryGame, &L1ReadTarget::Game(old_target), 2)
            .is_none()
    );
}

#[tokio::test]
async fn discovery_retains_an_owned_late_child_but_not_an_invalid_claim() {
    let world = ScenarioWorld::new();
    let mut parent = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned();
    parent.standing = GameStanding { blacklisted: true, retired: false };
    let mut own_late = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).challenged();
    own_late.creator = ScenarioWorld::proposer_address();
    own_late.deadline = 1_500;
    let own_late_target = own_late.target();
    let mut bad_claim = ScenarioGame::new(2, 0, 30, B256::repeat_byte(0xf1));
    bad_claim.creator = LISTED_CREATOR;
    bad_claim.root_claim = B256::repeat_byte(0x52);
    let bad_claim_target = bad_claim.target();
    for game in [parent, own_late, bad_claim] {
        world.add_game(game);
    }
    world.set_horizons(30, 30);
    let mut config = listed_creator_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let bounded = scenario.tick().await.unwrap();
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameLifecycle,
                &L1ReadTarget::Game(own_late_target.clone()),
                1,
            )
            .is_some()
    );
    assert!(bounded.snapshot.pending_games.is_empty());
    assert!(!bounded.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ProveGame { .. }
    )));
    scenario.settle_scheduled(&bounded).await.unwrap();

    world.mine_block();
    let resumed = scenario.tick().await.unwrap();
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameLifecycle,
                &L1ReadTarget::Game(bad_claim_target),
                2,
            )
            .is_none()
    );
    assert!(resumed.snapshot.pending_games.is_empty());
    scenario.settle_scheduled(&resumed).await.unwrap();
}

#[tokio::test]
async fn registered_registry_rejection_falls_back_without_suppressing_defense() {
    let world = ScenarioWorld::new();
    let anchor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
    let anchor_target = anchor.target();
    let mut parent = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).owned();
    parent.proposal_status = ProposalStatus::Challenged;
    parent.deadline = u64::MAX;
    parent.anchor_state_registry = Address::repeat_byte(0x70);
    parent.registered_parent_standing = Some(GameStanding { blacklisted: false, retired: true });
    for game in [anchor, parent] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.rotate_registered_registry(Address::repeat_byte(0x71));
    world.set_horizons(120, 120);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world, config).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    assert_eq!(tick.snapshot.canonical_head_index, Some(U256::from(1)));
    assert!(tick.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProveGame { factory_index, .. }
            if factory_index == U256::from(1)
    )));
    assert!(tick.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 120, parent_game_index: u32::MAX }
    )));
    scenario.settle_scheduled(&tick).await.unwrap();
}

#[tokio::test]
async fn creation_recheck_at_latest_block_rejects_a_freshly_disallowed_parent() {
    let world = ScenarioWorld::new();
    let ancestor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).owned();
    let ancestor_target = ancestor.target();
    let parent = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).owned();
    let alternate = ScenarioGame::new(2, u32::MAX, 15, ScenarioWorld::default_prestate()).owned();
    for game in [ancestor, parent, alternate] {
        world.add_game(game);
    }
    world.set_horizons(120, 120);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.sync_l1_confirmations = 1;
    world.mine_block();
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let created = scenario.tick().await.unwrap();
    assert!(created.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 120, parent_game_index: 1 }
    )));
    scenario.settle_scheduled(&created).await.unwrap();

    world.set_horizons(220, 220);
    world.update_game(&ancestor_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    let rechecked = scenario.tick().await.unwrap();
    // The pinned sync (lagging one block behind the blacklist) still plans
    // against the healthy parent, but the latest-block ancestry recheck
    // inside plan_game_creation catches the fresh disallowance first,
    // rejects the submission, and recomputes the canonical head itself.
    assert_eq!(rechecked.snapshot.canonical_head_index, Some(U256::from(2)));
    assert!(!rechecked.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { .. } | OperationSummary::ReconcileCreation { .. }
    )));
    assert!(
        world
            .action_record(&ActionTarget::Create { sequence_number: 220, parent_game_index: 1 }, 2,)
            .is_none()
    );
    let completions = scenario.settle_scheduled(&rechecked).await.unwrap();
    assert!(
        completions.iter().all(|completion| completion.outcome == TaskCompletionOutcome::Success)
    );

    world.mine_block();
    let resumed = scenario.tick().await.unwrap();
    assert_eq!(resumed.snapshot.canonical_head_index, Some(U256::from(2)));
    assert!(resumed.scheduled.iter().any(|scheduled| matches!(
        scheduled.operation,
        OperationSummary::ProposeGame { sequence_number: 115, parent_game_index: 2 }
    )));
    scenario.settle_scheduled(&resumed).await.unwrap();
}

#[tokio::test]
async fn creation_task_rechecks_ancestry_before_dispatch() {
    let world = ScenarioWorld::new();
    let ancestor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate());
    let ancestor_target = ancestor.target();
    let parent = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
    for game in [ancestor, parent] {
        world.add_game(game);
    }
    world.set_horizons(20, 20);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let synced = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&synced).await.unwrap();

    world.update_game(&ancestor_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    world.set_horizons(120, 120);
    scenario.proposer.handle_game_creation(120, 1).await.unwrap();

    assert!(
        world
            .action_record(&ActionTarget::Create { sequence_number: 120, parent_game_index: 1 }, 1)
            .is_none()
    );
}

#[tokio::test]
async fn prove_recheck_at_latest_block_skips_submission_for_a_disallowed_ancestor() {
    let world = ScenarioWorld::new();
    let ancestor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate());
    let ancestor_target = ancestor.target();
    let mut own_game = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).challenged();
    own_game.creator = ScenarioWorld::proposer_address();
    own_game.deadline = 5_000;
    let own_target = own_game.target();
    for game in [ancestor, own_game] {
        world.add_game(game);
    }
    world.set_horizons(20, 20);
    world.block_proof(own_target.clone(), 1, ProofOutcome::Success, "prove parked");
    let mut config = scenario_config();
    config.sync_l1_confirmations = 1;
    world.mine_block();
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let started = scenario.tick().await.unwrap();
    let prove_id = started.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProveGame { address, .. } if *address == own_target.address
        )
    });
    scenario.wait_for_proof_barrier(prove_id, &own_target, 1).await.unwrap();
    scenario.settle(&started.task_ids_except(prove_id)).await.unwrap();

    world.update_game(&ancestor_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    scenario.release_proof_barrier(&own_target, 1).unwrap();
    let completions = scenario.settle(&[prove_id]).await.unwrap();
    // The proof itself completes (it was already computing when the
    // ancestor was freshly disallowed at latest), but the pre-submit
    // recheck against the latest block skips the actual prove() call.
    assert_eq!(completions[0].outcome, TaskCompletionOutcome::Success);
    assert_eq!(world.proof_record(&own_target, 1).unwrap().lifecycle, ProofLifecycle::Succeeded);
    assert!(world.action_record(&ActionTarget::Prove(own_target), 1).is_none());
}

#[tokio::test]
async fn settled_disallowed_ancestor_is_retained_while_a_descendant_is_cached() {
    let world = ScenarioWorld::new();
    let anchor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
    let anchor_target = anchor.target();
    let mut ancestor = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).claimable(0);
    ancestor.status = GameStatus::DefenderWins;
    ancestor.proposal_status = ProposalStatus::Resolved;
    ancestor.standing = GameStanding { blacklisted: true, retired: false };
    let ancestor_target = ancestor.target();
    let mut descendant = ScenarioGame::new(2, 1, 30, ScenarioWorld::default_prestate());
    descendant.proposal_status = ProposalStatus::Challenged;
    descendant.deadline = u64::MAX;
    let descendant_target = descendant.target();
    for game in [anchor, ancestor, descendant] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(30, 30);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let first = scenario.tick().await.unwrap();
    assert_eq!(first.snapshot.canonical_head_index, Some(U256::ZERO));
    assert!(!first.scheduled.iter().any(|scheduled| {
        matches!(
            scheduled.operation,
            OperationSummary::ProposeGame { parent_game_index: 1 | 2, .. }
        ) || matches!(
            scheduled.operation,
            OperationSummary::ProveGame { factory_index, .. }
                if factory_index == U256::from(2)
        )
    }));
    scenario.settle_scheduled(&first).await.unwrap();

    world.mine_block();
    let second = scenario.tick().await.unwrap();
    assert_eq!(second.snapshot.canonical_head_index, Some(U256::ZERO));
    assert!(
        world
            .l1_read_record(L1ReadBoundary::GameLifecycle, &L1ReadTarget::Game(ancestor_target), 2,)
            .is_some()
    );
    assert!(!second.scheduled.iter().any(|scheduled| {
        matches!(
            scheduled.operation,
            OperationSummary::ProposeGame { parent_game_index: 1 | 2, .. }
        ) || matches!(
            scheduled.operation,
            OperationSummary::ProveGame { factory_index, .. }
                if factory_index == descendant_target.factory_index
        )
    }));
    scenario.settle_scheduled(&second).await.unwrap();
}

#[tokio::test]
async fn settled_intermediary_preserves_later_ancestry_change() {
    let world = ScenarioWorld::new();
    let anchor = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
    let anchor_target = anchor.target();
    let ancestor =
        ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).owned().claimable(0);
    let ancestor_target = ancestor.target();
    let intermediary =
        ScenarioGame::new(2, 1, 25, ScenarioWorld::default_prestate()).owned().claimable(0);
    let mut descendant = ScenarioGame::new(3, 2, 30, B256::repeat_byte(0xf1)).owned();
    descendant.proposal_status = ProposalStatus::Challenged;
    descendant.deadline = u64::MAX;
    for game in [anchor, ancestor, intermediary, descendant] {
        world.add_game(game);
    }
    world.set_anchor_game(&anchor_target);
    world.set_horizons(30, 30);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let clean = scenario.tick().await.unwrap();
    assert_eq!(clean.snapshot.canonical_head_index, Some(U256::from(3)));
    scenario.settle_scheduled(&clean).await.unwrap();

    world.update_game(&ancestor_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    world.mine_block();
    let blocked = scenario.tick().await.unwrap();
    assert_eq!(blocked.snapshot.canonical_head_index, Some(U256::ZERO));
    assert!(!blocked.scheduled.iter().any(|scheduled| {
        matches!(
            scheduled.operation,
            OperationSummary::ProposeGame { parent_game_index: 1..=3, .. }
        ) || matches!(
            scheduled.operation,
            OperationSummary::ProveGame { factory_index, .. }
                if factory_index == U256::from(3)
        )
    }));
    scenario.settle_scheduled(&blocked).await.unwrap();
}

#[tokio::test]
async fn challenger_wins_refund_recovers_the_creation_bond_for_an_inherited_own_game() {
    let world = ScenarioWorld::new();
    let parent = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).claimable(0);
    let mut own = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate()).challenged();
    own.creator = ScenarioWorld::proposer_address();
    own.deadline = 1_500;
    own.standing = GameStanding { blacklisted: true, retired: false };
    let target = own.target();
    let address = own.address;
    for game in [parent, own] {
        world.add_game(game);
    }
    world.set_horizons(20, 20);
    world.set_latest_l1_time(2_000);
    world.mine_block();
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let resolved = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&resolved).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game } if game == address
    ));
    let resolved = world.observation();
    let game = resolved.games.iter().find(|game| game.address == address).unwrap();
    assert_eq!(game.status, GameStatus::ChallengerWins);
    assert_eq!(game.bond.credit, U256::ZERO);
    assert_eq!(game.bond.refund_mode_credit, U256::from(2));

    world.set_latest_l1_time(resolved.latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1);
    let unlock = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unlock).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target.clone()), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: address, amount: U256::from(2) }
    );
    let unlocked = world.observation();
    let game = unlocked.games.iter().find(|game| game.address == address).unwrap();
    assert_eq!(game.bond.bond_distribution_mode, BondDistributionMode::Refund);
    let delay = game.bond.delay.to::<u64>();

    world.set_latest_l1_time(unlocked.latest_l1.timestamp + delay);
    let payout = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&payout).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target), 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game: address, amount: U256::from(2) }
    );
}

#[tokio::test]
async fn restart_rediscovers_an_own_blacklisted_loser_and_claims_its_refund() {
    let world = ScenarioWorld::new();
    let mut game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    game.creator = ScenarioWorld::proposer_address();
    let target = game.target();
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();
    world.update_game(&target, |game| {
        game.status = GameStatus::ChallengerWins;
        game.proposal_status = ProposalStatus::Resolved;
        game.finalized = true;
        game.standing = GameStanding { blacklisted: true, retired: false };
        game.bond.bond_distribution_mode = BondDistributionMode::Undecided;
        game.bond.refund_mode_credit = U256::from(2);
    });

    scenario.restart().await.unwrap();
    let restarted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&restarted).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target.clone()), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: address, amount: U256::from(2) }
    );
    let unlocked = world.observation();
    let delay =
        unlocked.games.iter().find(|game| game.address == address).unwrap().bond.delay.to::<u64>();
    world.set_latest_l1_time(unlocked.latest_l1.timestamp + delay);
    let payout = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&payout).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target), 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game: address, amount: U256::from(2) }
    );
}

#[tokio::test]
async fn restart_rediscovers_an_own_blacklisted_invalid_claim_and_claims_its_refund() {
    let world = ScenarioWorld::new();
    let mut game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    game.creator = ScenarioWorld::proposer_address();
    let target = game.target();
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();
    world.update_game(&target, |game| {
        game.was_respected = false;
        game.deadline = 0;
        game.standing = GameStanding { blacklisted: true, retired: false };
    });

    scenario.restart().await.unwrap();
    let resolution = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&resolution).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::Resolve(target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game: address }
    );

    let resolved = world.observation();
    world.set_latest_l1_time(resolved.latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1);
    let unlock = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unlock).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: address, amount: U256::from(2) }
    );
}

#[tokio::test]
async fn restart_recovers_a_blacklisted_game_despite_permanent_superroot_failure() {
    let world = ScenarioWorld::new();
    let mut game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    game.creator = ScenarioWorld::proposer_address();
    let target = game.target();
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();
    world.update_game(&target, |game| {
        game.deadline = 0;
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    world.script_next_superroot(1, SuperRootOutcome::TransportFailure);

    scenario.restart().await.unwrap();
    let resolution = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&resolution).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::Resolve(target), 1).unwrap().effect,
        CommittedEffect::Resolved { game: address }
    );
}

#[tokio::test]
async fn proposer_created_loser_without_blacklisting_is_closed_then_evicted() {
    let world = ScenarioWorld::new();
    let mut game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    game.creator = ScenarioWorld::proposer_address();
    game.status = GameStatus::ChallengerWins;
    game.proposal_status = ProposalStatus::Resolved;
    game.finalized = true;
    game.bond.refund_mode_credit = U256::from(2);
    let target = game.target();
    let address = game.address;
    // A later anchor puts the lost game behind the trust boundary, so no link retention applies.
    let anchor = ScenarioGame::new(1, u32::MAX, 2, ScenarioWorld::default_prestate()).claimable(0);
    let anchor_target = anchor.target();
    world.add_game(game);
    world.add_game(anchor);
    world.set_anchor_game(&anchor_target);
    world.set_horizons(2, 2);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let closed = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&closed).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target.clone()), 1).unwrap().effect,
        CommittedEffect::Closed { game: address }
    );
    assert_eq!(
        world.observation().games[0].bond.bond_distribution_mode,
        BondDistributionMode::Normal
    );

    world.mine_block();
    let evicted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&evicted).await.unwrap();
    world.mine_block();
    let still_evicted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&still_evicted).await.unwrap();
    assert!(world.action_record(&ActionTarget::ClaimCredit(target.clone()), 2).is_none());
    assert!(
        world
            .l1_read_record(L1ReadBoundary::GameLifecycle, &L1ReadTarget::Game(target), 3)
            .is_none()
    );
}

/// After a key rotation the old signer's finalized winner owes the current signer nothing, but
/// it is still closed, so it can become the anchor.
#[tokio::test]
async fn listed_creator_winner_is_closed_without_signer_credit() {
    let world = ScenarioWorld::new();
    let mut game =
        ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate()).claimable(0);
    game.creator = LISTED_CREATOR;
    game.bond.bond_distribution_mode = BondDistributionMode::Undecided;
    let target = game.target();
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut scenario = ScenarioHarness::new(world.clone(), listed_creator_config()).await.unwrap();

    let tick = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&tick).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target), 1).unwrap().effect,
        CommittedEffect::Closed { game: address }
    );
}

#[tokio::test]
async fn proposer_created_loser_blacklisted_before_close_recovers_its_refund() {
    let world = ScenarioWorld::new();
    let mut game = ScenarioGame::new(0, u32::MAX, 1, ScenarioWorld::default_prestate());
    game.creator = ScenarioWorld::proposer_address();
    game.status = GameStatus::ChallengerWins;
    game.proposal_status = ProposalStatus::Resolved;
    game.bond.refund_mode_credit = U256::from(2);
    let target = game.target();
    let address = game.address;
    world.add_game(game);
    world.set_horizons(1, 1);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    // Still inside the airgap: the game cannot close yet, but stays tracked.
    let waiting = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&waiting).await.unwrap();
    assert!(world.action_record(&ActionTarget::ClaimCredit(target.clone()), 1).is_none());

    world.update_game(&target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
        game.finalized = true;
    });
    world.mine_block();
    let refunded = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&refunded).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(target), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: address, amount: U256::from(2) }
    );
    assert_eq!(
        world.observation().games[0].bond.bond_distribution_mode,
        BondDistributionMode::Refund
    );
}

#[tokio::test]
async fn retained_refund_root_keeps_a_foreign_child_record_and_drops_it_without_closing() {
    let world = ScenarioWorld::new();
    let mut root = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate());
    root.creator = ScenarioWorld::proposer_address();
    root.standing = GameStanding { blacklisted: true, retired: false };
    let foreign_child = ScenarioGame::new(1, 0, 20, B256::repeat_byte(0xf1));
    let child_target = foreign_child.target();
    let child_address = foreign_child.address;
    for game in [root, foreign_child] {
        world.add_game(game);
    }
    world.set_horizons(20, 20);
    // The root's validation fails, so discovery retains it through the blacklisted-refund path
    // after its foreign child was already cached as a record.
    world.script_next_superroot(10, SuperRootOutcome::TransportFailure);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameLifecycle,
                &L1ReadTarget::Game(child_target.clone()),
                1,
            )
            .is_some()
    );

    world.update_game(&child_target, |game| {
        game.status = GameStatus::ChallengerWins;
        game.proposal_status = ProposalStatus::Resolved;
        game.finalized = true;
    });
    world.mine_block();
    let removed = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&removed).await.unwrap();
    assert!(world.action_record(&ActionTarget::ClaimCredit(child_target.clone()), 1).is_none());
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameLifecycle,
                &L1ReadTarget::Game(child_target.clone()),
                2,
            )
            .is_some()
    );
    world.mine_block();
    let after = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&after).await.unwrap();
    assert!(!scenario.proposer.state.read().await.games.contains_key(&child_target.factory_index));
    assert!(
        world
            .l1_read_record(L1ReadBoundary::GameLifecycle, &L1ReadTarget::Game(child_target), 3)
            .is_none()
    );
    assert!(world.action_records().iter().all(|record| !matches!(
        record.effect,
        CommittedEffect::Closed { game } if game == child_address
    )));
}

#[tokio::test]
async fn unprovable_proof_retains_the_owned_refund_root_and_its_descendants() {
    let world = ScenarioWorld::new();
    let mut root =
        ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate()).challenged();
    root.creator = ScenarioWorld::proposer_address();
    root.deadline = 5_000;
    let root_target = root.target();
    let descendant = ScenarioGame::new(1, 0, 20, B256::repeat_byte(0xf1));
    let descendant_target = descendant.target();
    for game in [root, descendant] {
        world.add_game(game);
    }
    world.set_horizons(20, 20);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    config.sync_l1_confirmations = 1;
    world.mine_block();
    world.block_proof(root_target.clone(), 1, ProofOutcome::Unprovable, "unprovable parked");
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();

    let started = scenario.tick().await.unwrap();
    let prove_id = started.task_id_for(|operation| {
        matches!(
            operation,
            OperationSummary::ProveGame { address, .. } if *address == root_target.address
        )
    });
    scenario.wait_for_proof_barrier(prove_id, &root_target, 1).await.unwrap();
    scenario.settle(&started.task_ids_except(prove_id)).await.unwrap();

    world.update_game(&root_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    scenario.release_proof_barrier(&root_target, 1).unwrap();
    let completions = scenario.settle(&[prove_id]).await.unwrap();
    assert_eq!(completions[0].outcome, TaskCompletionOutcome::TerminallyUnprovable);

    world.mine_block();
    let pruned = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&pruned).await.unwrap();
    // The foreign descendant stays cached for lifecycle-only polling.
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameLifecycle,
                &L1ReadTarget::Game(descendant_target),
                2,
            )
            .is_some()
    );
    assert!(
        world
            .l1_read_record(
                L1ReadBoundary::GameLifecycle,
                &L1ReadTarget::Game(root_target.clone()),
                2,
            )
            .is_some()
    );

    world.set_latest_l1_time(5_001);
    world.mine_block();
    let resolution = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&resolution).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(root_target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game } if game == root_target.address
    ));

    let resolved = world.observation();
    world.set_latest_l1_time(resolved.latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1);
    world.mine_block();
    let unlock = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unlock).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(root_target.clone()), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: root_target.address, amount: U256::from(2) }
    );

    let unlocked = world.observation();
    let game = unlocked.games.iter().find(|game| game.address == root_target.address).unwrap();
    world.set_latest_l1_time(unlocked.latest_l1.timestamp + game.bond.delay.to::<u64>());
    world.mine_block();
    let payout = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&payout).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(root_target.clone()), 2).unwrap().effect,
        CommittedEffect::ClaimPaid { game: root_target.address, amount: U256::from(2) }
    );
}

#[tokio::test]
async fn restart_preserves_a_blacklisted_owned_child_of_a_foreign_loser() {
    let world = ScenarioWorld::new();
    let parent = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate());
    let parent_target = parent.target();
    let mut child = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
    child.creator = ScenarioWorld::proposer_address();
    let child_target = child.target();
    for game in [parent, child] {
        world.add_game(game);
    }
    world.set_horizons(20, 20);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();
    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();

    world.update_game(&parent_target, |game| {
        game.status = GameStatus::ChallengerWins;
        game.proposal_status = ProposalStatus::Resolved;
        game.finalized = true;
    });
    world.update_game(&child_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    scenario.restart().await.unwrap();

    let recovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&recovered).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(child_target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game } if game == child_target.address
    ));

    let resolved = world.observation();
    world.set_latest_l1_time(resolved.latest_l1.timestamp + SCENARIO_GAME_FINALITY_DELAY + 1);
    let unlock = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&unlock).await.unwrap();
    assert_eq!(
        world.action_record(&ActionTarget::ClaimCredit(child_target.clone()), 1).unwrap().effect,
        CommittedEffect::ClaimUnlocked { game: child_target.address, amount: U256::from(2) }
    );
}

#[tokio::test]
async fn standing_failure_defers_pruning_an_owned_refund_child() {
    let world = ScenarioWorld::new();
    let parent = ScenarioGame::new(0, u32::MAX, 10, ScenarioWorld::default_prestate());
    let parent_target = parent.target();
    let mut child = ScenarioGame::new(1, 0, 20, ScenarioWorld::default_prestate());
    child.creator = ScenarioWorld::proposer_address();
    let child_target = child.target();
    for game in [parent, child] {
        world.add_game(game);
    }
    world.set_horizons(20, 20);
    let mut config = scenario_config();
    config.proposal_interval_seconds = 100;
    let mut scenario = ScenarioHarness::new(world.clone(), config).await.unwrap();
    let discovered = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&discovered).await.unwrap();

    world.update_game(&parent_target, |game| {
        game.status = GameStatus::ChallengerWins;
        game.proposal_status = ProposalStatus::Resolved;
    });
    world.update_game(&child_target, |game| {
        game.standing = GameStanding { blacklisted: true, retired: false };
    });
    world.script_l1_fault(
        L1ReadBoundary::GameStanding,
        L1ReadTarget::Game(child_target.clone()),
        2,
    );
    let faulted = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&faulted).await.unwrap();
    assert!(world.action_record(&ActionTarget::Resolve(child_target.clone()), 1).is_none());

    world.mine_block();
    let retried = scenario.tick().await.unwrap();
    scenario.settle_scheduled(&retried).await.unwrap();
    assert!(matches!(
        world.action_record(&ActionTarget::Resolve(child_target.clone()), 1).unwrap().effect,
        CommittedEffect::Resolved { game } if game == child_target.address
    ));
}

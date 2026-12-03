//! Core proposer: state sync, canonical-head selection, and the
//! creation/resolution/bond-claim/proving task scheduler.
//!
//! Ported from op-succinct's `fault-proof/src/proposer.rs` (@ 13716c2c),
//! adapted for the super-root `ZKDisputeGame`: supernode-sourced claims,
//! `parentIndex || superRootProof` extraData, creator-plus-prestate ownership, and
//! two-phase `DelayedWETH` bond claiming. The proving scheduler defends
//! challenged games and, in fast finality mode, proves owned games while
//! they are still unchallenged, via [`crate::proving`].

use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::ProviderBuilder;
use alloy_transport_http::reqwest::Url;
use anyhow::{Context, Result, anyhow, bail};
use kona_sp1_host_utils::metrics::MetricsGauge;
use kona_sp1_super_range_executor::HostInputs;
use sp1_sdk::HashableKey;
use tokio::{
    sync::{Mutex, OnceCell, RwLock},
    time,
};
use tracing::Instrument;

use crate::{
    L1Provider, TxErrorExt, ZK_GAME_TYPE,
    adapters::{
        ProductionActionExecutor, ProductionL1View, ProductionL2BlockSource, ProductionProofEngine,
        ProductionSuperRootSource, SystemQueryTime,
    },
    config::{PrestatePrograms, ProofProviderKind, ProposalSafety, ProposerConfig, load_prestate},
    contract::{
        BondDistributionMode, DisputeGameFactory::DisputeGameFactoryInstance, GameStatus,
        ProposalStatus,
    },
    metrics::{ProposerGauge, record_deadline_passed, record_proof_requests, token_balance},
    ports::{
        ActionExecutor, BondState, ClaimPreflight, GameLifecycle, L1View, ProofEngine, ProofInputs,
        QueryTime, SuperRootSource,
    },
    prover::{ProofKeys, ProofProvider, setup_proof_keys},
    proving::{
        GameProofInputs, LogProofSettings, fetch_span_responses, is_unprovable, prepare_data_dir,
        response_trusted,
    },
    signer::SignerLock,
    superroot::{SuperrootClient, zk_extra_data},
    tx_sender::FeeCaps,
    verifier::check_verifier_hash,
};

#[cfg(test)]
mod scenario;

/// Default cutoff between a game's deadline and the anchor game's deadline, in seconds.
/// Configurable for factory discovery and pending-game eviction.
pub const MAX_GAME_DEADLINE_LAG: u64 = 60 * 60 * 24 * 14; // 14 days

/// Maximum lead of a game's L2 timestamp over local safe, in seconds.
const MAX_FUTURE_GAME_TIMESTAMP_LAG: u64 = 60 * 60 * 24 * 14; // 14 days

/// Nonzero identifier assigned to a proposer task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct TaskId(NonZeroU64);

impl TaskId {
    fn allocate(next_task_id: &AtomicU64) -> Self {
        let task_id = next_task_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |task_id| {
                if task_id == 0 { None } else { task_id.checked_add(1) }
            })
            .expect("task ID counter must be nonzero and not exhausted");
        Self(NonZeroU64::new(task_id).expect("task ID was validated before allocation"))
    }

    const fn get(self) -> u64 {
        self.0.get()
    }
}

type TaskHandle = tokio::task::JoinHandle<Result<TaskSuccess>>;
type TaskMap = HashMap<TaskId, (TaskHandle, OperationSummary)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum TaskClass {
    Creation,
    Proving,
    Resolution,
    Claim,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ProvingPurpose {
    Defense,
    FastFinality,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum OperationTarget {
    Creation { sequence_number: u64, parent_game_index: u32 },
    Game { factory_index: U256, address: Address },
    AllGames,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TaskDeduplicationKey {
    Creation,
    Proving(Address),
    Resolution,
    Claim,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum OperationSummary {
    ProposeGame { sequence_number: u64, parent_game_index: u32 },
    ReconcileCreation { sequence_number: u64, parent_game_index: u32 },
    ProveGame { factory_index: U256, address: Address, purpose: ProvingPurpose },
    ResolutionSweep,
    ClaimSweep,
}

impl OperationSummary {
    const fn class(&self) -> TaskClass {
        match self {
            Self::ProposeGame { .. } | Self::ReconcileCreation { .. } => TaskClass::Creation,
            Self::ProveGame { .. } => TaskClass::Proving,
            Self::ResolutionSweep => TaskClass::Resolution,
            Self::ClaimSweep => TaskClass::Claim,
        }
    }

    const fn target(&self) -> OperationTarget {
        match self {
            Self::ProposeGame { sequence_number, parent_game_index } |
            Self::ReconcileCreation { sequence_number, parent_game_index } => {
                OperationTarget::Creation {
                    sequence_number: *sequence_number,
                    parent_game_index: *parent_game_index,
                }
            }
            Self::ProveGame { factory_index, address, .. } => {
                OperationTarget::Game { factory_index: *factory_index, address: *address }
            }
            Self::ResolutionSweep | Self::ClaimSweep => OperationTarget::AllGames,
        }
    }

    const fn deduplication_key(&self) -> TaskDeduplicationKey {
        match self {
            Self::ProposeGame { .. } | Self::ReconcileCreation { .. } => {
                TaskDeduplicationKey::Creation
            }
            Self::ProveGame { address, .. } => TaskDeduplicationKey::Proving(*address),
            Self::ResolutionSweep => TaskDeduplicationKey::Resolution,
            Self::ClaimSweep => TaskDeduplicationKey::Claim,
        }
    }
}

/// Action eligibility: `Deferred` waits for sync; `Ineligible` abandons the action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActionEligibility {
    Eligible,
    Deferred,
    Ineligible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskSuccess {
    Completed,
    TerminallyUnprovable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TaskFailureClass {
    ReturnedError(String),
    Panicked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TaskCompletionOutcome {
    Success,
    TerminallyUnprovable,
    Failed(TaskFailureClass),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskCompletion {
    pub(crate) task_id: TaskId,
    pub(crate) class: TaskClass,
    pub(crate) target: OperationTarget,
    pub(crate) outcome: TaskCompletionOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActiveTaskSummary {
    pub(crate) task_id: TaskId,
    pub(crate) class: TaskClass,
    pub(crate) target: OperationTarget,
    pub(crate) operation: OperationSummary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScheduledOperation {
    pub(crate) task_id: TaskId,
    pub(crate) operation: OperationSummary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncDisposition {
    Advanced,
    UnchangedConfirmedHead,
    ConfirmedHeadRegressed { observed_number: u64 },
    ConfirmedBlockUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AncestryDecision {
    Allowed,
    UnsupportedAnchor,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LastSuccessfulSync {
    pinned_l1: crate::ports::L1BlockRef,
    ancestry_decision: AncestryDecision,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StateSyncOutcome {
    disposition: SyncDisposition,
    ancestry_decision: AncestryDecision,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CompactGameSummary {
    pub(crate) factory_index: U256,
    pub(crate) address: Address,
    pub(crate) parent_index: u32,
    pub(crate) sequence_number: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InFlightCreationSummary {
    pub(crate) sequence_number: u64,
    pub(crate) parent_game_index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CycleSnapshot {
    pub(crate) last_successful_pinned_l1: Option<crate::ports::L1BlockRef>,
    pub(crate) sync_disposition: SyncDisposition,
    pub(crate) anchor: Option<CompactGameSummary>,
    pub(crate) canonical_head_index: Option<U256>,
    pub(crate) canonical_head_sequence_number: Option<u64>,
    pub(crate) pending_games: Vec<CompactGameSummary>,
    pub(crate) in_flight_creation: Option<InFlightCreationSummary>,
    pub(crate) active_tasks: Vec<ActiveTaskSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CycleResult {
    pub(crate) snapshot: CycleSnapshot,
    pub(crate) completions: Vec<TaskCompletion>,
    pub(crate) scheduled: Vec<ScheduledOperation>,
}

/// Proposer identity for version tracking and startup logging.
#[derive(Clone, Debug)]
pub struct ProposerIdentity {
    /// Release version, e.g. `1.2.3`, or `0.0.0-dev` for an unreleased build.
    pub version: String,
    /// Short commit SHA of the build, or `unknown` for an unreleased build.
    pub commit: String,
}

impl ProposerIdentity {
    /// Creates a new `ProposerIdentity`.
    pub fn new() -> Self {
        Self {
            version: crate::version::version().to_string(),
            commit: crate::version::short_sha().to_string(),
        }
    }

    /// Logs the proposer identity and prestate artifact source at startup.
    pub fn log_startup_info(&self, prestates_url: &Url) {
        tracing::info!(
            version = %self.version,
            commit = %self.commit,
            prestates_url = %kona_sources::redacted_url(prestates_url),
            "proposer identity",
        );
    }
}

impl Default for ProposerIdentity {
    fn default() -> Self {
        Self::new()
    }
}

/// Represents a dispute game in the on-chain game DAG.
///
/// Games form a directed acyclic graph where each game builds upon a parent game, extending the
/// chain with a new proposed output root. The proposer tracks these games to determine when to
/// propose new games, defend existing ones, resolve completed games and claim bonds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    /// Index of the game in the `DisputeGameFactory`.
    pub index: U256,
    /// On-chain address of the game contract.
    pub address: Address,
    /// Factory index of the parent game this game extends (`u32::MAX` for anchor-rooted games).
    pub parent_index: u32,
    /// Super-root timestamp of the proposal (`l2SequenceNumber()`).
    pub l2_sequence_number: u64,
    /// On-chain lifecycle status of the game (in progress / resolved).
    pub status: GameStatus,
    /// ZK dispute game proposal status (unchallenged, challenged, proven, etc.).
    pub proposal_status: ProposalStatus,
    /// Claim deadline as an L1 timestamp in seconds.
    pub deadline: u64,
    /// Whether the proposer should try to resolve this game next resolution cycle.
    pub should_attempt_to_resolve: bool,
    /// Whether the proposer should try to claim this game's bond next claim cycle.
    pub should_attempt_to_claim_bond: bool,
    /// The game implementation's `absolutePrestate()` (the program vkey).
    /// Informational for the create path; the defend path selects the
    /// proving program by it.
    pub absolute_prestate: B256,
    /// The game's creator address (`gameCreator()`). Ownership starts here: games whose creator
    /// is the signer or listed in `OP_ZK_PROPOSER_OWNED_CREATORS` are owned, and so are adopted
    /// copies (see `ProposerState::is_owned`).
    pub creator: Address,
    /// The game's own `DelayedWETH` address, from its immutable args. Bond
    /// reads and claims bind this address, not the currently registered one:
    /// gameArgs can rotate across upgrades and each game holds its bond in
    /// the WETH it was created with.
    pub weth: Address,
    /// The game's own `AnchorStateRegistry` address, from its immutable
    /// args. Finality checks for this game bind this address.
    pub anchor_state_registry: Address,
    /// Whether the game's own `AnchorStateRegistry` last reported it blacklisted
    /// or retired. A disallowed game can never be extended from or proven.
    pub disallowed: bool,
}

impl From<&Game> for CompactGameSummary {
    fn from(game: &Game) -> Self {
        Self {
            factory_index: game.index,
            address: game.address,
            parent_index: game.parent_index,
            sequence_number: game.l2_sequence_number,
        }
    }
}

/// Central cache of the proposer's view of dispute games.
///
/// Tracks:
/// - `anchor_game`: the latest anchor fetched from the registry
/// - `canonical_head_index`/`canonical_head_sequence_number`: the best known game for scheduling
///   work
/// - `cursor`: Highest factory index processed in the prior sync. Each incremental sync walks
///   backward from the latest index to this value, then sets it to the new latest index.
/// - `games`: cached metadata for every tracked game keyed by index
/// - `pending_games`: games excluded from the DAG until they can be validated
/// - `invalid_games`: factory indices made permanently ineligible by invalid or untrusted ancestry
/// - `adopted`: games from other creators the proposer treats as its own
#[derive(Default)]
struct ProposerState {
    anchor_game: Option<Game>,
    canonical_head_index: Option<U256>,
    canonical_head_sequence_number: Option<u64>,
    cursor: Cursor,
    games: HashMap<U256, Game>,
    /// Games whose super-root data is unavailable or untrusted. Kept across
    /// incremental syncs so descendants remain ineligible until validation completes.
    pending_games: HashMap<U256, CompactGameSummary>,
    invalid_games: HashSet<U256>,
    /// Addresses of games from creators we do not own that took the UUID of a create of ours.
    /// The same UUID means the same parent, timestamp, and claim, so such a copy is the game we
    /// planned and stands in for it. Rebuilt from the cache by [`Self::refresh_adoptions`].
    adopted: HashSet<Address>,
}

impl ProposerState {
    /// Returns all cached game indices reachable from `root_index`, including
    /// the root, in O(number of cached games).
    fn descendants_of(&self, root_index: U256) -> HashSet<U256> {
        let mut children = HashMap::<U256, Vec<U256>>::new();
        for game in self.games.values() {
            if game.parent_index != u32::MAX {
                children.entry(U256::from(game.parent_index)).or_default().push(game.index);
            }
        }

        let mut reachable = HashSet::new();
        let mut stack = vec![root_index];
        while let Some(index) = stack.pop() {
            if reachable.insert(index) &&
                let Some(descendants) = children.remove(&index)
            {
                stack.extend(descendants);
            }
        }
        reachable
    }

    /// Returns the cached subtree that is not protected by the registered anchor.
    fn ineligible_subtree(&self, root_index: U256) -> HashSet<U256> {
        let mut subtree = self.descendants_of(root_index);
        if let Some(anchor_index) = self.anchor_game.as_ref().map(|game| game.index) &&
            anchor_index != root_index &&
            subtree.contains(&anchor_index)
        {
            let trusted_subtree = self.descendants_of(anchor_index);
            subtree.retain(|index| !trusted_subtree.contains(index));
        }
        subtree
    }

    /// Marks a game and its untrusted cached subtree as permanently ineligible
    /// and returns every affected cached game address. Cached records stay for
    /// lifecycle work (resolution, closing, and bond claims) and leave the cache
    /// through normal terminal eviction.
    #[must_use]
    fn invalidate_subtree(&mut self, root_index: U256) -> Vec<Address> {
        let invalid_subtree = self.ineligible_subtree(root_index);
        self.invalid_games.extend(invalid_subtree.iter().copied());
        invalid_subtree
            .into_iter()
            .filter_map(|index| self.games.get(&index).map(|game| game.address))
            .collect()
    }

    /// Whether `game` and every known ancestor up to the registered anchor are free of pending
    /// validation, registry disallowance, and terminal invalidity. A pending link below one that
    /// resolved `DefenderWins` does not count: nothing below a won link can make it lose, and a
    /// restarted node may lack the super-root data to validate old links.
    fn ancestry_eligible(&self, game: &Game) -> bool {
        let anchor_index = self.anchor_game.as_ref().map(|anchor| anchor.index);
        if Some(game.index) == anchor_index {
            return true;
        }
        if game.disallowed ||
            self.invalid_games.contains(&game.index) ||
            self.pending_games.contains_key(&game.index)
        {
            return false;
        }
        let mut below_won = game.status == GameStatus::DefenderWins;
        let mut parent_index = game.parent_index;
        while parent_index != u32::MAX {
            let index = U256::from(parent_index);
            if Some(index) == anchor_index {
                return true;
            }
            if self.invalid_games.contains(&index) {
                return false;
            }
            if self.pending_games.contains_key(&index) {
                // Below a won link, a pending game ends the walk like a cache gap.
                return below_won;
            }
            let Some(ancestor) = self.games.get(&index) else {
                // Historical cache gaps fail open because discovery may stop before
                // ancestors that predate the registered anchor's retention horizon.
                return true;
            };
            if ancestor.disallowed {
                return false;
            }
            below_won |= ancestor.status == GameStatus::DefenderWins;
            // Factory indices are append-only, so ancestry must strictly decrease.
            if ancestor.parent_index != u32::MAX && ancestor.parent_index >= parent_index {
                return false;
            }
            parent_index = ancestor.parent_index;
        }
        true
    }

    /// The games a latest-block recheck must clear before `index` may be
    /// extended from or proven: the game itself and every cached ancestor up to
    /// (excluding) the registered anchor, nearest first. Returns `None` if a known
    /// link is pending, unless it is below one that resolved `DefenderWins` (see
    /// [`Self::ancestry_eligible`]), or malformed.
    fn eligibility_chain(&self, index: U256) -> Option<Vec<(U256, Address, Address)>> {
        let anchor_index = self.anchor_game.as_ref().map(|anchor| anchor.index);
        let mut chain = Vec::new();
        let mut below_won = false;
        let mut current_index = index;
        while Some(current_index) != anchor_index {
            if self.pending_games.contains_key(&current_index) {
                if below_won {
                    break;
                }
                return None;
            }
            let Some(game) = self.games.get(&current_index) else {
                break;
            };
            chain.push((game.index, game.address, game.anchor_state_registry));
            if game.parent_index == u32::MAX {
                break;
            }
            below_won |= game.status == GameStatus::DefenderWins;
            let parent_index = U256::from(game.parent_index);
            // Factory indices are append-only, so ancestry must strictly decrease.
            if parent_index >= current_index {
                return None;
            }
            current_index = parent_index;
        }
        Some(chain)
    }

    /// Whether a record must stay cached as ancestry: [`Self::has_child`], or it is ahead of the
    /// registered anchor (it may become the anchor, or hold a UUID creation must walk past).
    fn has_ancestry_dependent(&self, index: U256, pending_parents: &HashSet<U256>) -> bool {
        let Some(game) = self.games.get(&index) else {
            return false;
        };
        self.has_child(index, pending_parents) ||
            self.anchor_game
                .as_ref()
                .is_none_or(|anchor| game.l2_sequence_number > anchor.l2_sequence_number)
    }

    /// Whether a cached game other than the anchor, or a pending game, names `index` as parent.
    fn has_child(&self, index: U256, pending_parents: &HashSet<U256>) -> bool {
        let anchor_index = self.anchor_game.as_ref().map(|anchor| anchor.index);
        pending_parents.contains(&index) ||
            self.games.values().any(|child| {
                Some(child.index) != anchor_index && U256::from(child.parent_index) == index
            })
    }

    /// Owned, challenged, in-progress games as defense candidates, sorted by prove deadline
    /// ascending (closest to expiring first). Prestate and per-game dedup checks are applied by
    /// the defense scan.
    fn challenged_candidates(
        &self,
        owned_creators: &HashSet<Address>,
    ) -> Vec<(U256, Address, u64, B256, Address)> {
        let mut candidates = self
            .games
            .values()
            .filter(|game| game.status == GameStatus::InProgress)
            .filter(|game| matches!(game.proposal_status, ProposalStatus::Challenged))
            .filter(|game| self.is_owned(game, owned_creators))
            .filter(|game| self.ancestry_eligible(game))
            .map(|game| {
                (
                    game.index,
                    game.address,
                    game.deadline,
                    game.absolute_prestate,
                    game.anchor_state_registry,
                )
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable_by_key(|(_, _, deadline, _, _)| *deadline);
        candidates
    }

    /// Unchallenged, in-progress games of the signer's chain (created by `signer`, or adopted)
    /// as fast-finality candidates, sorted by challenge deadline ascending (closest to expiring
    /// first). Prestate, standing, and per-game dedup checks are applied by the scan.
    fn fast_finality_candidates(
        &self,
        signer: Address,
    ) -> Vec<(U256, Address, u64, B256, Address)> {
        let mut candidates = self
            .games
            .values()
            .filter(|game| game.status == GameStatus::InProgress)
            .filter(|game| matches!(game.proposal_status, ProposalStatus::Unchallenged))
            .filter(|game| self.signer_chain(game, signer))
            .filter(|game| self.ancestry_eligible(game))
            .map(|game| {
                (
                    game.index,
                    game.address,
                    game.deadline,
                    game.absolute_prestate,
                    game.anchor_state_registry,
                )
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable_by_key(|(_, _, deadline, _, _)| *deadline);
        candidates
    }

    /// Whether `game` is ours to extend, defend, resolve, and close: its creator is in the
    /// owned-creator set (the signer plus `OP_ZK_PROPOSER_OWNED_CREATORS`), or it is
    /// [adopted](Self::adopted). Defense and fast finality also need its prestate known.
    ///
    /// Claims are not gated by ownership: they stay credit-driven for the signer on every cached
    /// game. Validation and the refund of lost or invalid games use the creator alone.
    fn is_owned(&self, game: &Game, owned_creators: &HashSet<Address>) -> bool {
        owned_creators.contains(&game.creator) || self.adopted.contains(&game.address)
    }

    /// Whether fast finality may spend on `game`: created by `signer`, or adopted in place of a
    /// signer game.
    fn signer_chain(&self, game: &Game, signer: Address) -> bool {
        game.creator == signer || self.adopted.contains(&game.address)
    }

    /// Records the game at `address` as adopted when it is a copy.
    fn adopt(&mut self, address: Address, adoption: Adoption) {
        if adoption == Adoption::Copy {
            self.adopted.insert(address);
        }
    }

    /// Adopts the foreign ancestors of every owned game, a listed creator's included, down to an
    /// owned-creator game or, at or below the anchor, a settled one. Owned games' parents were
    /// picked by our proposer under the signer or a listed creator, so after a restart this
    /// re-adopts the copies adopted before it. Drops adoptions whose game left the cache, except
    /// `guarded`, the creation guard's game, which a lagging pin may not have cached yet.
    fn refresh_adoptions(&mut self, owned_creators: &HashSet<Address>, guarded: Address) {
        self.adopted.retain(|address| {
            *address == guarded || self.games.values().any(|game| game.address == *address)
        });
        let anchor_sequence_number = self.anchor_game.as_ref().map(|a| a.l2_sequence_number);
        let mut parents = self
            .games
            .values()
            .filter(|game| self.is_owned(game, owned_creators))
            .map(|game| game.parent_index)
            .collect::<Vec<_>>();
        while let Some(parent_index) = parents.pop() {
            if parent_index == u32::MAX {
                continue;
            }
            let Some(parent) = self.games.get(&U256::from(parent_index)) else {
                continue;
            };
            // An in-progress copy below an anchor on another branch can still lose and take our
            // games with it.
            let settled_below_anchor = parent.status != GameStatus::InProgress &&
                anchor_sequence_number.is_some_and(|seq| parent.l2_sequence_number <= seq);
            if settled_below_anchor || owned_creators.contains(&parent.creator) {
                continue;
            }
            if self.adopted.insert(parent.address) {
                parents.push(parent.parent_index);
            }
        }
    }

    /// Drops all cached state tied to the prior factory history and returns
    /// the removed game addresses.
    #[must_use]
    fn reset_factory_cache(&mut self) -> Vec<Address> {
        self.anchor_game = None;
        self.canonical_head_index = None;
        self.cursor = Cursor::none();
        let removed_addresses = self.games.drain().map(|(_, game)| game.address).collect();
        self.pending_games.clear();
        self.invalid_games.clear();
        removed_addresses
    }

    /// Whether every link from `game` down to the registered anchor (may be foreign), a root, or an
    /// owned game that resolved `DefenderWins` is [owned](Self::is_owned). Nothing below a won
    /// link can still lose. A missing parent fails closed.
    fn owned_lineage(&self, game: &Game, owned_creators: &HashSet<Address>) -> bool {
        let anchor_index = self.anchor_game.as_ref().map(|anchor| anchor.index);
        let mut link = game;
        loop {
            if Some(link.index) == anchor_index {
                return true;
            }
            if !self.is_owned(link, owned_creators) {
                return false;
            }
            if link.parent_index == u32::MAX || link.status == GameStatus::DefenderWins {
                return true;
            }
            let parent_index = U256::from(link.parent_index);
            // Factory indices are append-only, so ancestry must strictly decrease.
            if parent_index >= link.index {
                return false;
            }
            let Some(parent) = self.games.get(&parent_index) else {
                return false;
            };
            link = parent;
        }
    }

    /// Selects the canonical head: the highest-sequence head candidate, or the anchor when there
    /// is none.
    ///
    /// A candidate is ancestry-eligible, has an [owned lineage](Self::owned_lineage), and with
    /// an anchor cached sits above the anchor's sequence number (the contract requires
    /// `parent.seq > anchor.seq`). With no anchor cached, the lineage walk cannot stop at an
    /// anchor, so only owned root chains count.
    fn select_canonical_head(&self, owned_creators: &HashSet<Address>) -> Option<Game> {
        let anchor_sequence_number = self.anchor_game.as_ref().map(|a| a.l2_sequence_number);
        self.games
            .values()
            .filter(|game| anchor_sequence_number.is_none_or(|seq| game.l2_sequence_number > seq))
            .filter(|game| self.ancestry_eligible(game))
            .filter(|game| self.owned_lineage(game, owned_creators))
            .max_by_key(|game| game.l2_sequence_number)
            .or(self.anchor_game.as_ref())
            .cloned()
    }
}

/// An unresolved game creation: the exact bytes of a `create` whose
/// confirmation timed out, so the transaction may still land. While a
/// record is set, new proposals are held; each tick the factory is
/// checked for the uuid (adopting our landed game) and the record clears
/// once the signer's pool holds no transactions, i.e. nothing of ours can
/// land anymore. The hold plus the factory's dedup on (gameType,
/// rootClaim, extraData) keep a stuck-then-included original from being
/// joined by a sibling at a fresh timestamp. In-memory only: a restart
/// with a create in flight keeps the pre-existing documented
/// double-submit-once risk.
#[derive(Clone, Debug)]
struct InFlightCreation {
    /// Root claim of the unresolved create.
    root_claim: B256,
    /// Exact extraData bytes sent (pins parent, timestamp, and proof).
    extra_data: Vec<u8>,
    /// Super-root timestamp of the unresolved create (guard arming).
    sequence_number: u64,
    /// Parent game index, for logging.
    parent_game_index: u32,
}

/// The game the creation guard waits for, and the factory uuid inputs that find it on L1.
#[derive(Clone, Debug)]
struct CreationGuard {
    address: Address,
    /// Creation holds at or below this sequence number while the guard is armed.
    sequence_number: u64,
    root_claim: B256,
    extra_data: Vec<u8>,
}

/// What a usable game at the uuid of a create of ours is to the proposer
/// ([`Proposer::uuid_occupant`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Adoption {
    /// Created by an owned creator.
    Owned,
    /// Created by another address: a copy, [adopted](ProposerState::adopted) when the guard is
    /// armed on it.
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClaimPreflightDecision {
    Submit,
    Close,
    AlreadyClaimed,
    AwaitMaturity { withdrawal_timestamp: U256 },
}

fn classify_claim_preflight(
    preflight: &ClaimPreflight,
    refundable: bool,
) -> ClaimPreflightDecision {
    let (Ok(mode), Ok(credit), Ok(refund_credit), Ok(withdrawal)) = (
        &preflight.bond_distribution_mode,
        &preflight.credit,
        &preflight.refund_mode_credit,
        &preflight.withdrawal,
    ) else {
        return ClaimPreflightDecision::Submit;
    };
    let credit = if refundable && *mode == BondDistributionMode::Undecided {
        *refund_credit
    } else {
        *credit
    };
    if credit != U256::ZERO {
        return ClaimPreflightDecision::Submit;
    }
    if withdrawal.amount == U256::ZERO {
        // Nothing owed: `claimCredit` still closes an open game instead of reverting.
        return if *mode == BondDistributionMode::Undecided {
            ClaimPreflightDecision::Close
        } else {
            ClaimPreflightDecision::AlreadyClaimed
        };
    }
    ClaimPreflightDecision::AwaitMaturity { withdrawal_timestamp: withdrawal.timestamp }
}

struct GameDiscovery {
    anchor_deadline: Option<u64>,
    invalid_game_ids: Vec<U256>,
    newly_pending: Vec<CompactGameSummary>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GameSyncTarget {
    index: U256,
    address: Address,
    weth: Address,
    anchor_state_registry: Address,
    absolute_prestate: B256,
    creator: Address,
    /// [`ProposerState::is_owned`].
    owned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
enum GameSyncFacts {
    InProgress {
        index: U256,
        lifecycle: GameLifecycle,
        parent_status: GameStatus,
        /// [Owned](ProposerState::is_owned) with a known prestate.
        owned_provable: bool,
        proposer_created: bool,
    },
    /// A resolved game of either outcome, tracked until it is closed and our
    /// credit is fully withdrawn.
    Resolved {
        index: U256,
        game_address: Address,
        lifecycle: GameLifecycle,
        bond: BondState,
        canonical_head_index: Option<U256>,
        /// [`ProposerState::is_owned`].
        owned: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GameSyncRetention {
    CanonicalHead,
    Anchor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GameSyncAction {
    Update {
        index: U256,
        lifecycle: GameLifecycle,
        should_attempt_to_resolve: bool,
        should_attempt_to_claim_bond: bool,
        retention: Option<GameSyncRetention>,
    },
    Remove {
        index: U256,
        lifecycle: GameLifecycle,
        /// Whether a game ahead of the anchor stays cached as future ancestry (see
        /// [`ProposerState::has_ancestry_dependent`]). False keeps it only for a cached child.
        keep_ahead_of_anchor: bool,
    },
}

fn classify_game_sync(
    facts: GameSyncFacts,
    now_ts: u64,
    anchor_address: Address,
    disallowed: bool,
) -> Result<GameSyncAction> {
    match facts {
        GameSyncFacts::InProgress {
            index,
            lifecycle,
            parent_status,
            owned_provable,
            proposer_created,
        } => {
            let (clock_expired_or_proven, winning) = match lifecycle.proposal_status {
                ProposalStatus::Unchallenged => {
                    let expired = now_ts > lifecycle.deadline;
                    (expired, expired)
                }
                ProposalStatus::Challenged => (now_ts > lifecycle.deadline, false),
                ProposalStatus::UnchallengedAndValidProofProvided |
                ProposalStatus::ChallengedAndValidProofProvided => (true, true),
                ProposalStatus::Resolved => (false, false),
            };
            // Resolvable once the parent is resolved: immediately under a losing
            // parent, otherwise after the clock expires or a proof lands.
            let resolvable = match parent_status {
                GameStatus::ChallengerWins => true,
                GameStatus::DefenderWins => clock_expired_or_proven,
                GameStatus::InProgress => false,
            };
            // Resolve only when it unlocks a bond we track:
            // - Owned winner: the parent won and this game won (unchallenged past its deadline, or
            //   proven), and the game is ours with a known prestate, so its creator can claim.
            // - Signer-created owned game: any resolvable outcome, so a lost game can be closed
            //   (and refunded if disallowed before it closes).
            // - Signer-created disallowed game: under any prestate, to recover its refund-mode
            //   credit.
            // A foreign game is never resolved by us, even a winner.
            Ok(GameSyncAction::Update {
                index,
                lifecycle,
                should_attempt_to_resolve: (parent_status == GameStatus::DefenderWins &&
                    winning &&
                    owned_provable) ||
                    (proposer_created && (owned_provable || disallowed) && resolvable),
                should_attempt_to_claim_bond: false,
                retention: None,
            })
        }
        GameSyncFacts::Resolved {
            index,
            game_address,
            lifecycle,
            bond,
            canonical_head_index,
            owned,
        } => {
            // No close-only call is sent for a foreign non-anchor record; it leaves once the
            // signer holds no credit in it. A won one stays while ahead of the anchor, unless it
            // is in refund mode and can never become the anchor; a lost one only for a cached
            // child.
            if !owned &&
                anchor_address != game_address &&
                bond.claimable_credit(disallowed) == U256::ZERO &&
                bond.withdrawal_amount == U256::ZERO
            {
                return Ok(GameSyncAction::Remove {
                    index,
                    lifecycle,
                    keep_ahead_of_anchor: lifecycle.status != GameStatus::ChallengerWins &&
                        bond.bond_distribution_mode != BondDistributionMode::Refund,
                });
            }
            let withdrawal_ts = bond.withdrawal_timestamp.try_into().unwrap_or(u64::MAX);
            let weth_delay = bond.delay.try_into().context("DelayedWETH delay exceeds u64")?;
            let bond_action = bond_claim_action(
                lifecycle.is_finalized,
                bond.bond_distribution_mode != BondDistributionMode::Undecided,
                bond.claimable_credit(disallowed),
                bond.withdrawal_amount,
                withdrawal_ts,
                weth_delay,
                now_ts,
            );
            let (should_attempt_to_claim_bond, retention) = match bond_action {
                BondClaimAction::Unlock | BondClaimAction::Close | BondClaimAction::Payout => {
                    (true, None)
                }
                BondClaimAction::Wait => (false, None),
                BondClaimAction::Done if canonical_head_index == Some(index) => {
                    (false, Some(GameSyncRetention::CanonicalHead))
                }
                BondClaimAction::Done if anchor_address == game_address => {
                    (false, Some(GameSyncRetention::Anchor))
                }
                BondClaimAction::Done => {
                    return Ok(GameSyncAction::Remove {
                        index,
                        lifecycle,
                        keep_ahead_of_anchor: true,
                    });
                }
            };
            Ok(GameSyncAction::Update {
                index,
                lifecycle,
                should_attempt_to_resolve: false,
                should_attempt_to_claim_bond,
                retention,
            })
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct MissedDeadline {
    game_address: Address,
    is_defense: bool,
    deadline: u64,
}

/// Core proposer service: syncs the on-chain game DAG, creates and defends games,
/// resolves finished ones, and claims bonds.
#[derive(Clone)]
pub struct Proposer {
    /// Proposer configuration loaded at startup.
    pub config: ProposerConfig,
    /// Cached proposer address used by policy and proof public inputs.
    proposer_address: Address,
    /// Read-only L1 observations consumed by proposer policy.
    l1_view: Arc<dyn L1View>,
    /// Host query time used for current super-root requests.
    query_time: Arc<dyn QueryTime>,
    /// Super-root observations used by proposal and proof policy.
    superroot_source: Arc<dyn SuperRootSource>,
    /// Witness collection and SP1 proof execution.
    proof_engine: Arc<dyn ProofEngine>,
    /// Serialized transaction submission and receipt decoding.
    action_executor: Arc<dyn ActionExecutor>,
    /// Prestate program cache: loaded ELFs keyed by `absolutePrestate()`
    /// hash, fetched from `OP_ZK_PROPOSER_PRESTATES_URL` on demand (see [`PrestateCache`]).
    pub prestates: Arc<PrestateCache>,
    tasks: Arc<tokio::sync::Mutex<TaskMap>>,
    next_task_id: Arc<AtomicU64>,
    proof_retry_requested: Arc<AtomicBool>,
    state: Arc<RwLock<ProposerState>>,
    /// Proposer identity for hardfork safety.
    pub identity: ProposerIdentity,
    /// Creators whose games this proposer owns: the signer plus
    /// `OP_ZK_PROPOSER_OWNED_CREATORS`.
    owned_creators: Arc<HashSet<Address>>,
    /// Pinned L1 block and ancestry policy from the last successful full sync.
    last_successful_sync: Arc<RwLock<Option<LastSuccessfulSync>>>,
    /// The game the creation guard waits for; matched by address on subtree removal and reorg.
    /// It holds creation while the pinned sync cache lags behind our latest create.
    creation_guard: Arc<tokio::sync::Mutex<Option<CreationGuard>>>,
    /// Exact bytes of a create whose confirmation timed out and whose fate
    /// is unknown (see [`InFlightCreation`]).
    in_flight_creation: Arc<tokio::sync::Mutex<Option<InFlightCreation>>>,
    /// The registered game args' `maxProveDuration`, read once during
    /// `try_init`. Used for the deadline-approaching warning tier only;
    /// per-game deadlines come from `claimData` each sync.
    max_prove_duration: Arc<OnceCell<u64>>,
    /// The registered game args' `maxChallengeDuration`, read once during
    /// `try_init`. Used for the deadline-approaching warning tier of
    /// fast-finality proving only; per-game deadlines come from `claimData`
    /// each sync.
    max_challenge_duration: Arc<OnceCell<u64>>,
    /// Games found permanently unprovable (claim diverged from the
    /// supernode view, or required L1 beyond the game's L1 head). Skipped
    /// by the proving scans without re-fetching their spans. In-memory
    /// only: a restart re-evaluates (upstream-parity statelessness).
    undefendable: Arc<Mutex<HashSet<Address>>>,
    /// Process-local misses, retained until the game leaves the cache. A restart can count an
    /// expired window again; windows that open and close between observations are not counted.
    missed_deadlines: Arc<Mutex<HashSet<MissedDeadline>>>,
}

impl std::fmt::Debug for Proposer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proposer")
            .field("config", &self.config)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl Proposer {
    /// Creates a proposer from resolved configuration and dependencies.
    pub async fn new(
        config: ProposerConfig,
        signer: SignerLock,
        factory: DisputeGameFactoryInstance<L1Provider>,
        proof_provider: ProofProvider,
    ) -> Result<Self> {
        let l1_provider = ProviderBuilder::default().connect_http(config.l1_rpc.clone());
        let prestates = Arc::new(PrestateCache::new(config.prestates_url.clone()));
        let host_inputs = Arc::new(HostInputs {
            l1_node_address: config.l1_rpc.to_string(),
            l1_beacon_address: config.l1_beacon_rpc.to_string(),
            l2_node_addresses: config.l2_rpcs.iter().map(Url::to_string).collect(),
            rollup_config_paths: config.rollup_config_paths.clone(),
            l1_config_path: config.l1_config_path.clone(),
            dependency_set_path: config.dependency_set_path.clone(),
        });
        let l1_view = Arc::new(ProductionL1View::new(
            l1_provider.clone(),
            factory.clone(),
            config.l1_rpc.clone(),
        ));
        let proposer_address = signer.address();
        let superroot_source =
            Arc::new(ProductionSuperRootSource::new(SuperrootClient::new(&config.superroot_rpcs)?));
        let l2 = Arc::new(ProductionL2BlockSource::connect(&config.l2_rpcs).await?);
        if let Some(data_dir) = &config.data_dir {
            prepare_data_dir(data_dir)?;
        }
        let proof_engine = Arc::new(ProductionProofEngine::new(
            proof_provider,
            host_inputs,
            config.range_split_count,
            config.max_concurrent_range_proofs,
            l2,
            LogProofSettings {
                path: config.log_path,
                range_gas_limit: config.proof_provider_config.range_gas_limit,
                log_gas_limit: config.proof_provider_config.log_gas_limit,
                max_stdin_bytes: config.max_stdin_bytes,
                data_dir: config.data_dir.clone(),
                testing_max_range_chains: config.testing_max_range_chains,
            },
        ));
        let action_executor = Arc::new(ProductionActionExecutor::new(
            signer,
            l1_provider,
            factory,
            Duration::from_secs(config.tx_confirmation_timeout),
            Self::fee_caps_for(&config),
        ));
        Self::new_with_dependencies(
            config,
            proposer_address,
            l1_view,
            Arc::new(SystemQueryTime),
            superroot_source,
            proof_engine,
            action_executor,
            prestates,
        )
        .await
    }

    /// Creates a proposer with crate-private observation dependencies.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_with_dependencies(
        config: ProposerConfig,
        proposer_address: Address,
        l1_view: Arc<dyn L1View>,
        query_time: Arc<dyn QueryTime>,
        superroot_source: Arc<dyn SuperRootSource>,
        proof_engine: Arc<dyn ProofEngine>,
        action_executor: Arc<dyn ActionExecutor>,
        prestates: Arc<PrestateCache>,
    ) -> Result<Self> {
        let identity = ProposerIdentity::new();
        identity.log_startup_info(&config.prestates_url);
        if config.owned_creators.contains(&proposer_address) {
            tracing::warn!(
                %proposer_address,
                "OP_ZK_PROPOSER_OWNED_CREATORS lists the signer, which is always owned; list the rotated-out signer instead"
            );
        }
        let mut owned_creators = HashSet::from([proposer_address]);
        owned_creators.extend(config.owned_creators.iter().copied());
        tracing::info!(?owned_creators, "Owning games from these creators");

        Ok(Self {
            config,
            proposer_address,
            l1_view,
            query_time,
            superroot_source,
            proof_engine,
            action_executor,
            prestates,
            tasks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            next_task_id: Arc::new(AtomicU64::new(1)),
            proof_retry_requested: Arc::new(AtomicBool::new(false)),
            state: Arc::new(RwLock::new(ProposerState::default())),
            identity,
            owned_creators: Arc::new(owned_creators),
            last_successful_sync: Arc::new(RwLock::new(None)),
            creation_guard: Arc::new(tokio::sync::Mutex::new(None)),
            in_flight_creation: Arc::new(tokio::sync::Mutex::new(None)),
            max_prove_duration: Arc::new(OnceCell::new()),
            max_challenge_duration: Arc::new(OnceCell::new()),
            undefendable: Arc::new(Mutex::new(HashSet::new())),
            missed_deadlines: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Registers process-wide SIGUSR1 recovery. Call before advertising readiness.
    #[cfg(unix)]
    pub fn install_proof_retry_signal(self: &Arc<Self>) -> Result<()> {
        let mut signal =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                .context("register SIGUSR1 proof retry handler")?;
        let proposer = Arc::clone(self);
        tokio::spawn(async move {
            while signal.recv().await.is_some() {
                proposer.proof_retry_requested.store(true, Ordering::Relaxed);
            }
        });
        Ok(())
    }

    async fn retry_terminal_proofs(&self) {
        let active_games: HashSet<_> = self
            .tasks
            .lock()
            .await
            .values()
            .filter_map(|(_, operation)| match operation.deduplication_key() {
                TaskDeduplicationKey::Proving(address) => Some(address),
                _ => None,
            })
            .collect();
        let mut reset_games = Vec::new();
        let mut busy_games = Vec::new();
        for game in self.state.read().await.games.values() {
            if active_games.contains(&game.address) {
                busy_games.push(game.address);
                continue;
            }
            let requests = self.proof_engine.retry_terminal_requests(game.address);
            if requests > 0 {
                reset_games.push(game.address);
                tracing::info!(game_address = %game.address, requests, "Reset terminal proof requests");
            }
        }
        tracing::info!(?reset_games, ?busy_games, "Processed terminal proof retry");
    }

    /// Runs the proposer indefinitely.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        self.try_init().await?;

        // Spawn a dedicated task for continuous metrics collection
        self.spawn_metrics_collector();

        let mut interval = time::interval(Duration::from_secs(self.config.fetch_interval));
        loop {
            interval.tick().await;

            if let Err(e) = self.cycle().await {
                tracing::warn!("Failed to sync proposer state: {:?}", e);
                continue;
            }
            self.log_task_stats().await;
        }
    }

    /// Runs one no-sleep proposer cycle.
    pub(crate) async fn cycle(&self) -> Result<CycleResult> {
        let sync_outcome = self.sync_state().await.inspect_err(|_| {
            ProposerGauge::DefenseDeadlineRemainingSeconds.set(f64::NAN);
        })?;
        if sync_outcome.ancestry_decision == AncestryDecision::Blocked ||
            matches!(
                sync_outcome.disposition,
                SyncDisposition::ConfirmedHeadRegressed { .. } |
                    SyncDisposition::ConfirmedBlockUnavailable
            )
        {
            ProposerGauge::DefenseDeadlineRemainingSeconds.set(f64::NAN);
        }
        let completions = self.reap_completed_tasks().await;
        if sync_outcome.ancestry_decision != AncestryDecision::Blocked &&
            self.proof_retry_requested.swap(false, Ordering::Relaxed)
        {
            self.retry_terminal_proofs().await;
        }
        let planned = self.determine_pending_operations(sync_outcome.ancestry_decision).await;
        let snapshot = self.cycle_snapshot(sync_outcome.disposition).await;
        let scheduled = self.spawn_planned_operations(planned).await;
        Ok(CycleResult { snapshot, completions, scheduled })
    }

    /// Runs startup validations with retries before entering main loop.
    pub async fn try_init(&self) -> Result<()> {
        let mut interval = time::interval(Duration::from_secs(self.config.fetch_interval));
        let mut retry_count = 0u32;

        loop {
            match self.validate_and_init().await {
                Ok(()) => break,
                Err(e) => {
                    retry_count += 1;
                    if retry_count == 1 {
                        tracing::error!(attempt = retry_count, error = %e, "Startup validations failed");
                    } else {
                        tracing::warn!(
                            attempt = retry_count,
                            error = %e,
                            "Startup validations still pending, retrying..."
                        );
                    }
                    interval.tick().await;
                }
            }
        }

        Ok(())
    }

    /// Validates startup and initializes state.
    pub async fn validate_and_init(&self) -> Result<()> {
        let anchor_sequence_number = self.startup_validations().await?;
        self.state.write().await.canonical_head_sequence_number = Some(anchor_sequence_number);
        Ok(())
    }

    /// Runs one-time startup validations before the proposer begins normal operations.
    /// Returns the validated anchor sequence number.
    async fn startup_validations(&self) -> Result<u64> {
        // Validate the registered game args decode and load the registered
        // prestate's programs.
        let game_args = self.l1_view.registered_game_args(BlockId::latest()).await?;
        if !self.prestates.ensure_loaded(game_args.absolute_prestate).await {
            // Not fatal: creation stays paused until the artifacts appear
            // under OP_ZK_PROPOSER_PRESTATES_URL (PrestateCache::ensure_loaded logged why).
            tracing::warn!(
                registered = %game_args.absolute_prestate,
                "registered prestate programs unavailable; creation will pause"
            );
        }

        // Record the registered durations for the proving scans'
        // deadline-approaching warning tiers (per-game deadlines themselves
        // come from claimData each sync): maxProveDuration keys defense,
        // maxChallengeDuration keys fast finality.
        let _ = self.max_prove_duration.set(game_args.max_prove_duration);
        let _ = self.max_challenge_duration.set(game_args.max_challenge_duration);

        self.validated_anchor_timestamp().await
    }

    /// Whether proofs from the linked sp1-sdk verify on the raw SP1 verifier behind `adapter`.
    /// SP1 proofs carry the SDK circuit's selector, so a verifier for another circuit
    /// rejects every proof after the proving spend; callers skip the action instead. Mock
    /// mode only logs the hash: `MockSP1Verifier` accepts any bytes, and the read still
    /// proves the adapter wiring. Read failures propagate like any other L1 read.
    async fn verifier_compatible(&self, adapter: Address) -> Result<bool> {
        let actual = self.l1_view.verifier_hash(adapter).await?;
        if !self.config.proof_provider.proves_with_sp1() {
            tracing::debug!(%adapter, verifier_hash = %actual, "skipping SP1 verifier hash check in mock mode");
            return Ok(true);
        }
        Ok(check_verifier_hash(adapter, actual)
            .inspect_err(|mismatch| {
                tracing::error!(
                    %adapter,
                    expected = %mismatch.expected,
                    actual = %mismatch.actual,
                    circuit = mismatch.circuit,
                    "on-chain SP1 verifier rejects proofs from the linked sp1-sdk; re-pin the verifier or the SDK"
                );
            })
            .is_ok())
    }

    /// Return the timestamp only when the anchor matches a trusted supernode root.
    /// Registry and anchor reads share one L1 block hash; the supernode lookup uses
    /// the exact anchor timestamp. Failures log diagnostics and remain retryable.
    async fn validated_anchor_timestamp(&self) -> Result<u64> {
        let head = self
            .l1_view
            .latest_head()
            .await
            .and_then(|head| head.context("latest L1 block unavailable"))
            .inspect_err(|error| {
                tracing::warn!(%error, "cannot observe anchor L1 block");
            })?;
        let block = BlockId::hash(head.hash);
        let args = self.l1_view.registered_game_args(block).await.inspect_err(|error| {
            tracing::warn!(l1_block = ?head, %error, "cannot resolve anchor registry");
        })?;
        let registry = args.anchor_state_registry;
        let anchor = self.l1_view.anchor_root(registry, block).await.inspect_err(|error| {
            tracing::warn!(%registry, l1_block = ?head, %error, "cannot read anchor root");
        })?;
        if anchor.root == B256::ZERO {
            tracing::error!(
                %registry,
                l1_block = ?head,
                anchor_root = %anchor.root,
                sequence_number = %anchor.sequence_number,
                "anchor root is zero"
            );
            bail!("anchor validation: zero root");
        }
        let timestamp: u64 = anchor.sequence_number.try_into().map_err(|error| {
            tracing::error!(
                %registry,
                l1_block = ?head,
                anchor_root = %anchor.root,
                sequence_number = %anchor.sequence_number,
                %error,
                "anchor sequence number exceeds u64"
            );
            anyhow::anyhow!("anchor validation: timestamp exceeds u64")
        })?;
        let canonical =
            self.superroot_source.super_root_at_timestamp(timestamp).await.inspect_err(
                |error| {
                    tracing::warn!(
                        %registry,
                        l1_block = ?head,
                        anchor_root = %anchor.root,
                        timestamp,
                        %error,
                        "canonical anchor root unavailable"
                    );
                },
            )?;
        let Some(root) = canonical.root else {
            tracing::warn!(
                %registry,
                l1_block = ?head,
                anchor_root = %anchor.root,
                timestamp,
                "canonical anchor root missing"
            );
            bail!("anchor validation: canonical root missing");
        };
        if !response_trusted(&canonical.response) {
            tracing::warn!(
                %registry,
                l1_block = ?head,
                anchor_root = %anchor.root,
                timestamp,
                "canonical anchor root is not yet trusted"
            );
            bail!("anchor validation: canonical root untrusted");
        }
        if root.super_root != anchor.root {
            tracing::error!(
                %registry,
                l1_block = ?head,
                anchor_root = %anchor.root,
                expected_root = %root.super_root,
                timestamp,
                "anchor root disagrees with canonical super root"
            );
            bail!("anchor validation: root mismatch");
        }
        Ok(timestamp)
    }

    /// Synchronizes the proposer's cached view of the dispute-game tree with the on-chain state.
    ///
    /// Steps run in order:
    /// 1. `sync_games` discovers games, installs the registered anchor trust boundary, then prunes
    ///    and refreshes cached metadata.
    /// 2. `compute_canonical_head` recomputes the head game used for proposal selection.
    pub(crate) async fn sync_state(&self) -> Result<StateSyncOutcome> {
        // Pin one L1 block for the entire sync cycle so every state read sees a consistent
        // snapshot. Without this, load-balanced RPCs or a reorg can make related reads resolve
        // against different L1 states (e.g. credit vs anchorGame).
        // Ref: https://github.com/celo-org/op-succinct/issues/132
        let latest_block =
            self.l1_view.latest_head().await?.context("Failed to fetch latest L1 block")?;
        let confirmed_number =
            latest_block.number.saturating_sub(self.config.sync_l1_confirmations);

        // If L1 hasn't advanced past the last synced block, all on-chain state is identical.
        //
        // A lower confirmed number indicates backend regression from a load-balanced RPC, or a
        // deep L1 reorg past `sync_l1_confirmations`. This case is logged at WARN; equality stays
        // at DEBUG since it is the normal "L1 hasn't ticked" path.
        let previous_sync = *self.last_successful_sync.read().await;
        if let Some(previous_sync) =
            previous_sync.filter(|sync| confirmed_number <= sync.pinned_l1.number)
        {
            if confirmed_number < previous_sync.pinned_l1.number {
                tracing::warn!(
                    confirmed_number,
                    last_synced = previous_sync.pinned_l1.number,
                    "L1 confirmed head moved backwards (backend regression or deep reorg), skipping sync"
                );
                return Ok(StateSyncOutcome {
                    disposition: SyncDisposition::ConfirmedHeadRegressed {
                        observed_number: confirmed_number,
                    },
                    ancestry_decision: previous_sync.ancestry_decision,
                });
            }
            tracing::debug!(
                confirmed_number,
                last_synced = previous_sync.pinned_l1.number,
                "L1 head unchanged, skipping sync"
            );
            return Ok(StateSyncOutcome {
                disposition: SyncDisposition::UnchangedConfirmedHead,
                ancestry_decision: previous_sync.ancestry_decision,
            });
        }

        // When no confirmation offset, use the latest block directly (single RPC response).
        // When offset > 0, fetch the confirmed block separately; if the backend hasn't
        // caught up, skip this cycle rather than pinning forward.
        let pinned_l1 = if self.config.sync_l1_confirmations == 0 {
            latest_block
        } else {
            match self.l1_view.block_ref(confirmed_number).await? {
                Some(block) => block,
                None => {
                    tracing::warn!(
                        confirmed_number,
                        "Confirmed block not available on this backend, skipping sync cycle"
                    );
                    return Ok(StateSyncOutcome {
                        disposition: SyncDisposition::ConfirmedBlockUnavailable,
                        ancestry_decision: previous_sync
                            .map_or(AncestryDecision::Blocked, |sync| sync.ancestry_decision),
                    });
                }
            }
        };
        let pinned_block = BlockId::hash(pinned_l1.hash);
        let pinned_timestamp = pinned_l1.timestamp;

        // Pull new games, install the registered anchor, and synchronize cached game statuses.
        let ancestry_decision = self.sync_games(pinned_block, pinned_timestamp).await?;

        // With the cached games and anchor synchronized, recompute the canonical head.
        self.compute_canonical_head().await;

        *self.last_successful_sync.write().await =
            Some(LastSuccessfulSync { pinned_l1, ancestry_decision });

        Ok(StateSyncOutcome { disposition: SyncDisposition::Advanced, ancestry_decision })
    }

    /// Synchronizes the game cache.
    ///
    /// 1. Discover new games: walk the factory backwards from the latest game to the cursor,
    ///    classifying each as valid / unsupported / invalid / pending, and stopping early once past
    ///    the anchor's deadline-lag cutoff. Games from creators this proposer does not own (other
    ///    than the registered anchor) are cached as trust-free records without validation. A fetch
    ///    failure aborts the sync cycle (the cursor is not advanced, so the range is re-walked next
    ///    cycle). If the registered anchor is still missing after pending-game revalidation, read
    ///    its type directly. An unsupported anchor permits only root creation and per-game proving;
    ///    a supported missing anchor triggers one cache reset and rescan, failing the sync if it
    ///    remains absent.
    /// 2. Tombstone invalid games and their cached subtrees; cached records stay for lifecycle work
    ///    but cannot be extended or proven. Invalid games created by this proposer are kept.
    /// 3. Re-validate pending games of owned creators (timestamps not yet safe from this node's
    ///    view, unavailable super-root data, or an untrusted root mismatch or past-l1Head
    ///    requirement); entries still pending past the anchor's deadline-lag cutoff are tombstoned
    ///    unless owned with a known prestate. Cached descendants remain available for lifecycle
    ///    work but cannot be extended or proven. A read failure while revalidating the registered
    ///    anchor aborts the cycle without clearing the pending entry or cache.
    /// 4. Adopt the foreign parents of owned games ([`ProposerState::refresh_adoptions`]), then
    ///    synchronize cached game lifecycle and non-anchor own-registry standing. Records we do not
    ///    own get lifecycle-only polls (no standing, parent, or prestate read). Apply actions: mark
    ///    owned winners and resolvable proposer-created games (owned or disallowed) for resolution,
    ///    tombstone the cached subtree below a newly lost game, claim normal or refund-mode credit
    ///    on any game, mark finalized open owned games and the anchor for `claimCredit` to close
    ///    them, and remove closed, fully claimed games (keeping the anchor and canonical head) and
    ///    foreign records the signer holds no credit in (a normal-mode winner only once the anchor
    ///    passes it). Per-game read failures skip only that game for the cycle.
    async fn sync_games(
        &self,
        pinned_block: BlockId,
        pinned_timestamp: u64,
    ) -> Result<AncestryDecision> {
        let pinned_latest_index = self.l1_view.latest_game_index(pinned_block).await?;
        ProposerGauge::FactoryLatestGameIndex
            .set(pinned_latest_index.map_or(-1.0, |i| i.to::<u64>() as f64));

        let Some(latest_factory_index) = pinned_latest_index else {
            let (removed_addresses, had_confirmed_factory_history) = {
                let mut state = self.state.write().await;
                // A first created game can exist at latest while a lagged confirmed pin still has
                // no entries. Only a concrete cursor proves confirmed history later disappeared.
                let had_confirmed_factory_history = state.cursor.index().is_some();
                (state.reset_factory_cache(), had_confirmed_factory_history)
            };
            for address in removed_addresses {
                self.proof_engine.clear(address);
            }
            if had_confirmed_factory_history {
                self.reset_creation_guard(None, "confirmed factory history became empty").await;
            }
            ProposerGauge::SyncCursor.set(-1.0);
            self.missed_deadlines.lock().await.clear();
            ProposerGauge::DefenseDeadlineRemainingSeconds.set(f64::INFINITY);
            return Ok(AncestryDecision::Allowed);
        };
        let latest_index = Cursor::from(latest_factory_index);
        let anchor_address = self.l1_view.registered_anchor_game(pinned_block).await?;
        let mut rescanned = false;
        let ancestry_decision = loop {
            let discovery =
                self.discover_new_games(latest_index.clone(), anchor_address, pinned_block).await?;
            ProposerGauge::SyncCursor
                .set(latest_index.index().map_or(-1.0, |i| i.to::<u64>() as f64));
            // Install the trust boundary before pruning invalid ancestors. On a cold
            // start, discovery has only just populated the registered anchor record.
            self.sync_anchor_game(anchor_address).await;
            self.prune_invalid_games(discovery.invalid_game_ids).await;
            self.revalidate_pending_games(
                &discovery.newly_pending,
                discovery.anchor_deadline,
                anchor_address,
                pinned_block,
            )
            .await?;
            // Re-read the anchor pointer because pending revalidation may have promoted the
            // registered anchor that discovery could not install on the first pass.
            self.sync_anchor_game(anchor_address).await;

            let anchor_missing = anchor_address != Address::ZERO &&
                self.state.read().await.anchor_game.as_ref().map(|game| game.address) !=
                    Some(anchor_address);
            if !anchor_missing {
                break AncestryDecision::Allowed;
            }
            if rescanned {
                bail!("registered anchor remained unavailable after factory rediscovery");
            }
            if self.l1_view.game_type(anchor_address, pinned_block).await? != ZK_GAME_TYPE {
                tracing::warn!(
                    ?anchor_address,
                    "Registered anchor has an unsupported game type; allowing roots and defense"
                );
                break AncestryDecision::UnsupportedAnchor;
            }

            tracing::warn!(
                ?anchor_address,
                "Registered anchor missing from cache; resetting factory discovery"
            );
            let removed_addresses = self.state.write().await.reset_factory_cache();
            self.reset_creation_guard_for_removed_games(
                &removed_addresses,
                "registered anchor missing from cache",
            )
            .await;
            for address in removed_addresses {
                self.proof_engine.clear(address);
            }
            rescanned = true;
        };

        {
            // Under the state lock, so a guard armed on a new adoption is seen with it.
            let mut state = self.state.write().await;
            let guarded = self
                .creation_guard
                .lock()
                .await
                .as_ref()
                .map_or(Address::ZERO, |guard| guard.address);
            state.refresh_adoptions(&self.owned_creators, guarded);
        }
        let (targets, known_prestates) = self.game_sync_targets().await;
        if targets.is_empty() {
            self.record_deadline_metrics(pinned_timestamp, &[], true).await;
            return Ok(ancestry_decision);
        }
        let anchor_index = self.state.read().await.anchor_game.as_ref().map(|game| game.index);

        let mut standings = Vec::with_capacity(targets.len());
        let mut actions = Vec::with_capacity(targets.len());
        let mut observed_indices = Vec::with_capacity(targets.len());
        let mut complete = true;
        for target in targets {
            let lifecycle_only = Some(target.index) != anchor_index && !target.owned;
            let index = target.index;
            let lifecycle =
                self.observe_game_sync(target, &known_prestates, lifecycle_only, pinned_block);
            let standing = async {
                if Some(index) == anchor_index {
                    Ok(Some(false))
                } else if lifecycle_only {
                    Ok(None)
                } else {
                    self.l1_view
                        .game_standing(target.address, target.anchor_state_registry, pinned_block)
                        .await
                        .map(|standing| Some(standing.disallowed()))
                }
            };
            let (lifecycle, standing) = tokio::join!(lifecycle, standing);
            let disallowed = match standing {
                Ok(Some(disallowed)) => {
                    standings.push((index, disallowed));
                    disallowed
                }
                Ok(None) => false,
                Err(error) => {
                    complete = false;
                    tracing::warn!(
                        game_index = %index,
                        error = %error,
                        "Game standing sync failed; skipping this game for this cycle"
                    );
                    ProposerGauge::GameSyncError.increment(1.0);
                    continue;
                }
            };
            match lifecycle.and_then(|facts| {
                classify_game_sync(facts, pinned_timestamp, anchor_address, disallowed)
            }) {
                Ok(action) => {
                    observed_indices.push(index);
                    actions.push(action);
                }
                Err(error) => {
                    complete = false;
                    tracing::warn!(
                        game_index = %index,
                        error = %error,
                        "Game status sync failed; skipping this game for this cycle"
                    );
                    ProposerGauge::GameSyncError.increment(1.0);
                }
            }
        }
        self.apply_game_sync_actions(standings, actions).await;
        self.record_deadline_metrics(pinned_timestamp, &observed_indices, complete).await;

        Ok(ancestry_decision)
    }

    /// Walks new factory entries and advances the cursor only when no fetch fails.
    async fn discover_new_games(
        &self,
        latest_index: Cursor,
        anchor_address: Address,
        pinned_block: BlockId,
    ) -> Result<GameDiscovery> {
        let (cursor, removed_addresses) = {
            let mut state = self.state.write().await;
            let current_cursor = state.cursor.clone();
            if latest_index < current_cursor {
                tracing::warn!(
                    latest_index = %latest_index,
                    current_cursor = %current_cursor,
                    "Factory reset suspected; resetting cursor to 0"
                );
                (Cursor::none(), Some(state.reset_factory_cache()))
            } else {
                (current_cursor, None)
            }
        };
        if let Some(removed_addresses) = removed_addresses {
            for address in removed_addresses {
                self.proof_engine.clear(address);
            }
            self.reset_creation_guard(None, "factory history was replaced").await;
        }

        let mut index = latest_index.clone();
        let mut anchor_deadline = None;
        let mut invalid_game_ids = Vec::new();
        let mut newly_pending = Vec::new();
        while index != cursor {
            let i = index.index().expect("must have an index here");
            let fetch_result = match self.fetch_game(i, anchor_address, pinned_block).await {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!(
                        game_index = %index,
                        error = %error,
                        "Game fetch failed; aborting the sync cycle"
                    );
                    ProposerGauge::GameSyncError.increment(1.0);
                    return Err(error);
                }
            };

            match fetch_result {
                GameFetchResult::ValidGame { game_address, deadline } => {
                    if game_address == anchor_address {
                        anchor_deadline = Some(deadline);
                    }
                    if let Some(anchor_d) = anchor_deadline &&
                        beyond_deadline_lag(
                            anchor_d,
                            deadline,
                            self.config.max_game_deadline_lag,
                        )
                    {
                        tracing::debug!(
                            game_index = %index,
                            game_address = ?game_address,
                            game_deadline = %deadline,
                            anchor_deadline = %anchor_d,
                            "Game deadline exceeds max lag from anchor: stopping incremental fetch"
                        );
                        break;
                    }
                }
                GameFetchResult::UnsupportedType { .. } |
                GameFetchResult::LifecycleOnly { .. } |
                GameFetchResult::AlreadyExists => {}
                GameFetchResult::InvalidGame { index } => {
                    invalid_game_ids.push(index);
                }
                GameFetchResult::Pending {
                    index,
                    game_address,
                    parent_index,
                    sequence_number,
                    ..
                } => {
                    newly_pending.push(CompactGameSummary {
                        factory_index: index,
                        address: game_address,
                        parent_index,
                        sequence_number,
                    });
                }
            }

            index.step_back();
        }

        self.state.write().await.cursor = latest_index;
        Ok(GameDiscovery { anchor_deadline, invalid_game_ids, newly_pending })
    }

    async fn prune_invalid_games(&self, invalid_game_ids: Vec<U256>) {
        if invalid_game_ids.is_empty() {
            return;
        }
        let mut state = self.state.write().await;
        let mut blocked_addresses = Vec::new();
        for index in invalid_game_ids {
            tracing::warn!(game_index = %index, "Tombstoning invalid game and its cached subtree");
            blocked_addresses.extend(state.invalidate_subtree(index));
        }
        self.reset_creation_guard_for_removed_games(
            &blocked_addresses,
            "tracked game was blocked by an invalid ancestor",
        )
        .await;
        drop(state);
        for address in blocked_addresses {
            self.proof_engine.clear(address);
        }
    }

    async fn reset_creation_guard(&self, expected: Option<Address>, reason: &'static str) {
        let mut guard = self.creation_guard.lock().await;
        let Some(current) = guard.as_ref() else {
            return;
        };
        if expected.is_some_and(|address| address != current.address) {
            return;
        }

        self.clear_creation_guard_locked(&mut guard, reason);
    }

    async fn reset_creation_guard_for_removed_games(
        &self,
        removed_addresses: &[Address],
        reason: &'static str,
    ) {
        let mut guard = self.creation_guard.lock().await;
        if !guard.as_ref().is_some_and(|current| removed_addresses.contains(&current.address)) {
            return;
        }

        self.clear_creation_guard_locked(&mut guard, reason);
    }

    fn clear_creation_guard_locked(&self, guard: &mut Option<CreationGuard>, reason: &'static str) {
        if let Some(cleared) = guard.take() {
            tracing::info!(cleared_address = ?cleared.address, reason, "Reset creation guard");
        }
    }

    fn clear_creation_guard_if_blocked(
        &self,
        state: &ProposerState,
        guard: &mut Option<CreationGuard>,
        reason: &'static str,
    ) {
        let Some(current) = guard.as_ref() else {
            return;
        };
        let blocked = state
            .games
            .values()
            .find(|game| game.address == current.address)
            .is_some_and(|game| !state.ancestry_eligible(game));
        if blocked {
            self.clear_creation_guard_locked(guard, reason);
        }
    }

    /// Arms the creation guard on `address` and adopts a copy there in the same state-lock
    /// section, so [`ProposerState::refresh_adoptions`] never sees one without the other.
    async fn arm_creation_guard(
        &self,
        sequence_number: u64,
        parent_game_index: u32,
        address: Address,
        root_claim: B256,
        extra_data: Vec<u8>,
        adoption: Adoption,
    ) {
        // Serialize with ancestry updates through the state lock. If the receipt
        // returns after its parent was invalidated or disallowed, re-arming this
        // guard would suppress fallback creation indefinitely at a frozen horizon.
        let mut state = self.state.write().await;
        let parent_became_blocked = if parent_game_index == u32::MAX {
            false
        } else {
            state
                .games
                .get(&U256::from(parent_game_index))
                .is_none_or(|parent| !state.ancestry_eligible(parent))
        };
        if parent_became_blocked {
            tracing::info!(
                sequence_number,
                parent_game_index,
                game_address = ?address,
                "Not arming creation guard: parent became blocked while receipt was pending"
            );
            return;
        }

        *self.creation_guard.lock().await =
            Some(CreationGuard { address, sequence_number, root_claim, extra_data });
        state.adopt(address, adoption);
    }

    async fn invalid_game_result(&self, index: U256, game_address: Address) -> GameFetchResult {
        self.reset_creation_guard(
            Some(game_address),
            "tracked game became terminal during discovery",
        )
        .await;
        GameFetchResult::InvalidGame { index }
    }

    /// Rejects a terminally invalid game. Games created by this proposer stay cached as
    /// lifecycle-only records so they can still be resolved, closed, and claimed.
    async fn terminal_invalid_game(&self, game: &Game) -> GameFetchResult {
        if game.creator == self.proposer_address {
            return self.retain_own_invalid_game(game, false).await;
        }
        self.invalid_game_result(game.index, game.address).await
    }

    /// Retains a proposer-created game awaiting validation when the registry already disallows
    /// it: it can never become valid ancestry, so recover its bond instead of waiting.
    async fn retain_disallowed_own_game(
        &self,
        game: &Game,
        pinned_block: BlockId,
    ) -> Result<Option<GameFetchResult>> {
        if game.creator != self.proposer_address ||
            !self
                .l1_view
                .game_standing(game.address, game.anchor_state_registry, pinned_block)
                .await?
                .disallowed()
        {
            return Ok(None);
        }
        Ok(Some(self.retain_own_invalid_game(game, true).await))
    }

    async fn retain_own_invalid_game(&self, game: &Game, disallowed: bool) -> GameFetchResult {
        let affected = {
            let mut state = self.state.write().await;
            state.games.insert(game.index, Game { disallowed, ..game.clone() });
            state.invalidate_subtree(game.index)
        };
        self.reset_creation_guard_for_removed_games(
            &affected,
            "tracked game retained for lifecycle recovery",
        )
        .await;
        for address in affected {
            self.proof_engine.clear(address);
        }
        tracing::info!(
            game_index = %game.index,
            game_address = ?game.address,
            disallowed,
            "Retaining proposer-created invalid game for lifecycle recovery"
        );
        GameFetchResult::LifecycleOnly { game_address: game.address, deadline: game.deadline }
    }

    /// Rechecks prior pending games; games first seen this cycle wait until the next sync.
    /// Loads each pending prestate before applying the eviction cutoff.
    async fn revalidate_pending_games(
        &self,
        newly_pending: &[CompactGameSummary],
        discovered_anchor_deadline: Option<u64>,
        anchor_address: Address,
        pinned_block: BlockId,
    ) -> Result<()> {
        let previously_pending = {
            let mut state = self.state.write().await;
            let previously_pending = state
                .pending_games
                .values()
                .filter(|pending_game| {
                    !newly_pending
                        .iter()
                        .any(|game| game.factory_index == pending_game.factory_index)
                })
                .cloned()
                .collect::<Vec<_>>();
            state
                .pending_games
                .extend(newly_pending.iter().cloned().map(|game| (game.factory_index, game)));
            previously_pending
        };
        let anchor_deadline = match discovered_anchor_deadline {
            Some(deadline) => Some(deadline),
            None => self.state.read().await.anchor_game.as_ref().map(|game| game.deadline),
        };

        for pending_game in previously_pending {
            let index = pending_game.factory_index;
            match self.fetch_game(index, anchor_address, pinned_block).await {
                Ok(GameFetchResult::Pending {
                    index,
                    game_address,
                    parent_index,
                    sequence_number,
                    deadline,
                    prestate,
                    creator,
                }) => {
                    self.state.write().await.pending_games.insert(
                        index,
                        CompactGameSummary {
                            factory_index: index,
                            address: game_address,
                            parent_index,
                            sequence_number,
                        },
                    );
                    let _ = self.prestates.ensure_loaded(prestate).await;
                    let owned = self.owned_creators.contains(&creator) &&
                        self.prestates.known_prestates().await.contains(&prestate);
                    if owned {
                        tracing::debug!(
                            game_index = %index,
                            "Keeping pending owned game re-checkable (eviction exempt)"
                        );
                    } else if let Some(anchor_deadline) = anchor_deadline &&
                        beyond_deadline_lag(
                            anchor_deadline,
                            deadline,
                            self.config.max_game_deadline_lag,
                        )
                    {
                        tracing::warn!(
                            game_index = %index,
                            game_deadline = deadline,
                            anchor_deadline,
                            "Tombstoning pending game after its deadline fell behind the anchor beyond the lag cutoff"
                        );
                        let blocked_addresses = {
                            let mut state = self.state.write().await;
                            state.pending_games.remove(&index);
                            let mut blocked_addresses = state.invalidate_subtree(index);
                            // Include both addresses in case the factory entry changed while
                            // pending.
                            blocked_addresses.extend([pending_game.address, game_address]);
                            blocked_addresses
                        };
                        self.reset_creation_guard_for_removed_games(
                            &blocked_addresses,
                            "pending tracked ancestry was tombstoned",
                        )
                        .await;
                        for address in blocked_addresses {
                            self.proof_engine.clear(address);
                        }
                    }
                }
                Ok(GameFetchResult::InvalidGame { index }) => {
                    let mut state = self.state.write().await;
                    state.pending_games.remove(&index);
                    let blocked_addresses = state.invalidate_subtree(index);
                    self.reset_creation_guard_for_removed_games(
                        &blocked_addresses,
                        "tracked game was blocked after pending revalidation",
                    )
                    .await;
                    drop(state);
                    for address in blocked_addresses {
                        self.proof_engine.clear(address);
                    }
                }
                Ok(_) => {
                    self.state.write().await.pending_games.remove(&index);
                }
                Err(error) => {
                    tracing::warn!(
                        game_index = %index,
                        error = %error,
                        "Pending game re-validation failed; retrying next cycle"
                    );
                    ProposerGauge::GameSyncError.increment(1.0);
                    if anchor_address != Address::ZERO && pending_game.address == anchor_address {
                        return Err(error).context("registered anchor re-validation failed");
                    }
                }
            }
        }
        Ok(())
    }

    async fn game_sync_targets(&self) -> (Vec<GameSyncTarget>, HashSet<B256>) {
        let targets = {
            let state = self.state.read().await;
            state
                .games
                .values()
                .map(|game| GameSyncTarget {
                    index: game.index,
                    address: game.address,
                    weth: game.weth,
                    anchor_state_registry: game.anchor_state_registry,
                    absolute_prestate: game.absolute_prestate,
                    creator: game.creator,
                    owned: state.is_owned(game, &self.owned_creators),
                })
                .collect::<Vec<_>>()
        };
        if targets.is_empty() {
            return (targets, HashSet::new());
        }

        let mut prestates = targets
            .iter()
            .filter(|target| target.owned)
            .map(|target| target.absolute_prestate)
            .collect::<Vec<_>>();
        prestates.sort_unstable();
        prestates.dedup();
        for prestate in prestates {
            let _ = self.prestates.ensure_loaded(prestate).await;
        }
        (targets, self.prestates.known_prestates().await)
    }

    /// Reads only the status-specific facts needed to classify one game. A `lifecycle_only`
    /// foreign record is never resolved by us, so its parent is not read.
    async fn observe_game_sync(
        &self,
        target: GameSyncTarget,
        known_prestates: &HashSet<B256>,
        lifecycle_only: bool,
        pinned_block: BlockId,
    ) -> Result<GameSyncFacts> {
        let lifecycle = self
            .l1_view
            .game_lifecycle(target.address, target.anchor_state_registry, pinned_block)
            .await?;
        match lifecycle.status {
            GameStatus::InProgress => {
                let owned_provable =
                    target.owned && known_prestates.contains(&target.absolute_prestate);
                let proposer_created = target.creator == self.proposer_address;
                let parent_status = if lifecycle_only {
                    GameStatus::InProgress
                } else if lifecycle.parent_index == u32::MAX {
                    GameStatus::DefenderWins
                } else {
                    GameStatus::try_from(
                        self.l1_view
                            .parent_game_status(lifecycle.parent_index, pinned_block)
                            .await?,
                    )
                    .context("invalid parent game status")?
                };
                Ok(GameSyncFacts::InProgress {
                    index: target.index,
                    lifecycle,
                    parent_status,
                    owned_provable,
                    proposer_created,
                })
            }
            GameStatus::DefenderWins | GameStatus::ChallengerWins => {
                let bond = self
                    .l1_view
                    .bond_state(target.address, target.weth, self.proposer_address, pinned_block)
                    .await?;
                let canonical_head_index = self.state.read().await.canonical_head_index;
                Ok(GameSyncFacts::Resolved {
                    index: target.index,
                    game_address: target.address,
                    lifecycle,
                    bond,
                    canonical_head_index,
                    owned: target.owned,
                })
            }
        }
    }

    /// Applies the completed action batch under one state write lock.
    async fn apply_game_sync_actions(
        &self,
        standings: Vec<(U256, bool)>,
        actions: Vec<GameSyncAction>,
    ) {
        let mut state = self.state.write().await;
        let pending_parent_indices = state
            .pending_games
            .values()
            .filter(|game| game.parent_index != u32::MAX)
            .map(|game| U256::from(game.parent_index))
            .collect::<HashSet<_>>();
        for (index, disallowed) in standings {
            if let Some(game) = state.games.get_mut(&index) {
                game.disallowed = disallowed;
            }
        }
        {
            let mut guard = self.creation_guard.lock().await;
            self.clear_creation_guard_if_blocked(
                &state,
                &mut guard,
                "tracked creation became ancestry-blocked",
            );
        }
        let mut progress_addresses_to_clear = Vec::new();
        for action in actions {
            let (GameSyncAction::Update { index, lifecycle, .. } |
            GameSyncAction::Remove { index, lifecycle, .. }) = action;
            // A loss invalidates the cached subtree once; its records stay for lifecycle work.
            if lifecycle.status == GameStatus::ChallengerWins &&
                !state.invalid_games.contains(&index)
            {
                let blocked = state.invalidate_subtree(index);
                self.reset_creation_guard_for_removed_games(
                    &blocked,
                    "tracked game was blocked by a ChallengerWins ancestor",
                )
                .await;
                progress_addresses_to_clear.extend(blocked);
            }
            match action {
                GameSyncAction::Update {
                    index,
                    lifecycle,
                    should_attempt_to_resolve,
                    should_attempt_to_claim_bond,
                    retention,
                } => {
                    match retention {
                        Some(GameSyncRetention::CanonicalHead) => {
                            tracing::debug!(game_index = %index, "Retaining game: canonical head");
                        }
                        Some(GameSyncRetention::Anchor) => {
                            tracing::debug!(game_index = %index, "Retaining game: anchor game");
                        }
                        None => {}
                    }
                    let terminal = lifecycle.status != GameStatus::InProgress ||
                        !awaiting_proof(lifecycle.proposal_status);
                    if let Some(game) = state.games.get_mut(&index) {
                        game.status = lifecycle.status;
                        game.proposal_status = lifecycle.proposal_status;
                        game.deadline = lifecycle.deadline;
                        game.should_attempt_to_resolve = should_attempt_to_resolve;
                        game.should_attempt_to_claim_bond = should_attempt_to_claim_bond;
                        if terminal {
                            progress_addresses_to_clear.push(game.address);
                        }
                    }
                }
                GameSyncAction::Remove { index, lifecycle, keep_ahead_of_anchor } => {
                    // Preserve ancestry links while another game still references them; otherwise
                    // a later standing change above an evicted intermediary becomes invisible.
                    let retain = if keep_ahead_of_anchor {
                        state.has_ancestry_dependent(index, &pending_parent_indices)
                    } else {
                        state.has_child(index, &pending_parent_indices)
                    };
                    if retain {
                        if let Some(game) = state.games.get_mut(&index) {
                            game.status = lifecycle.status;
                            game.proposal_status = lifecycle.proposal_status;
                            game.deadline = lifecycle.deadline;
                            game.should_attempt_to_resolve = false;
                            game.should_attempt_to_claim_bond = false;
                            progress_addresses_to_clear.push(game.address);
                        }
                        tracing::debug!(
                            game_index = %index,
                            "Retaining ancestry link for its dependents"
                        );
                    } else {
                        if let Some(game) = state.games.remove(&index) {
                            progress_addresses_to_clear.push(game.address);
                        }
                        tracing::debug!(game_index = %index, "Removed game from cache");
                    }
                }
            }
        }
        progress_addresses_to_clear.extend(
            state
                .games
                .values()
                .filter(|game| !state.ancestry_eligible(game))
                .map(|game| game.address),
        );
        drop(state);
        for address in progress_addresses_to_clear {
            self.proof_engine.clear(address);
        }
    }

    /// Aligns the cached anchor pointer with the address read from the registry.
    async fn sync_anchor_game(&self, anchor_address: Address) {
        let mut state = self.state.write().await;

        if anchor_address == Address::ZERO {
            state.anchor_game = None;
        } else if let Some((_, anchor_game)) =
            state.games.iter().find(|(_, game)| game.address == anchor_address)
        {
            let anchor_game = anchor_game.clone();
            if state.invalid_games.contains(&anchor_game.index) {
                // Missing invalid roots disconnect independently blocked branches.
                let trusted_subtree = state.descendants_of(anchor_game.index);
                state.invalid_games.retain(|index| !trusted_subtree.contains(index));
            }
            state.anchor_game = Some(anchor_game);
            tracing::debug!(?anchor_address, "Anchor game updated in cache");
        } else {
            // Anchor not in cache (unsupported, pruned, or not yet fetched); clear to prevent
            // compute_canonical_head from following a stale subtree. A pending anchor can
            // still be installed by revalidation later in this sync cycle.
            state.anchor_game = None;
            tracing::debug!(?anchor_address, "Anchor game not in cache, clearing");
        }
    }

    /// Computes and stores the canonical head used to schedule new proposals, logging on change.
    async fn compute_canonical_head(&self) {
        let mut state = self.state.write().await;

        let canonical_head = state.select_canonical_head(&self.owned_creators);

        let previous_canonical_index = state.canonical_head_index;

        if let Some(canonical_head) = canonical_head {
            state.canonical_head_index = Some(canonical_head.index);
            state.canonical_head_sequence_number = Some(canonical_head.l2_sequence_number);

            if previous_canonical_index != state.canonical_head_index {
                tracing::info!(
                    previous_canonical_index = ?previous_canonical_index,
                    new_canonical_index = %canonical_head.index,
                    l2_sequence_number = %canonical_head.l2_sequence_number,
                    total_games = state.games.len(),
                    "Canonical head updated"
                );
            }
        } else {
            // Preserve canonical_head_sequence_number as the anchor baseline for
            // the first proposal. Clearing it would block creation on fresh
            // deployments or pinned snapshots without games.
            // canonical_head_index = -1 reports the no-head state.
            state.canonical_head_index = None;

            if previous_canonical_index.is_some() {
                tracing::info!(
                    previous_canonical_index = ?previous_canonical_index,
                    total_games = state.games.len(),
                    "Canonical head cleared: no owned head candidate and no anchor cached"
                );
            }
        }
    }

    /// Returns true if game creation may proceed for the currently registered game
    /// implementation: its verifier must accept this SDK's proofs and its prestate must be
    /// usable (see [`Self::prestate_usable_for_creation`]). Re-read every cycle, so a
    /// registration rotated under a running proposer pauses creation until the SDK matches.
    async fn registered_args_usable_for_creation(&self) -> Result<bool> {
        let args = self.l1_view.registered_game_args(BlockId::latest()).await?;
        if !self.verifier_compatible(args.verifier).await? {
            return Ok(false);
        }
        Ok(self.prestate_usable_for_creation(args.absolute_prestate).await)
    }

    /// Returns whether game creation may proceed for `prestate`. Artifacts
    /// must load, and an SP1 provider also requires key setup and vkey
    /// verification before a game is bonded on the prestate.
    ///
    /// Key setup takes tens of seconds per ELF, so this scheduler path starts
    /// it in a background task and keeps creation paused until completion. A
    /// failed setup poisons the entry until corrected artifacts are published.
    async fn prestate_usable_for_creation(&self, prestate: B256) -> bool {
        if !self.prestates.ensure_loaded(prestate).await {
            return false;
        }
        if !self.config.proof_provider.proves_with_sp1() {
            return true;
        }
        match self.prestates.key_verification_state(prestate).await {
            Some(true) => true,
            // Poisoned: ensure_loaded owns healing and log pacing; it only
            // reports usable again once changed artifacts replace the entry.
            Some(false) => false,
            None => {
                if self.prestates.try_kick_key_setup(prestate).await {
                    let prestates = self.prestates.clone();
                    let kind = self.config.proof_provider;
                    tokio::spawn(async move {
                        if let Err(err) = prestates.proof_keys(prestate, kind).await {
                            tracing::warn!(
                                prestate = %prestate,
                                error = %err,
                                "registered prestate proving keys unusable; creation stays paused"
                            );
                        }
                    });
                    tracing::info!(
                        prestate = %prestate,
                        "Started SP1 proving-key setup; creation waits for the verdict"
                    );
                }
                false
            }
        }
    }

    /// Operator fee caps applied to every submitted transaction.
    const fn fee_caps_for(config: &ProposerConfig) -> FeeCaps {
        FeeCaps {
            max_fee_per_gas: config.max_fee_per_gas,
            max_priority_fee_per_gas: config.max_priority_fee_per_gas,
        }
    }

    /// Creates a new game with the given parameters.
    ///
    /// `root_claim`: the super-root hash we are proposing.
    /// `extra_data`: `parentIndex (4B BE) || superRootProof`.
    pub async fn create_game(&self, root_claim: B256, extra_data: Vec<u8>) -> Result<Address> {
        // Read at creation time rather than startup: the factory's init bond
        // can change, and a stale value would revert every create.
        let init_bond = self.l1_view.init_bond().await?;
        let receipt = self.action_executor.create_game(root_claim, extra_data, init_bond).await?;

        tracing::info!(
            game_address = ?receipt.game_address,
            tx_hash = ?receipt.transaction_hash,
            "Game created successfully"
        );

        Ok(receipt.game_address)
    }

    async fn resolve_games(&self) -> Result<()> {
        // Classification only sets this flag for owned games with a known prestate and for
        // signer-created games we may resolve to recover a bond.
        let candidates = {
            let state = self.state.read().await;
            state
                .games
                .values()
                .filter(|game| game.should_attempt_to_resolve)
                .cloned()
                .collect::<Vec<_>>()
        };

        for game in candidates {
            // Pre-flight on-chain status check at `latest`. The cached `should_attempt_to_resolve`
            // is derived from the pinned (lagged) snapshot, so a recently confirmed `resolve()` tx
            // may not yet be reflected. Querying at `latest` avoids re-submitting a resolution
            // that would only revert on chain.
            match self.l1_view.game_status(game.address, BlockId::latest()).await {
                Ok(status) => match GameStatus::try_from(status) {
                    Ok(status) if status != GameStatus::InProgress => {
                        tracing::info!(
                            game_index = %game.index,
                            game_address = ?game.address,
                            ?status,
                            "Skipping resolve: game already resolved on chain"
                        );
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(
                            game_address = ?game.address,
                            ?error,
                            "Invalid game status on chain, proceeding with resolve"
                        );
                    }
                    _ => {}
                },
                Err(error) => {
                    tracing::warn!(
                        game_address = ?game.address,
                        ?error,
                        "Pre-flight status check failed, proceeding with resolve"
                    );
                }
            }

            if let Err(error) = self.submit_resolution_transaction(&game).await {
                if error.is_revert() {
                    tracing::error!(
                        game_index = %game.index,
                        game_address = ?game.address,
                        l2_sequence_end = %game.l2_sequence_number,
                        ?error,
                        "Resolution tx included but reverted on-chain"
                    );
                } else {
                    tracing::warn!(
                        game_index = %game.index,
                        game_address = ?game.address,
                        l2_sequence_end = %game.l2_sequence_number,
                        ?error,
                        "Resolution tx unconfirmed (may be on-chain), will verify next cycle"
                    );
                }
                ProposerGauge::GameResolutionError.increment(1.0);
                continue;
            }

            ProposerGauge::GamesResolved.increment(1.0);
        }

        Ok(())
    }

    /// Attempt to claim proposer bonds for any games flagged for claiming
    async fn claim_bonds(&self) -> Result<()> {
        // Claims are credit-driven: the preflight is authoritative even if a
        // prestate rotation means this proposer would no longer defend the game.
        let candidates = {
            let state = self.state.read().await;
            state
                .games
                .values()
                .filter(|game| game.should_attempt_to_claim_bond)
                .cloned()
                .collect::<Vec<_>>()
        };

        let proposer_address = self.proposer_address;
        for game in candidates {
            // Pre-flight on-chain claim-state check at `latest`. The cached
            // `should_attempt_to_claim_bond` is derived from the pinned (lagged)
            // snapshot; re-check so we neither re-submit a finished claim nor
            // submit a phase-2 payout before the WETH delay matures.
            let preflight =
                self.l1_view.claim_preflight(game.address, game.weth, proposer_address).await;
            let decision = classify_claim_preflight(&preflight, game.disallowed);
            let is_payout = match decision {
                ClaimPreflightDecision::Submit | ClaimPreflightDecision::Close => false,
                ClaimPreflightDecision::AlreadyClaimed => {
                    tracing::info!(
                        game_index = %game.index,
                        game_address = ?game.address,
                        "Skipping claim: bond already claimed on chain"
                    );
                    continue;
                }
                ClaimPreflightDecision::AwaitMaturity { withdrawal_timestamp } => {
                    // Phase 2: only submit once the WETH delay has elapsed in
                    // CHAIN time. DelayedWETH enforces
                    // `timestamp + DELAY_SECONDS <= block.timestamp`; wall
                    // clock and L1 time diverge under devstack time travel
                    // (and can drift in production).
                    let weth_delay: u64 = self
                        .l1_view
                        .weth_delay(game.weth)
                        .await?
                        .try_into()
                        .context("DelayedWETH delay exceeds u64")?;
                    let l1_now = self
                        .l1_view
                        .latest_l1_timestamp()
                        .await
                        .context("failed to fetch latest L1 block for claim maturity")?;
                    let matured = withdrawal_timestamp
                        .try_into()
                        .map(|ts: u64| withdrawal_matured(ts, weth_delay, l1_now))
                        .unwrap_or(false);
                    if !matured {
                        tracing::debug!(
                            game_index = %game.index,
                            game_address = ?game.address,
                            "Skipping claim: WETH withdrawal delay not yet elapsed"
                        );
                        continue;
                    }
                    true
                }
            };

            let transaction_hash = match self
                .action_executor
                .claim_credit(game.address, proposer_address)
                .instrument(tracing::info_span!("[[Claiming Proposer Bonds]]"))
                .await
            {
                Ok(transaction_hash) => transaction_hash,
                Err(error) => {
                    if error.is_revert() {
                        tracing::error!(
                            game_index = %game.index,
                            game_address = ?game.address,
                            l2_sequence_end = %game.l2_sequence_number,
                            ?error,
                            "Bond claim tx included but reverted on-chain"
                        );
                    } else {
                        tracing::warn!(
                            game_index = %game.index,
                            game_address = ?game.address,
                            l2_sequence_end = %game.l2_sequence_number,
                            ?error,
                            "Bond claim tx unconfirmed (may be on-chain), will verify next cycle"
                        );
                    }
                    ProposerGauge::BondClaimingError.increment(1.0);
                    continue;
                }
            };

            if decision == ClaimPreflightDecision::Close {
                tracing::info!(
                    game_index = %game.index,
                    game_address = ?game.address,
                    tx_hash = ?transaction_hash,
                    "Closed game via claimCredit (no credit owed)"
                );
            } else {
                tracing::info!(
                    game_index = %game.index,
                    game_address = ?game.address,
                    l2_sequence_end = %game.l2_sequence_number,
                    tx_hash = ?transaction_hash,
                    "Bond claimed successfully"
                );
            }

            // If the pre-flight reads failed we cannot know the phase; skip
            // the count (under-count in a degraded state, never a double-count).
            if is_payout {
                ProposerGauge::GamesBondsClaimed.increment(1.0);
            }
        }

        Ok(())
    }

    /// Submits a `resolve()` transaction for the game and bails if it reverted.
    pub async fn submit_resolution_transaction(&self, game: &Game) -> Result<()> {
        let transaction_hash = self.action_executor.resolve_game(game.address).await?;

        tracing::info!(
            game_index = %game.index,
            game_address = ?game.address,
            l2_sequence_end = %game.l2_sequence_number,
            tx_hash = ?transaction_hash,
            "Game resolved successfully"
        );

        Ok(())
    }

    /// Fetch game from the factory.
    ///
    /// The registered anchor is cached before any validation; the registry is its trust
    /// source. A game from a creator this proposer does not own is cached as a trust-free
    /// record after the identity and `u64` sequence checks: it is never validated against the
    /// supernode, never pending, and never a head, parent, proof, or resolution target.
    ///
    /// For owned creators, terminal drops: unsupported game type, disrespected game type at
    /// creation, an `l2SequenceNumber` exceeding `u64`, a non-refundable `ChallengerWins`
    /// result, a claim contradicting a trusted canonical super root, or a canonical claim a
    /// trusted response shows needs L1 data past the game's l1Head. A timestamp not yet safe
    /// from this node's view, or a mismatch or past-l1Head requirement reported by an
    /// untrusted response, yields `Pending` instead: excluded from the DAG but re-validated on
    /// later syncs.
    pub async fn fetch_game(
        &self,
        index: U256,
        anchor_address: Address,
        pinned_block: BlockId,
    ) -> Result<GameFetchResult> {
        {
            let state = self.state.read().await;

            if state.games.contains_key(&index) {
                return Ok(GameFetchResult::AlreadyExists);
            }
        }

        let factory_game = self.l1_view.factory_game(index, pinned_block).await?;
        let game_address = factory_game.address;
        let game_type = factory_game.game_type;

        // Drop unsupported game types.
        if game_type != ZK_GAME_TYPE {
            tracing::warn!(
                game_index = %index,
                ?game_address,
                game_type,
                expected_game_type = ZK_GAME_TYPE,
                "Unsupported game type"
            );
            self.reset_creation_guard(Some(game_address), "tracked game has unsupported game type")
                .await;
            return Ok(GameFetchResult::UnsupportedType { game_address });
        }

        let claim_data = self.l1_view.game_claim(game_address, pinned_block).await?;
        let parent_index = claim_data.parent_index;

        // Capture the game's own immutable args: bond claims bind its WETH
        // and finality checks bind its registry, which can differ from the
        // currently registered ones across upgrades. Games under an older
        // registry stay in the DAG; the factory re-validates parents at
        // create time.
        let identity = self.l1_view.game_identity(game_address, pinned_block).await?;
        let game_asr = identity.anchor_state_registry;
        let game_weth = identity.weth;
        let creator = identity.creator;

        let sequence_number = identity.sequence_number;
        // Unreachable for games created through the current contract (the
        // field is sourced from an 8-byte extraData slot), kept as a
        // classification rather than an error so a malformed game can never
        // wedge the walk: only transient errors may bubble from discovery.
        let Ok(sequence_number) = u64::try_from(sequence_number) else {
            tracing::warn!(
                game_index = %index,
                ?game_address,
                "Invalid game: l2SequenceNumber exceeds u64"
            );
            return Ok(self.invalid_game_result(index, game_address).await);
        };
        let validity = self.l1_view.game_validity(game_address, pinned_block).await?;
        let claim = validity.root_claim;
        let was_respected = validity.was_respected;
        let status = validity.status;
        let absolute_prestate = validity.absolute_prestate;

        // Enums are uint8 in the ABI; convert once at the read boundary.
        let (proposal_status, deadline) =
            (ProposalStatus::try_from(claim_data.status)?, claim_data.deadline);
        let game = Game {
            index,
            address: game_address,
            parent_index,
            l2_sequence_number: sequence_number,
            status,
            proposal_status,
            deadline,
            should_attempt_to_resolve: false,
            should_attempt_to_claim_bond: false,
            absolute_prestate,
            creator,
            weth: game_weth,
            anchor_state_registry: game_asr,
            disallowed: false,
        };
        if game_address == anchor_address {
            let mut state = self.state.write().await;
            state.anchor_game = Some(game.clone());
            state.games.insert(index, game);
            tracing::info!(
                game_index = %index,
                ?game_address,
                "Registered anchor game: adding trusted boundary to cache"
            );
            return Ok(GameFetchResult::ValidGame { game_address, deadline });
        }

        if !self.owned_creators.contains(&creator) {
            tracing::debug!(
                game_index = %index,
                ?game_address,
                %creator,
                "Caching game from a creator we do not own as a trust-free record"
            );
            self.state.write().await.games.insert(index, game);
            return Ok(GameFetchResult::ValidGame { game_address, deadline });
        }

        if status == GameStatus::ChallengerWins {
            tracing::info!(
                game_index = %index,
                ?game_address,
                "Invalid game: resolved CHALLENGER_WINS (terminal)"
            );
            return Ok(self.terminal_invalid_game(&game).await);
        }

        // Drop games whose type does not respect the expected type.
        if !was_respected {
            tracing::warn!(
                game_index = %index,
                ?game_address, game_type,
                expected_game_type = ZK_GAME_TYPE,
                "Invalid game: game type was not respected when created"
            );
            return Ok(self.terminal_invalid_game(&game).await);
        }

        // Validate the claim against the canonical super root at the game's timestamp.
        //
        // A data-source failure here must not abort the factory walk: the
        // super-root query has a permanent failure class (the supernode maps
        // timestamps predating its recorded safe history to an error), so
        // propagating it would stall the cursor forever behind a single
        // un-fetchable game - a state one bonded game from an owned creator at anchor+1 could
        // force. Hold the game as pending instead: it stays outside the DAG
        // (never parent-eligible) and is re-checked each sync, bounded to one
        // query per cycle.
        let super_root_at =
            match self.superroot_source.super_root_at_timestamp(sequence_number).await {
                Ok(super_root_at) => super_root_at,
                Err(e) => {
                    if let Some(retained) =
                        self.retain_disallowed_own_game(&game, pinned_block).await?
                    {
                        return Ok(retained);
                    }
                    tracing::warn!(
                        game_index = %index,
                        ?game_address,
                        sequence_number,
                        error = %e,
                        "Super-root data unavailable for game; deferring validation"
                    );
                    ProposerGauge::SuperRootUnavailable.increment(1.0);
                    return Ok(GameFetchResult::Pending {
                        index,
                        game_address,
                        parent_index,
                        sequence_number,
                        deadline,
                        prestate: absolute_prestate,
                        creator,
                    });
                }
            };
        match super_root_at.root {
            None => {
                // Not yet safe from this node's view. Far-future timestamps beyond
                // the validation horizon are terminal (bonded spam); anything
                // nearer is pending and re-validated next sync.
                let local_safe = super_root_at.response.current_local_safe_timestamp;
                if local_safe > 0 &&
                    sequence_number > local_safe.saturating_add(MAX_FUTURE_GAME_TIMESTAMP_LAG)
                {
                    tracing::warn!(
                        game_index = %index,
                        ?game_address,
                        sequence_number,
                        local_safe,
                        "Invalid game: timestamp beyond validation horizon"
                    );
                    return Ok(self.terminal_invalid_game(&game).await);
                }
                if let Some(retained) = self.retain_disallowed_own_game(&game, pinned_block).await?
                {
                    return Ok(retained);
                }
                tracing::info!(
                    game_index = %index,
                    ?game_address,
                    sequence_number,
                    "Game timestamp not yet safe from this node's view; deferring validation"
                );
                return Ok(GameFetchResult::Pending {
                    index,
                    game_address,
                    parent_index,
                    sequence_number,
                    deadline,
                    prestate: absolute_prestate,
                    creator,
                });
            }
            Some(super_root) if super_root.super_root != claim => {
                if !response_trusted(&super_root_at.response) {
                    if let Some(retained) =
                        self.retain_disallowed_own_game(&game, pinned_block).await?
                    {
                        return Ok(retained);
                    }
                    tracing::warn!(
                        game_index = %index,
                        ?game_address,
                        ?claim,
                        canonical_super_root = ?super_root.super_root,
                        "Root mismatch from untrusted supernode response; deferring validation"
                    );
                    return Ok(GameFetchResult::Pending {
                        index,
                        game_address,
                        parent_index,
                        sequence_number,
                        deadline,
                        prestate: absolute_prestate,
                        creator,
                    });
                }
                tracing::warn!(
                    game_index = %index,
                    ?game_address,
                    ?claim,
                    canonical_super_root = ?super_root.super_root,
                    "Invalid game: root claim does not match canonical super root"
                );
                return Ok(self.terminal_invalid_game(&game).await);
            }
            Some(_) => {
                // The proof binds the game's l1Head, so a canonical root that needs L1 data past
                // it can never be proven: the game loses if challenged (op-challenger's ZK actor
                // challenges it) and must never become a parent.
                let required_l1 = super_root_at
                    .response
                    .data
                    .as_ref()
                    .context("canonical super root response lost its data")?
                    .verified_required_l1
                    .number;
                let l1_head_number =
                    self.l1_view.game_l1_head_number(game_address, pinned_block).await?;
                if required_l1 > l1_head_number {
                    if !response_trusted(&super_root_at.response) {
                        if let Some(retained) =
                            self.retain_disallowed_own_game(&game, pinned_block).await?
                        {
                            return Ok(retained);
                        }
                        tracing::warn!(
                            game_index = %index,
                            ?game_address,
                            required_l1,
                            l1_head_number,
                            "Game root needs L1 data past its L1 head per untrusted supernode response; deferring validation"
                        );
                        return Ok(GameFetchResult::Pending {
                            index,
                            game_address,
                            parent_index,
                            sequence_number,
                            deadline,
                            prestate: absolute_prestate,
                            creator,
                        });
                    }
                    tracing::warn!(
                        game_index = %index,
                        ?game_address,
                        required_l1,
                        l1_head_number,
                        "Invalid game: canonical super root needs L1 data past the game's L1 head"
                    );
                    return Ok(self.terminal_invalid_game(&game).await);
                }
            }
        }

        tracing::info!(
            game_index = %index,
            ?game_type,
            ?game_address,
            parent_index = %parent_index,
            sequence_number,
            ?status,
            ?proposal_status,
            deadline = %deadline,
            "Valid game: adding to cache"
        );

        let mut state = self.state.write().await;
        state.games.insert(index, game);

        Ok(GameFetchResult::ValidGame { game_address, deadline })
    }

    /// Handles the creation of a new game if conditions are met.
    #[tracing::instrument(name = "[[Proposing]]", skip(self))]
    pub async fn handle_game_creation(
        &self,
        mut sequence_number: u64,
        parent_game_index: u32,
    ) -> Result<()> {
        let max_proposable = self.max_proposable_timestamp().await?;

        loop {
            let super_root_at =
                self.superroot_source.super_root_at_timestamp(sequence_number).await?;
            let Some(super_root) = super_root_at.root else {
                // Transient: the chosen timestamp is not yet safe from this
                // node's view. Bail and retry on a later tick.
                bail!("no canonical super root at timestamp {sequence_number} yet");
            };
            // A root available at the selected safety horizon is sufficient for creation.
            // `response_trusted` requires L1 to advance beyond the root's required block and is
            // reserved for making contradictory existing claims terminal; applying it at the
            // moving proposal horizon can prevent creation indefinitely.
            let extra_data = zk_extra_data(parent_game_index, &super_root.proof_bytes);
            let existing_game =
                self.l1_view.game_by_uuid(super_root.super_root, extra_data.clone()).await?;

            if existing_game == Address::ZERO {
                tracing::info!(
                    sequence_number,
                    parent_game_index,
                    root_claim = %super_root.super_root,
                    "Creating game"
                );
                // Planning and execution are separate tasks. Recheck here, after all
                // preparation and immediately before dispatch, so a newly disallowed
                // ancestor cannot receive another bonded child.
                if parent_game_index != u32::MAX &&
                    self.admissible_parent_index(parent_game_index).await? !=
                        Some(parent_game_index)
                {
                    tracing::info!(
                        sequence_number,
                        parent_game_index,
                        "Skipping game creation: parent is no longer admissible"
                    );
                    return Ok(());
                }
                if parent_game_index == u32::MAX {
                    let latest_head = self
                        .l1_view
                        .latest_head()
                        .await?
                        .context("failed to fetch latest L1 head before game creation")?;
                    let latest_block = BlockId::hash(latest_head.hash);
                    let latest_anchor = self.l1_view.registered_anchor_game(latest_block).await?;
                    let cached_anchor = self
                        .state
                        .read()
                        .await
                        .anchor_game
                        .as_ref()
                        .map_or(Address::ZERO, |anchor| anchor.address);
                    if latest_anchor != cached_anchor &&
                        (latest_anchor == Address::ZERO ||
                            self.l1_view.game_type(latest_anchor, latest_block).await? ==
                                ZK_GAME_TYPE)
                    {
                        tracing::info!(
                            sequence_number,
                            ?latest_anchor,
                            ?cached_anchor,
                            "Skipping game creation: registered anchor is unavailable or changed"
                        );
                        return Ok(());
                    }
                    let args = self.l1_view.registered_game_args(latest_block).await?;
                    let anchor =
                        self.l1_view.anchor_root(args.anchor_state_registry, latest_block).await?;
                    if anchor.root == B256::ZERO ||
                        anchor.sequence_number >= U256::from(sequence_number)
                    {
                        tracing::info!(
                            sequence_number,
                            anchor_sequence_number = %anchor.sequence_number,
                            "Skipping game creation: root does not advance the registered anchor"
                        );
                        return Ok(());
                    }
                }
                // Same reason for the registration: the factory creates the game with
                // whatever verifier and prestate are registered when the transaction lands,
                // and a registration rotated since planning could bond a game this SDK
                // cannot defend.
                if !self.registered_args_usable_for_creation().await? {
                    tracing::info!(
                        sequence_number,
                        parent_game_index,
                        "Skipping game creation: registered game args are no longer usable"
                    );
                    return Ok(());
                }
                // Record the exact bytes before sending: if confirmation
                // times out the tx may still land, and the record holds
                // proposals until it is adopted or provably dead instead
                // of proposing a sibling at a fresh timestamp.
                *self.in_flight_creation.lock().await = Some(InFlightCreation {
                    root_claim: super_root.super_root,
                    extra_data: extra_data.clone(),
                    sequence_number,
                    parent_game_index,
                });
                match self.create_game(super_root.super_root, extra_data.clone()).await {
                    Ok(game_address) => {
                        *self.in_flight_creation.lock().await = None;

                        // Record the sequence number and address so creation planning skips a
                        // duplicate while the pinned cache has not caught up to this game.
                        self.arm_creation_guard(
                            sequence_number,
                            parent_game_index,
                            game_address,
                            super_root.super_root,
                            extra_data,
                            Adoption::Owned,
                        )
                        .await;
                        ProposerGauge::GamesCreated.increment(1.0);
                        return Ok(());
                    }
                    Err(e) => {
                        if e.is_revert() {
                            // A landed revert consumed the transaction: nothing is in
                            // flight, so there is no uuid to pin.
                            *self.in_flight_creation.lock().await = None;
                        }
                        return Err(e);
                    }
                }
            }

            // UUID collision: adopt the game there unless it is unusable
            // ([`Self::uuid_occupant`]).
            if let Some(adoption) = self.uuid_occupant(existing_game, sequence_number).await? {
                tracing::info!(
                    sequence_number,
                    parent_game_index,
                    game_address = ?existing_game,
                    ?adoption,
                    "Adopting the existing game at our create's uuid"
                );
                self.arm_creation_guard(
                    sequence_number,
                    parent_game_index,
                    existing_game,
                    super_root.super_root,
                    extra_data,
                    adoption,
                )
                .await;
                return Ok(());
            }
            // A game we cannot build on: advance the timestamp - bounded by the safety limit -
            // and refetch a fresh super root (the proof embeds the timestamp). On reaching the
            // bound, defer to the next sync.
            match advance_collision_timestamp(sequence_number, max_proposable) {
                Some(next) => {
                    tracing::debug!(
                        collided_at = sequence_number,
                        next,
                        "Game UUID collision, advancing timestamp"
                    );
                    sequence_number = next;
                }
                None => {
                    tracing::info!(
                        sequence_number,
                        max_proposable,
                        "Game UUID collision at the safety bound; deferring to next sync"
                    );
                    return Ok(());
                }
            }
        }
    }

    /// Resolves an in-flight creation left by a confirmation timeout.
    ///
    /// Reads the signer's pool, then looks the recorded uuid up on the factory
    /// ([`Self::try_adopt_recorded_uuid`]); in that order, a create mined between the two
    /// reads shows in the lookup. With the uuid free, the pool read decides: while the
    /// pending transaction count exceeds the latest, something of ours is still floating and
    /// may land, so the record is kept and proposals stay held. Once the pool has drained,
    /// nothing of ours can land anymore - the original was mined (the lookup adopts it) or
    /// dropped - so the record clears and normal proposals resume on the next tick.
    ///
    /// The pool view is this node's: a transaction evicted here but alive
    /// in another pool can land after the clear. That residual re-creates
    /// the sibling scenario this record exists to narrow, which is benign
    /// and self-healing - the sibling is a valid own game whose bond is
    /// recovered by the normal resolution and claiming flow.
    async fn resolve_in_flight_creation(&self) -> Result<()> {
        let Some(record) = self.in_flight_creation.lock().await.clone() else {
            return Ok(());
        };

        let nonces = self.l1_view.nonce_state(self.proposer_address).await?;
        if self.try_adopt_recorded_uuid(&record).await? {
            return Ok(());
        }

        if nonces.pending > nonces.latest {
            tracing::info!(
                sequence_number = record.sequence_number,
                parent_game_index = record.parent_game_index,
                pending_nonce = nonces.pending,
                latest_nonce = nonces.latest,
                "In-flight transaction still in the pool; holding proposals"
            );
            return Ok(());
        }

        tracing::info!(
            sequence_number = record.sequence_number,
            parent_game_index = record.parent_game_index,
            "In-flight creation left the pool without landing; clearing the record"
        );
        *self.in_flight_creation.lock().await = None;
        Ok(())
    }

    /// Resolves the record when its uuid already exists on the factory: a usable game there, ours
    /// or a copy from another creator, is adopted (duplicate-creation guard armed); an unusable
    /// one only clears the record, and the collision walk then steps past it. Returns whether the
    /// record was resolved. Read errors keep the record and bubble (retried next tick).
    async fn try_adopt_recorded_uuid(&self, record: &InFlightCreation) -> Result<bool> {
        let existing_game =
            self.l1_view.game_by_uuid(record.root_claim, record.extra_data.clone()).await?;
        if existing_game == Address::ZERO {
            return Ok(false);
        }

        let Some(adoption) = self.uuid_occupant(existing_game, record.sequence_number).await?
        else {
            tracing::info!(
                sequence_number = record.sequence_number,
                game_address = ?existing_game,
                "In-flight uuid holds a game that cannot carry our chain; clearing the record"
            );
            *self.in_flight_creation.lock().await = None;
            return Ok(true);
        };
        // Not counted in GamesCreated, consistent with the collision-adoption path
        // (accepted under-count).
        tracing::info!(
            sequence_number = record.sequence_number,
            parent_game_index = record.parent_game_index,
            game_address = ?existing_game,
            ?adoption,
            "Adopting the game at the in-flight uuid after its confirmation timeout"
        );
        self.arm_creation_guard(
            record.sequence_number,
            record.parent_game_index,
            existing_game,
            record.root_claim,
            record.extra_data.clone(),
            adoption,
        )
        .await;
        *self.in_flight_creation.lock().await = None;
        Ok(true)
    }

    /// Classifies the game at the uuid of our create at `sequence_number`; `None` when it cannot
    /// carry our chain. The uuid fixes its parent, timestamp, and claim
    /// ([`ProposerState::adopted`]), but no game can carry our chain when the cache holds it as
    /// lost or disallowed, it lost (a lost foreign record leaves the cache), it was created while
    /// ZK games were not respected (no child can be created on it), or it is challenged with less
    /// than half its prove window left (a defense may not land in time, and our children would
    /// lose with it). A copy also cannot when:
    /// - its l1Head predates the L1 data its root needs: made from unsafe L2 data, its proof can
    ///   never bind that l1Head;
    /// - it starts below the registered anchor: a root copy made before the anchor moved spans more
    ///   than our root would;
    /// - this proposer cannot prove its prestate, or its verifier rejects the linked sp1-sdk's
    ///   proofs.
    async fn uuid_occupant(&self, game: Address, sequence_number: u64) -> Result<Option<Adoption>> {
        let cached_eligible = {
            let state = self.state.read().await;
            state
                .games
                .values()
                .find(|cached| cached.address == game)
                .is_none_or(|cached| state.ancestry_eligible(cached))
        };
        let validity = self.l1_view.game_validity(game, BlockId::latest()).await?;
        let claim = self.l1_view.game_claim(game, BlockId::latest()).await?;
        let prove_window_short =
            ProposalStatus::try_from(claim.status)? == ProposalStatus::Challenged && {
                let max_prove_duration = *self
                    .max_prove_duration
                    .get()
                    .context("max_prove_duration must be set via try_init")?;
                let now = self.l1_view.latest_l1_timestamp().await?;
                check_deadline_status(now, claim.deadline, max_prove_duration) != DeadlineStatus::Ok
            };
        if !cached_eligible ||
            validity.status == GameStatus::ChallengerWins ||
            !validity.was_respected ||
            prove_window_short
        {
            return Ok(None);
        }
        let creator = self.l1_view.game_creator(game).await?;
        if self.owned_creators.contains(&creator) {
            return Ok(Some(Adoption::Owned));
        }
        let inputs = self.l1_view.proof_inputs(game).await?;
        let required_l1 = self
            .superroot_source
            .super_root_at_timestamp(sequence_number)
            .await?
            .response
            .data
            .map(|data| data.verified_required_l1.number);
        let args = self.l1_view.registered_game_args(BlockId::latest()).await?;
        let anchor =
            self.l1_view.anchor_root(args.anchor_state_registry, BlockId::latest()).await?;
        let usable = required_l1.is_some_and(|required| required <= inputs.l1_head_number) &&
            U256::from(inputs.starting_sequence_number) >= anchor.sequence_number &&
            self.prestate_usable_for_creation(validity.absolute_prestate).await &&
            self.verifier_compatible(inputs.verifier).await?;
        Ok(usable.then_some(Adoption::Copy))
    }

    async fn fetch_proposer_metrics(&self) {
        let (canonical_head_sequence_number, canonical_head_index, anchor_game) = {
            let state = self.state.read().await;
            (
                state.canonical_head_sequence_number,
                state.canonical_head_index,
                state.anchor_game.clone(),
            )
        };

        // Index-based metrics use -1 as sentinel for "cleared/absent" since index 0 is valid.
        ProposerGauge::CanonicalHeadGameIndex
            .set(canonical_head_index.map_or(-1.0, |idx| idx.to::<u64>() as f64));
        ProposerGauge::AnchorGameIndex
            .set(anchor_game.as_ref().map_or(-1.0, |g| g.index.to::<u64>() as f64));

        if let Some(head) = canonical_head_sequence_number {
            ProposerGauge::LatestGameL2SequenceNumber.set(head as f64);
        }
        if let Some(anchor_game) = anchor_game {
            ProposerGauge::AnchorGameL2SequenceNumber.set(anchor_game.l2_sequence_number as f64);
        }
        record_proof_requests(&self.proof_engine.request_counts());

        tokio::join!(
            self.collect_gauge(ProposerGauge::MaxProposableSequenceNumber, async {
                self.max_proposable_timestamp().await.map(|value| Some(value as f64))
            }),
            self.collect_gauge(ProposerGauge::SignerBalanceEth, async {
                let balance = self.l1_view.signer_balance(self.proposer_address).await?;
                Ok(Some(token_balance(balance)))
            }),
            self.collect_gauges(
                [ProposerGauge::SignerNonce, ProposerGauge::SignerPendingNonce],
                async {
                    let nonces = self.l1_view.nonce_state(self.proposer_address).await?;
                    Ok(Some([nonces.latest as f64, nonces.pending as f64]))
                }
            ),
            async {
                if self.config.proof_provider.has_prove_balance() {
                    self.collect_gauge(
                        ProposerGauge::ProveBalance,
                        self.proof_engine.prove_balance(),
                    )
                    .await;
                }
            },
        );
    }

    async fn collect_gauge(
        &self,
        gauge: ProposerGauge,
        sample: impl Future<Output = Result<Option<f64>>>,
    ) {
        self.collect_gauges([gauge], async { Ok(sample.await?.map(|value| [value])) }).await;
    }

    /// Sets gauges read together from one observation; a failed observation marks all of them
    /// `NaN`.
    async fn collect_gauges<const N: usize>(
        &self,
        gauges: [ProposerGauge; N],
        sample: impl Future<Output = Result<Option<[f64; N]>>>,
    ) {
        let timeout = Duration::from_secs(self.config.proof_provider_config.network_calls_timeout);
        match time::timeout(timeout, sample)
            .await
            .context("metric observation timed out")
            .and_then(|result| result)
        {
            Ok(Some(values)) => {
                for (gauge, value) in gauges.into_iter().zip(values) {
                    gauge.set(value);
                }
            }
            Ok(None) => {}
            Err(error) => {
                for gauge in gauges {
                    gauge.set(f64::NAN);
                }
                tracing::warn!(?gauges, %error, "Failed to fetch metric");
                ProposerGauge::MetricsError.increment(1.0);
            }
        }
    }

    /// Counts fresh observations even when the full snapshot is incomplete.
    async fn record_deadline_metrics(&self, now: u64, observed_indices: &[U256], complete: bool) {
        let state = self.state.read().await;
        let addresses = state.games.values().map(|game| game.address).collect::<HashSet<_>>();
        self.missed_deadlines
            .lock()
            .await
            .retain(|missed| addresses.contains(&missed.game_address));
        let mut remaining = f64::INFINITY;
        for game in
            observed_indices.iter().filter_map(|index| state.games.get(index)).filter(|game| {
                state.is_owned(game, &self.owned_creators) &&
                    state.ancestry_eligible(game) &&
                    game.status == GameStatus::InProgress
            })
        {
            let signer_chain = state.signer_chain(game, self.proposer_address);
            self.record_game_deadline(game, signer_chain, game.proposal_status, game.deadline, now)
                .await;
            if game.proposal_status == ProposalStatus::Challenged {
                let seconds = i128::from(game.deadline) - i128::from(now);
                remaining = remaining.min(seconds as f64);
            }
        }
        if !complete || !state.pending_games.is_empty() {
            remaining = f64::NAN;
        }
        ProposerGauge::DefenseDeadlineRemainingSeconds.set(remaining);
    }

    async fn record_deadline_for_address(
        &self,
        game_address: Address,
        status: ProposalStatus,
        deadline: u64,
        now: u64,
    ) {
        let state = self.state.read().await;
        if let Some(game) = state.games.values().find(|game| game.address == game_address) {
            let signer_chain = state.signer_chain(game, self.proposer_address);
            self.record_game_deadline(game, signer_chain, status, deadline, now).await;
        }
    }

    /// Records a missed defense deadline, or a missed fast-finality deadline on a
    /// [`signer_chain`](ProposerState::signer_chain) game; returns whether it was new.
    async fn record_game_deadline(
        &self,
        game: &Game,
        signer_chain: bool,
        status: ProposalStatus,
        deadline: u64,
        now: u64,
    ) -> bool {
        let is_defense = match status {
            ProposalStatus::Challenged => true,
            ProposalStatus::Unchallenged if self.config.fast_finality_mode && signer_chain => false,
            _ => return false,
        };
        if now > deadline &&
            self.missed_deadlines.lock().await.insert(MissedDeadline {
                game_address: game.address,
                is_defense,
                deadline,
            })
        {
            record_deadline_passed(is_defense);
            return true;
        }
        false
    }

    /// Spawn a dedicated metrics collection task
    fn spawn_metrics_collector(&self) {
        let proposer_metrics = self.clone();
        tokio::spawn(async move {
            let mut metrics_timer = time::interval(Duration::from_secs(15));
            loop {
                metrics_timer.tick().await;
                proposer_metrics.fetch_proposer_metrics().await;
            }
        });
    }

    async fn reap_completed_tasks(&self) -> Vec<TaskCompletion> {
        let mut completed = {
            let tasks = self.tasks.lock().await;
            tasks
                .iter()
                .filter_map(|(id, (handle, _))| handle.is_finished().then_some(*id))
                .collect::<Vec<_>>()
        };
        completed.sort_unstable();
        self.finalize_tasks(&completed, None).await.expect("production reaping has no watchdog")
    }

    async fn finalize_tasks(
        &self,
        task_ids: &[TaskId],
        watchdog: Option<Duration>,
    ) -> std::result::Result<Vec<TaskCompletion>, Vec<TaskCompletion>> {
        let mut selected = {
            let mut tasks = self.tasks.lock().await;
            task_ids
                .iter()
                .filter_map(|task_id| {
                    tasks.remove(task_id).map(|(handle, info)| (*task_id, handle, info))
                })
                .collect::<Vec<_>>()
        };
        selected.sort_unstable_by_key(|(task_id, _, _)| *task_id);

        let mut completions = Vec::with_capacity(selected.len());
        let watchdog_deadline = watchdog.map(|duration| time::Instant::now() + duration);
        let mut selected = selected.into_iter();
        while let Some((task_id, mut handle, operation)) = selected.next() {
            let joined = if let Some(deadline) = watchdog_deadline {
                match time::timeout_at(deadline, &mut handle).await {
                    Ok(joined) => joined,
                    Err(_) => {
                        let mut tasks = self.tasks.lock().await;
                        tasks.insert(task_id, (handle, operation));
                        tasks.extend(
                            selected.map(|(id, handle, operation)| (id, (handle, operation))),
                        );
                        return Err(completions);
                    }
                }
            } else {
                handle.await
            };
            let outcome = match joined {
                Ok(Ok(TaskSuccess::Completed)) => {
                    tracing::info!("Task {:?} completed successfully", operation);
                    TaskCompletionOutcome::Success
                }
                Ok(Ok(TaskSuccess::TerminallyUnprovable)) => {
                    tracing::info!("Task {:?} completed as terminally unprovable", operation);
                    TaskCompletionOutcome::TerminallyUnprovable
                }
                Ok(Err(error)) => {
                    tracing::warn!("Task {:?} failed: {:?}", operation, error);
                    let error = error.to_string();
                    self.handle_task_failure(&operation);
                    TaskCompletionOutcome::Failed(TaskFailureClass::ReturnedError(error))
                }
                Err(panic) => {
                    tracing::error!("Task {:?} panicked: {:?}", operation, panic);
                    TaskCompletionOutcome::Failed(TaskFailureClass::Panicked)
                }
            };
            completions.push(TaskCompletion {
                task_id,
                class: operation.class(),
                target: operation.target(),
                outcome,
            });
        }
        Ok(completions)
    }

    fn handle_task_failure(&self, operation: &OperationSummary) {
        match operation.class() {
            TaskClass::Creation => {
                ProposerGauge::GameCreationError.increment(1.0);
            }
            TaskClass::Resolution => {
                ProposerGauge::GameResolutionError.increment(1.0);
            }
            TaskClass::Proving => {
                ProposerGauge::GameProvingError.increment(1.0);
            }
            TaskClass::Claim => {
                ProposerGauge::BondClaimingError.increment(1.0);
            }
        }
    }

    async fn determine_pending_operations(
        &self,
        ancestry_decision: AncestryDecision,
    ) -> Vec<OperationSummary> {
        let mut deduplicated = {
            let tasks = self.tasks.lock().await;
            tasks
                .values()
                .map(|(_, operation)| operation.deduplication_key())
                .collect::<HashSet<_>>()
        };
        let mut planned = Vec::new();

        // Reconcile an unresolved create even when new ancestry work is blocked, so a late
        // inclusion is adopted before any future proposal can be planned.
        if deduplicated.contains(&TaskDeduplicationKey::Creation) {
            tracing::info!("Game creation task already active");
        } else if let Some((sequence_number, parent_game_index)) = self
            .in_flight_creation
            .lock()
            .await
            .as_ref()
            .map(|record| (record.sequence_number, record.parent_game_index))
        {
            planned
                .push(OperationSummary::ReconcileCreation { sequence_number, parent_game_index });
            deduplicated.insert(TaskDeduplicationKey::Creation);
            tracing::info!("Successfully planned game creation reconciliation task");
        } else if ancestry_decision != AncestryDecision::Blocked {
            match self.plan_game_creation(&mut planned, &mut deduplicated, ancestry_decision).await
            {
                Ok(true) => tracing::info!("Successfully planned game creation task"),
                Ok(false) => {
                    tracing::debug!("No game creation needed - proposal interval not elapsed")
                }
                Err(e) => tracing::warn!("Failed to plan game creation task: {:?}", e),
            }
        }

        if ancestry_decision == AncestryDecision::Blocked {
            tracing::warn!("Skipping game creation and proving without a trustworthy L1 view");
        } else {
            match self.plan_game_defense_tasks(&mut planned, &mut deduplicated).await {
                Ok(true) => tracing::info!("Successfully planned game defense tasks"),
                Ok(false) => tracing::debug!("No games need defense or defense is at capacity"),
                Err(e) => tracing::warn!("Failed to plan game defense tasks: {:?}", e),
            }
        }

        if deduplicated.insert(TaskDeduplicationKey::Resolution) {
            planned.push(OperationSummary::ResolutionSweep);
            tracing::info!("Successfully planned game resolution task");
        }

        if deduplicated.insert(TaskDeduplicationKey::Claim) {
            planned.push(OperationSummary::ClaimSweep);
            tracing::info!("Successfully planned bond claim task");
        } else {
            tracing::info!("Bond claim task already active");
        }

        planned
    }

    async fn cycle_snapshot(&self, sync_disposition: SyncDisposition) -> CycleSnapshot {
        let (anchor, canonical_head_index, canonical_head_sequence_number, mut pending_games) = {
            let state = self.state.read().await;
            (
                state.anchor_game.as_ref().map(CompactGameSummary::from),
                state.canonical_head_index,
                state.canonical_head_sequence_number,
                state.pending_games.values().cloned().collect::<Vec<_>>(),
            )
        };
        pending_games.sort_unstable();
        let in_flight_creation =
            self.in_flight_creation.lock().await.as_ref().map(|creation| InFlightCreationSummary {
                sequence_number: creation.sequence_number,
                parent_game_index: creation.parent_game_index,
            });
        let mut active_tasks = {
            let tasks = self.tasks.lock().await;
            tasks
                .iter()
                .map(|(task_id, (_, operation))| ActiveTaskSummary {
                    task_id: *task_id,
                    class: operation.class(),
                    target: operation.target(),
                    operation: operation.clone(),
                })
                .collect::<Vec<_>>()
        };
        active_tasks.sort_unstable_by(|left, right| {
            (&left.class, &left.target, left.task_id).cmp(&(
                &right.class,
                &right.target,
                right.task_id,
            ))
        });

        CycleSnapshot {
            last_successful_pinned_l1: self
                .last_successful_sync
                .read()
                .await
                .map(|sync| sync.pinned_l1),
            sync_disposition,
            anchor,
            canonical_head_index,
            canonical_head_sequence_number,
            pending_games,
            in_flight_creation,
            active_tasks,
        }
    }

    /// Log current task statistics
    async fn log_task_stats(&self) {
        let tasks = self.tasks.lock().await;
        let active_count = tasks.len();
        if active_count > 0 {
            let mut task_counts: HashMap<&str, usize> = HashMap::new();

            for (_, operation) in tasks.values() {
                let task_type = match operation.class() {
                    TaskClass::Creation => "GameCreation",
                    TaskClass::Resolution => "GameResolution",
                    TaskClass::Proving => "GameProving",
                    TaskClass::Claim => "BondClaim",
                };
                *task_counts.entry(task_type).or_insert(0) += 1;
            }

            let task_types: Vec<String> = task_counts
                .into_iter()
                .map(|(type_name, count)| format!("{type_name}: {count}"))
                .collect();

            tracing::info!("Active tasks: {} ({})", active_count, task_types.join(", "));
        }
    }

    /// Rechecks a game's cached ancestry against one latest L1 block.
    /// Defers on an anchor change or a `ChallengerWins` link; a disallowed link is ineligible.
    /// Proofs may cross a non-ZK anchor only after sync clears the old cached anchor.
    async fn latest_ancestry_eligibility(
        &self,
        index: U256,
        address: Address,
        allow_unsupported_anchor: bool,
    ) -> Result<ActionEligibility> {
        let (anchor_index, cached_anchor_address, chain) = {
            let state = self.state.read().await;
            if !state
                .games
                .get(&index)
                .is_some_and(|game| game.address == address && state.ancestry_eligible(game))
            {
                return Ok(ActionEligibility::Ineligible);
            }
            let Some(chain) = state.eligibility_chain(index) else {
                return Ok(ActionEligibility::Ineligible);
            };
            (
                state.anchor_game.as_ref().map(|anchor| anchor.index),
                state.anchor_game.as_ref().map_or(Address::ZERO, |anchor| anchor.address),
                chain,
            )
        };

        let head =
            self.l1_view.latest_head().await?.context("failed to fetch latest L1 ancestry head")?;
        let latest_block = BlockId::hash(head.hash);
        let latest_anchor_address = self.l1_view.registered_anchor_game(latest_block).await?;
        if latest_anchor_address != cached_anchor_address &&
            !(allow_unsupported_anchor &&
                cached_anchor_address == Address::ZERO &&
                latest_anchor_address != Address::ZERO &&
                self.l1_view.game_type(latest_anchor_address, latest_block).await? !=
                    ZK_GAME_TYPE)
        {
            tracing::info!(
                ?cached_anchor_address,
                ?latest_anchor_address,
                "Registered anchor changed at latest; deferring ancestry-gated action"
            );
            return Ok(ActionEligibility::Deferred);
        }

        for (game_index, game_address, registry) in chain {
            let (standing, status) = tokio::join!(
                self.l1_view.game_standing(game_address, registry, latest_block),
                self.l1_view.game_status(game_address, latest_block),
            );
            if standing?.disallowed() {
                let mut state = self.state.write().await;
                if let Some(game) = state.games.get_mut(&game_index) {
                    game.disallowed = true;
                }
                let mut guard = self.creation_guard.lock().await;
                self.clear_creation_guard_if_blocked(
                    &state,
                    &mut guard,
                    "tracked creation became ancestry-blocked at latest",
                );
                drop(guard);
                drop(state);
                self.compute_canonical_head().await;
                return Ok(ActionEligibility::Ineligible);
            }
            if GameStatus::try_from(status?).context("invalid ancestry game status")? ==
                GameStatus::ChallengerWins
            {
                tracing::info!(
                    game_index = %game_index,
                    ?game_address,
                    "Ancestry game is ChallengerWins at latest; waiting for confirmed sync"
                );
                return Ok(ActionEligibility::Deferred);
            }
        }

        let state = self.state.read().await;
        if !state
            .games
            .get(&index)
            .is_some_and(|game| game.address == address && state.ancestry_eligible(game))
        {
            return Ok(ActionEligibility::Ineligible);
        }
        if state.anchor_game.as_ref().map(|anchor| anchor.index) != anchor_index {
            return Ok(ActionEligibility::Deferred);
        }
        Ok(ActionEligibility::Eligible)
    }

    /// Resolves a chosen parent to the index creation should use. A current-registry
    /// rejection falls back to the anchor root without changing the game's own-registry
    /// standing; a missing or ancestry-blocked parent defers creation.
    async fn admissible_parent_index(&self, parent_game_index: u32) -> Result<Option<u32>> {
        let index = U256::from(parent_game_index);
        let Some(parent_address) =
            self.state.read().await.games.get(&index).map(|game| game.address)
        else {
            tracing::debug!(
                parent_game_index,
                "Chosen parent not in cache; deferring creation until the next sync"
            );
            return Ok(None);
        };
        match self.latest_ancestry_eligibility(index, parent_address, false).await? {
            ActionEligibility::Eligible => {}
            ActionEligibility::Deferred | ActionEligibility::Ineligible => return Ok(None),
        }

        let registry =
            self.l1_view.registered_game_args(BlockId::latest()).await?.anchor_state_registry;
        if self.l1_view.parent_standing(parent_address, registry).await?.disallowed() {
            tracing::info!(
                parent_game_index,
                ?parent_address,
                ?registry,
                "Chosen parent is disallowed by the registered registry; using the anchor root"
            );
            return Ok(Some(u32::MAX));
        }

        Ok(Some(parent_game_index))
    }

    async fn plan_game_creation(
        &self,
        planned: &mut Vec<OperationSummary>,
        deduplicated: &mut HashSet<TaskDeduplicationKey>,
        ancestry_decision: AncestryDecision,
    ) -> Result<bool> {
        let (should_create, next_sequence_number, parent_game_index) =
            self.plan_game_creation_decision(planned, deduplicated, ancestry_decision).await?;
        if !should_create {
            return Ok(false);
        }

        let parent_game_index = if parent_game_index == u32::MAX {
            parent_game_index
        } else {
            let Some(parent_game_index) = self.admissible_parent_index(parent_game_index).await?
            else {
                return Ok(false);
            };
            parent_game_index
        };

        planned.push(OperationSummary::ProposeGame {
            sequence_number: next_sequence_number,
            parent_game_index,
        });
        deduplicated.insert(TaskDeduplicationKey::Creation);
        Ok(true)
    }

    /// Check if we should create a game.
    ///
    /// In fast finality mode this first selects proving for owned
    /// unchallenged games without one (up to `OP_ZK_PROPOSER_FAST_FINALITY_PROVING_LIMIT`,
    /// counting ALL in-flight proving tasks), then skips creation while at
    /// that capacity: never create games faster than they can be proven.
    ///
    /// Compares the next proposal sequence number against the highest
    /// timestamp proposable under the configured safety level.
    ///
    /// Returns whether a game should be created, the sequence number to
    /// propose at, and the parent game index (dummy values when false).
    async fn plan_game_creation_decision(
        &self,
        planned: &mut Vec<OperationSummary>,
        deduplicated: &mut HashSet<TaskDeduplicationKey>,
        ancestry_decision: AncestryDecision,
    ) -> Result<(bool, u64, u32)> {
        if self.config.fast_finality_mode {
            let mut active_proving = deduplicated
                .iter()
                .filter(|key| matches!(key, TaskDeduplicationKey::Proving(_)))
                .count() as u64;
            if active_proving < self.config.fast_finality_proving_limit.get() {
                let known_prestates = self.prestates.known_prestates().await;
                let candidates =
                    self.state.read().await.fast_finality_candidates(self.proposer_address);
                for (index, game_address, deadline, prestate, registry_address) in candidates {
                    if active_proving >= self.config.fast_finality_proving_limit.get() {
                        tracing::debug!(
                            active = active_proving,
                            "Reached fast finality proving capacity while scanning"
                        );
                        break;
                    }
                    if deduplicated.contains(&TaskDeduplicationKey::Proving(game_address)) {
                        continue;
                    }
                    if !known_prestates.contains(&prestate) {
                        // A game we cannot prove (unknown or poisoned prestate); defense of a
                        // challenged one alarms separately.
                        tracing::debug!(
                            game_address = ?game_address,
                            "Skipping fast finality: unknown prestate"
                        );
                        continue;
                    }
                    if self.should_skip_proving(game_address, deadline, false).await? {
                        continue;
                    }
                    if self
                        .l1_view
                        .game_standing(game_address, registry_address, BlockId::latest())
                        .await?
                        .disallowed()
                    {
                        tracing::warn!(
                            game_index = %index,
                            ?game_address,
                            "Skipping fast finality: game is blacklisted or retired"
                        );
                        self.proof_engine.clear(game_address);
                        continue;
                    }
                    planned.push(OperationSummary::ProveGame {
                        factory_index: index,
                        address: game_address,
                        purpose: ProvingPurpose::FastFinality,
                    });
                    deduplicated.insert(TaskDeduplicationKey::Proving(game_address));
                    tracing::info!(
                        game_address = ?game_address,
                        game_index = %index,
                        "Planned fast finality proving"
                    );
                    active_proving += 1;
                }
            }
            if active_proving >= self.config.fast_finality_proving_limit.get() {
                tracing::info!(
                    active = active_proving,
                    limit = %self.config.fast_finality_proving_limit,
                    "Skipping game creation: at fast finality proving capacity"
                );
                return Ok((false, 0, u32::MAX));
            }
        }

        // Check if our game type matches the current respected game type.
        // The proposer should only create games when its type is the respected type.
        let respected_game_type = self.l1_view.respected_game_type(BlockId::latest()).await?;
        if ZK_GAME_TYPE != respected_game_type {
            tracing::warn!(
                proposer_game_type = ZK_GAME_TYPE,
                ?respected_game_type,
                "Skipping game creation, game type does not match respected type"
            );
            return Ok((false, 0, u32::MAX));
        }

        // Skip creation if the registered verifier or prestate is unusable.
        if !self.registered_args_usable_for_creation().await? {
            return Ok((false, 0, u32::MAX));
        }

        let (baseline_sequence_number, parent_game_index) = if ancestry_decision ==
            AncestryDecision::UnsupportedAnchor
        {
            let head = self.l1_view.latest_head().await?.context("latest L1 head unavailable")?;
            let block = BlockId::hash(head.hash);
            let anchor_address = self.l1_view.registered_anchor_game(block).await?;
            if anchor_address == Address::ZERO ||
                self.l1_view.game_type(anchor_address, block).await? == ZK_GAME_TYPE
            {
                return Ok((false, 0, u32::MAX));
            }
            let args = self.l1_view.registered_game_args(block).await?;
            let anchor = self.l1_view.anchor_root(args.anchor_state_registry, block).await?;
            if anchor.root == B256::ZERO {
                bail!("registered anchor root is zero");
            }
            let boundary = u64::try_from(anchor.sequence_number)
                .context("registered anchor sequence number exceeds u64")?;
            let cached_head = {
                let state = self.state.read().await;
                state.canonical_head_index.and(state.canonical_head_sequence_number).unwrap_or(0)
            };
            let last_created =
                self.creation_guard.lock().await.as_ref().map_or(0, |guard| guard.sequence_number);
            (boundary.max(cached_head).max(last_created), u32::MAX)
        } else {
            let state = self.state.read().await;

            let Some(canonical_head_sequence_number) = state.canonical_head_sequence_number else {
                tracing::info!("No canonical head; skipping game creation");
                return Ok((false, 0, u32::MAX));
            };

            // When the canonical head IS the anchor game, use u32::MAX (anchor path) instead of
            // referencing it by index. The contract requires parent.l2SeqNum > anchor.l2SeqNum,
            // so the anchor itself cannot be used as a parent via index.
            let anchor_index = state.anchor_game.as_ref().map(|a| a.index);
            let parent_game_index = state
                .canonical_head_index
                .filter(|&idx| anchor_index != Some(idx))
                .map(|index| index.to::<u32>())
                .unwrap_or(u32::MAX);

            (canonical_head_sequence_number, parent_game_index)
        };

        let max_proposable = self.max_proposable_timestamp().await?;
        let interval = self.config.proposal_interval_seconds;
        let next_sequence_number = if ancestry_decision == AncestryDecision::UnsupportedAnchor {
            // Every game here is a root from the anchor, so no cap bounds its span. The latest
            // point on a stable interval grid lets a restart find and adopt an unconfirmed own
            // root.
            max_proposable
                .checked_sub(baseline_sequence_number)
                .map(|elapsed| baseline_sequence_number + elapsed / interval * interval)
                .filter(|&next| next > baseline_sequence_number)
        } else {
            next_proposal_timestamp(
                baseline_sequence_number,
                interval,
                self.config.max_proposal_span_intervals.get(),
                max_proposable,
            )
        };
        let Some(next_sequence_number) = next_sequence_number else {
            tracing::debug!(
                head = baseline_sequence_number,
                max_proposable,
                "Skipping game creation: proposal interval not elapsed under safety bound"
            );
            return Ok((false, 0, u32::MAX));
        };

        // Guard against duplicate creation when the pinned cache lags behind the tip.
        // If we recently created a game at or beyond this sequence number, skip until the
        // cache catches up or the game is gone from L1 (see `release_creation_guard_if_dropped`).
        let guarded = self.creation_guard.lock().await.as_ref().map(|guard| guard.sequence_number);
        if let Some(guarded) = guarded &&
            next_sequence_number <= guarded &&
            !self.release_creation_guard_if_dropped().await?
        {
            tracing::debug!(
                next_sequence_number,
                guarded,
                "Skipping game creation: recently created game not yet cached or released"
            );
            return Ok((false, 0, u32::MAX));
        }

        Ok((true, next_sequence_number, parent_game_index))
    }

    /// Releases the creation guard once its game is gone from L1. Returns whether it released.
    ///
    /// For an uncached game only: keeps the guard while a transaction of ours is pooled or a
    /// usable game holds the uuid, following that game to a new address (our create re-included,
    /// since factory addresses commit to the parent block hash, or a copy, which is adopted), and
    /// releases it when the uuid is free or holds an unusable game.
    async fn release_creation_guard_if_dropped(&self) -> Result<bool> {
        let Some(guard) = self.creation_guard.lock().await.clone() else {
            return Ok(false);
        };
        let tracked = {
            let state = self.state.read().await;
            state.games.values().any(|game| game.address == guard.address) ||
                state.pending_games.values().any(|game| game.address == guard.address)
        };
        if tracked {
            return Ok(false);
        }
        // Pool first: a create that lands between the two reads then shows in the lookup. A
        // pending count below the latest only comes from inconsistent reads (a lagging or
        // load-balanced backend), so it keeps the guard too.
        let nonces = self.l1_view.nonce_state(self.proposer_address).await?;
        if nonces.pending != nonces.latest {
            return Ok(false);
        }
        let existing = self.l1_view.game_by_uuid(guard.root_claim, guard.extra_data).await?;
        if existing == guard.address {
            return Ok(false);
        }
        if existing != Address::ZERO &&
            let Some(adoption) = self.uuid_occupant(existing, guard.sequence_number).await?
        {
            let mut state = self.state.write().await;
            let mut current = self.creation_guard.lock().await;
            if let Some(current) =
                current.as_mut().filter(|current| current.address == guard.address)
            {
                tracing::info!(
                    from = ?guard.address,
                    to = ?existing,
                    ?adoption,
                    "Creation guard followed the game at its uuid"
                );
                current.address = existing;
                state.adopt(existing, adoption);
            }
            return Ok(false);
        }
        self.reset_creation_guard(Some(guard.address), "tracked creation is no longer on L1").await;
        Ok(true)
    }

    /// Returns the highest timestamp currently proposable under the
    /// configured safety level, from a fresh supernode response.
    async fn max_proposable_timestamp(&self) -> Result<u64> {
        let now = self.query_time.unix_timestamp()?;
        let horizon = self.superroot_source.proposal_horizon(now).await?;
        Ok(match self.config.proposal_safety {
            ProposalSafety::Safe => horizon.safe_timestamp,
            ProposalSafety::Finalized => horizon.finalized_timestamp,
        })
    }

    async fn spawn_planned_operations(
        &self,
        planned: Vec<OperationSummary>,
    ) -> Vec<ScheduledOperation> {
        let mut scheduled = Vec::with_capacity(planned.len());

        for operation in planned {
            let task_id = TaskId::allocate(&self.next_task_id);
            let proposer = self.clone();
            let operation_for_task = operation.clone();
            let handle = tokio::spawn(async move {
                match operation_for_task {
                    OperationSummary::ProposeGame { sequence_number, parent_game_index } => {
                        proposer.handle_game_creation(sequence_number, parent_game_index).await?;
                        Ok(TaskSuccess::Completed)
                    }
                    OperationSummary::ReconcileCreation { .. } => {
                        proposer.resolve_in_flight_creation().await?;
                        Ok(TaskSuccess::Completed)
                    }
                    OperationSummary::ProveGame { factory_index, address, .. } => {
                        let result = proposer.prove_game(address).await;
                        proposer.handle_game_proving_result(factory_index, address, result).await
                    }
                    OperationSummary::ResolutionSweep => {
                        proposer.resolve_games().await?;
                        Ok(TaskSuccess::Completed)
                    }
                    OperationSummary::ClaimSweep => {
                        proposer.claim_bonds().await?;
                        Ok(TaskSuccess::Completed)
                    }
                }
            });
            self.tasks.lock().await.insert(task_id, (handle, operation.clone()));
            if let OperationSummary::ProveGame { purpose, .. } = &operation {
                match purpose {
                    ProvingPurpose::Defense => ProposerGauge::GamesDefenseSpawned.increment(1.0),
                    ProvingPurpose::FastFinality => {
                        ProposerGauge::GamesFastFinalitySpawned.increment(1.0);
                    }
                }
            }
            tracing::info!(task_id = task_id.get(), ?operation, "Spawned proposer task");
            scheduled.push(ScheduledOperation { task_id, operation });
        }
        scheduled.sort_unstable_by(|left, right| {
            left.operation.cmp(&right.operation).then_with(|| left.task_id.cmp(&right.task_id))
        });
        scheduled
    }

    /// Selects owned challenged games by ascending deadline, up to the configured limit.
    #[tracing::instrument(name = "[[Defending]]", skip(self))]
    async fn plan_game_defense_tasks(
        &self,
        planned: &mut Vec<OperationSummary>,
        deduplicated: &mut HashSet<TaskDeduplicationKey>,
    ) -> Result<bool> {
        let known_prestates = self.prestates.known_prestates().await;
        let candidates = self.state.read().await.challenged_candidates(&self.owned_creators);

        let mut active_defense_tasks = {
            let tasks = self.tasks.lock().await;
            tasks
                .values()
                .filter(|(_, operation)| {
                    matches!(
                        operation,
                        OperationSummary::ProveGame { purpose: ProvingPurpose::Defense, .. }
                    )
                })
                .count() as u64
        } + planned
            .iter()
            .filter(|operation| {
                matches!(
                    operation,
                    OperationSummary::ProveGame { purpose: ProvingPurpose::Defense, .. }
                )
            })
            .count() as u64;
        let max_concurrent = self.config.max_concurrent_defense_tasks.get();
        let mut tasks_planned = false;

        for (index, game_address, deadline, prestate, registry_address) in candidates {
            if active_defense_tasks >= max_concurrent {
                tracing::debug!(
                    "The max concurrent defense tasks count ({}) has been reached",
                    max_concurrent
                );
                break;
            }

            if deduplicated.contains(&TaskDeduplicationKey::Proving(game_address)) {
                continue;
            }

            if !known_prestates.contains(&prestate) {
                // A challenged game this proposer cannot prove is a state
                // operators must notice: the bond is lost when the prove
                // deadline expires. Re-fetch attempts for the prestate are
                // bounded by the cache's negative-cache window.
                tracing::warn!(
                    game_index = %index,
                    game_address = ?game_address,
                    prestate = %prestate,
                    "Challenged game has an unknown or unusable prestate; cannot defend"
                );
                ProposerGauge::UnknownPrestateChallenged.increment(1.0);
                continue;
            }

            if self.should_skip_proving(game_address, deadline, true).await? {
                continue;
            }

            if self
                .l1_view
                .game_standing(game_address, registry_address, BlockId::latest())
                .await?
                .disallowed()
            {
                tracing::warn!(
                    game_index = %index,
                    ?game_address,
                    "Skipping defense: game is blacklisted or retired"
                );
                self.proof_engine.clear(game_address);
                continue;
            }

            planned.push(OperationSummary::ProveGame {
                factory_index: index,
                address: game_address,
                purpose: ProvingPurpose::Defense,
            });
            deduplicated.insert(TaskDeduplicationKey::Proving(game_address));
            tracing::info!(
                game_address = ?game_address,
                game_index = %index,
                "Planned defense for challenged game"
            );
            active_defense_tasks += 1;
            tasks_planned = true;
        }

        Ok(tasks_planned)
    }

    /// Check if proving should be skipped for any reason:
    /// - The game was found permanently unprovable earlier.
    /// - It is already proven or resolved on chain (pre-flight at `latest`; the cached status is
    ///   read at the pinned, lagged block, so a recently confirmed `prove()` or `resolve()` may not
    ///   be reflected yet - this avoids an expensive proof regeneration that could only revert on
    ///   submission).
    /// - Its deadline has passed (with a warning tier when it is approaching). For defense the
    ///   deadline is the prove window and the warning tier is keyed to `maxProveDuration`; for fast
    ///   finality it is the challenge window, keyed to `maxChallengeDuration`.
    async fn should_skip_proving(
        &self,
        game_address: Address,
        deadline: u64,
        is_defense: bool,
    ) -> Result<bool> {
        if self.undefendable.lock().await.contains(&game_address) {
            tracing::debug!(?game_address, "Skipping proving: game is permanently unprovable");
            return Ok(true);
        }

        let observed_status = match self.l1_view.proof_status(game_address).await {
            Ok(status) => match ProposalStatus::try_from(status) {
                Ok(
                    ProposalStatus::UnchallengedAndValidProofProvided |
                    ProposalStatus::ChallengedAndValidProofProvided |
                    ProposalStatus::Resolved,
                ) => {
                    tracing::info!(
                        ?game_address,
                        "Skipping proving: game already proven or resolved on chain"
                    );
                    self.proof_engine.clear(game_address);
                    return Ok(true);
                }
                Ok(status) => Some(status),
                Err(e) => {
                    tracing::warn!(
                        ?game_address,
                        error = %e,
                        "Pre-flight proposal status decode failed, proceeding with proving"
                    );
                    None
                }
            },
            Err(e) => {
                tracing::warn!(
                    ?game_address,
                    error = ?e,
                    "Pre-flight proposal status check failed, proceeding with proving"
                );
                None
            }
        };

        let now = self
            .l1_view
            .latest_l1_timestamp()
            .await
            .context("failed to fetch latest L1 block for game deadline")?;
        let max_duration = if is_defense {
            *self.max_prove_duration.get().context("max_prove_duration must be set via try_init")?
        } else {
            *self
                .max_challenge_duration
                .get()
                .context("max_challenge_duration must be set via try_init")?
        };
        match check_deadline_status(now, deadline, max_duration) {
            DeadlineStatus::Passed => {
                tracing::error!(
                    game_address = ?game_address,
                    deadline,
                    now,
                    "Game proving deadline passed, cannot prove"
                );
                if let Some(status) = observed_status &&
                    (status == ProposalStatus::Challenged) == is_defense
                {
                    self.record_deadline_for_address(game_address, status, deadline, now).await;
                }
                self.proof_engine.clear(game_address);
                return Ok(true);
            }
            DeadlineStatus::Approaching { hours_remaining } => {
                tracing::warn!(
                    game_address = ?game_address,
                    "Game proving deadline approaching, {:.1} hours remaining",
                    hours_remaining
                );
                ProposerGauge::DeadlineApproaching.increment(1.0);
            }
            DeadlineStatus::Ok => {}
        }
        Ok(false)
    }

    async fn handle_game_proving_result(
        &self,
        game_index: U256,
        game_address: Address,
        result: Result<TaskSuccess>,
    ) -> Result<TaskSuccess> {
        match result {
            Ok(success) => Ok(success),
            Err(err) if is_unprovable(&err) => {
                tracing::error!(
                    ?game_address,
                    error = %err,
                    "Game is permanently unprovable; giving up on proving it"
                );
                ProposerGauge::GameUnprovable.increment(1.0);
                let mut state = self.state.write().await;
                let progress_addresses_to_clear = if state
                    .games
                    .get(&game_index)
                    .is_some_and(|game| game.address == game_address)
                {
                    let blocked_addresses = state.invalidate_subtree(game_index);
                    self.reset_creation_guard_for_removed_games(
                        &blocked_addresses,
                        "tracked game blocked with unprovable subtree",
                    )
                    .await;
                    blocked_addresses
                } else {
                    vec![game_address]
                };
                drop(state);
                for address in progress_addresses_to_clear {
                    self.proof_engine.clear(address);
                }
                self.undefendable.lock().await.insert(game_address);
                Ok(TaskSuccess::TerminallyUnprovable)
            }
            Err(err) => {
                let can_retry = {
                    let state = self.state.read().await;
                    state.games.get(&game_index).is_some_and(|game| {
                        game.address == game_address &&
                            state.ancestry_eligible(game) &&
                            game.status == GameStatus::InProgress &&
                            awaiting_proof(game.proposal_status)
                    })
                };
                if !can_retry {
                    self.proof_engine.clear(game_address);
                }
                Err(err)
            }
        }
    }

    #[tracing::instrument(name = "[[Proving]]", skip(self), fields(game_address = ?game_address))]
    async fn prove_game(&self, game_address: Address) -> Result<TaskSuccess> {
        let start_time = Instant::now();

        // Games with disallowed ancestry remain cached for lifecycle work but
        // must not start or continue proof generation.
        let prestate = {
            let state = self.state.read().await;
            state
                .games
                .values()
                .find(|game| game.address == game_address && state.ancestry_eligible(game))
                .map(|game| game.absolute_prestate)
        };
        let Some(prestate) = prestate else {
            tracing::info!(?game_address, "Game is not ancestry-eligible; abandoning its proving");
            return Ok(TaskSuccess::Completed);
        };

        let proof_inputs = self.l1_view.proof_inputs(game_address).await?;
        // Each game keeps the verifier it was created with. A game on a verifier for another
        // circuit cannot be proven by this SDK at all, so give it up before buying a proof.
        // Reported as terminally unprovable, but not through `GameUnprovable`: its claim may
        // still be valid, it must stay tracked so it can resolve and pay out, and its children
        // carry their own verifiers.
        if !self.verifier_compatible(proof_inputs.verifier).await? {
            tracing::error!(
                ?game_address,
                "Game verifier rejects this SDK's proofs; giving up on proving it"
            );
            ProposerGauge::GameUnprovable.increment(1.0);
            self.undefendable.lock().await.insert(game_address);
            return Ok(TaskSuccess::TerminallyUnprovable);
        }
        let keys = if self.config.proof_provider.proves_with_sp1() {
            Some(self.prestates.proof_keys(prestate, self.config.proof_provider).await?)
        } else {
            None
        };

        let inputs = self.game_proof_inputs(proof_inputs, prestate);
        let responses = fetch_span_responses(self.superroot_source.as_ref(), &inputs).await?;
        let proof_bytes = self.proof_engine.prove(game_address, keys, inputs, responses).await?;

        match self.pre_submit_checks(game_address).await? {
            ActionEligibility::Eligible => {}
            // Keep the cached proof for reuse after sync.
            ActionEligibility::Deferred => return Ok(TaskSuccess::Completed),
            ActionEligibility::Ineligible => {
                self.proof_engine.clear(game_address);
                return Ok(TaskSuccess::Completed);
            }
        }

        let transaction_hash = self.action_executor.prove_game(game_address, proof_bytes).await?;
        self.proof_engine.clear(game_address);

        ProposerGauge::GamesProven.increment(1.0);
        ProposerGauge::ProvingDurationSeconds.set(start_time.elapsed().as_secs_f64());
        tracing::info!(
            game_address = ?game_address,
            tx_hash = ?transaction_hash,
            duration_s = start_time.elapsed().as_secs_f64(),
            "Game proven successfully"
        );
        Ok(TaskSuccess::Completed)
    }

    const fn game_proof_inputs(
        &self,
        proof_inputs: ProofInputs,
        prestate: B256,
    ) -> GameProofInputs {
        GameProofInputs {
            l1_head: proof_inputs.l1_head,
            l1_head_number: proof_inputs.l1_head_number,
            starting_root: proof_inputs.starting_root,
            starting_ts: proof_inputs.starting_sequence_number,
            root_claim: proof_inputs.root_claim,
            claim_ts: proof_inputs.sequence_number,
            prestate,
            prover: self.proposer_address,
        }
    }

    /// Checks whether a prepared proof may be submitted or must wait for ancestry synchronization.
    async fn pre_submit_checks(&self, game_address: Address) -> Result<ActionEligibility> {
        let game_index = {
            let state = self.state.read().await;
            state
                .games
                .values()
                .find(|game| game.address == game_address && state.ancestry_eligible(game))
                .map(|game| game.index)
        };
        let Some(game_index) = game_index else {
            tracing::info!(?game_address, "Skipping prove(): game is not ancestry-eligible");
            return Ok(ActionEligibility::Ineligible);
        };
        let eligibility = self.latest_ancestry_eligibility(game_index, game_address, true).await?;
        if eligibility != ActionEligibility::Eligible {
            tracing::info!(
                ?game_address,
                ?eligibility,
                "Skipping prove(): ancestry check did not permit submission"
            );
            return Ok(eligibility);
        }

        let claim = self.l1_view.game_claim(game_address, BlockId::latest()).await?;
        let status = ProposalStatus::try_from(claim.status)?;
        if !awaiting_proof(status) {
            tracing::info!(
                ?game_address,
                ?status,
                "Skipping prove(): game no longer awaiting a proof"
            );
            return Ok(ActionEligibility::Ineligible);
        }

        let now = self
            .l1_view
            .latest_l1_timestamp()
            .await
            .context("failed to fetch latest L1 block for game deadline")?;
        if now > claim.deadline {
            self.record_deadline_for_address(game_address, status, claim.deadline, now).await;
            tracing::warn!(
                ?game_address,
                deadline = claim.deadline,
                now,
                "Skipping prove(): game deadline passed mid-proving"
            );
            return Ok(ActionEligibility::Ineligible);
        }

        Ok(ActionEligibility::Eligible)
    }
}

/// Warn when less than `max_duration / DEADLINE_WARNING_DIVISOR` remains
/// before a game's proving deadline (the prove window for defense, the
/// challenge window for fast finality).
pub const DEADLINE_WARNING_DIVISOR: u64 = 2;

/// Status of a game's proving deadline.
#[derive(Debug, Clone, PartialEq)]
pub enum DeadlineStatus {
    /// Deadline has passed.
    Passed,
    /// Deadline is approaching (within the warning window).
    Approaching {
        /// Hours remaining until the deadline.
        hours_remaining: f64,
    },
    /// Plenty of time remains.
    Ok,
}

/// Classifies a prove deadline; equality has not passed.
pub fn check_deadline_status(now: u64, deadline: u64, max_duration: u64) -> DeadlineStatus {
    if now > deadline {
        return DeadlineStatus::Passed;
    }

    let time_remaining = deadline.saturating_sub(now);
    if time_remaining < max_duration / DEADLINE_WARNING_DIVISOR {
        let hours_remaining = time_remaining as f64 / 3600.0;
        DeadlineStatus::Approaching { hours_remaining }
    } else {
        DeadlineStatus::Ok
    }
}

/// A game still awaiting a proof: unchallenged (fast finality) or
/// challenged (defense). Proof-provided and `Resolved` games are past
/// proving.
pub(crate) const fn awaiting_proof(status: ProposalStatus) -> bool {
    matches!(status, ProposalStatus::Unchallenged | ProposalStatus::Challenged)
}

/// Result of fetching a game from the factory.
///
/// Games can either be added to the cache or dropped based on validation criteria.
#[derive(Debug)]
pub enum GameFetchResult {
    /// Game was successfully validated and added to cache
    ValidGame {
        /// Address of the validated game.
        game_address: Address,
        /// Claim deadline of the game (L1 timestamp, seconds).
        deadline: u64,
    },
    /// Game type is unsupported
    UnsupportedType {
        /// Address of the rejected game.
        game_address: Address,
    },
    /// A proposer-created game retained outside the eligible DAG only to
    /// finish claiming its refunded creation bond.
    LifecycleOnly {
        /// Address of the retained game.
        game_address: Address,
        /// Claim deadline of the game (L1 timestamp, seconds).
        deadline: u64,
    },
    /// Game is invalid
    InvalidGame {
        /// Factory index of the invalid game.
        index: U256,
    },
    /// The game's timestamp is not yet safe from this node's view, so it
    /// cannot be validated. It remains outside the DAG and is re-validated
    /// each sync until data appears or the horizon expires. Only games from
    /// owned creators are pending.
    Pending {
        /// Factory index of the pending game.
        index: U256,
        /// Address of the pending game.
        game_address: Address,
        /// Factory index of the parent game.
        parent_index: u32,
        /// Super-root timestamp of the pending game.
        sequence_number: u64,
        /// Claim deadline of the game (L1 timestamp, seconds), used by the
        /// pending eviction cutoff.
        deadline: u64,
        /// The game's `absolutePrestate()`: games of owned creators with a
        /// known prestate are exempt from pending eviction.
        prestate: B256,
        /// The game's creator.
        creator: Address,
    },
    /// Game was already present in the cache
    AlreadyExists,
}

/// Cursor that tracks dispute-game indices, representing the current position in the ordered
/// factory sequence.
///
/// Wraps `Option<U256>`:
/// - `Some(i)`: concrete position within the factory's ordered game sequence.
/// - `None`: sentinel meaning "no position" (before first game / past zero / uninitialized).
#[derive(Default, Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    index: Option<U256>,
}

impl Cursor {
    /// Create a cursor with no index.
    pub const fn none() -> Self {
        Self { index: None }
    }

    /// Get the current index of the cursor.
    pub const fn index(&self) -> Option<U256> {
        self.index
    }

    /// Step the cursor back by one. If the cursor is at zero, it becomes `None`.
    pub fn step_back(&mut self) {
        if let Some(idx) = self.index {
            if idx > U256::ZERO {
                self.index = Some(idx.saturating_sub(U256::ONE));
            } else {
                self.index = None;
            }
        }
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.index {
            Some(idx) => write!(f, "{idx}"),
            None => write!(f, "None"),
        }
    }
}

impl From<U256> for Cursor {
    fn from(idx: U256) -> Self {
        Self { index: Some(idx) }
    }
}

/// Picks the sequence number for the next proposal, or `None` when the proposal interval has
/// not elapsed under the safety bound.
///
/// Normally `head + interval` (fixed grid). When the head lags the bound by two or more
/// intervals, the game reaches toward `max_proposable` but spans at most `max_span_intervals`
/// intervals, so the proposer catches up when one game takes longer than an interval to create
/// or prove. Root games can exceed the cap; see the README's proposer section.
pub fn next_proposal_timestamp(
    head: u64,
    interval: u64,
    max_span_intervals: u64,
    max_proposable: u64,
) -> Option<u64> {
    let next = head.checked_add(interval).filter(|&next| next <= max_proposable)?;
    if max_proposable - head >= interval.saturating_mul(2) {
        let max_span = interval.saturating_mul(max_span_intervals);
        Some(max_proposable.min(head.saturating_add(max_span)))
    } else {
        Some(next)
    }
}

/// Advances the UUID-collision walk by one second, bounded by the safety
/// limit. `None` means the walk reached the bound and creation must defer to
/// the next sync (an identical valid game already exists at every candidate
/// timestamp up to the bound).
pub fn advance_collision_timestamp(current: u64, max_proposable: u64) -> Option<u64> {
    let next = current.checked_add(1)?;
    (next <= max_proposable).then_some(next)
}

/// Action to take for a resolved cached game in the two-phase
/// `DelayedWETH` claim flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BondClaimAction {
    /// Phase (a): credit remains and the game is finalized - call
    /// `claimCredit` to zero the credit and unlock the WETH withdrawal
    /// (claimCredit's implicit closeGame reverts before finality).
    Unlock,
    /// The game is finalized but still open and owes this proposer nothing -
    /// call `claimCredit` so its implicit `closeGame` fixes the distribution mode.
    Close,
    /// Phase (b): a withdrawal is recorded and the WETH delay has elapsed
    /// in CHAIN time - call `claimCredit` again for the payout.
    Payout,
    /// Nothing actionable yet (unfinalized game, or immature withdrawal).
    Wait,
    /// Closed, with no credit and no pending withdrawal - the game can be evicted.
    Done,
}

/// Two-phase `DelayedWETH` claim decision. `l1_now` MUST be an L1 block
/// timestamp: `DelayedWETH.withdraw` enforces
/// `timestamp + DELAY_SECONDS <= block.timestamp`, and wall-clock time
/// diverges from chain time under devstack time travel.
pub fn bond_claim_action(
    is_finalized: bool,
    closed: bool,
    credit: U256,
    withdrawal_amount: U256,
    withdrawal_ts: u64,
    weth_delay: u64,
    l1_now: u64,
) -> BondClaimAction {
    if is_finalized && credit > U256::ZERO {
        return BondClaimAction::Unlock;
    }
    if withdrawal_amount > U256::ZERO && withdrawal_matured(withdrawal_ts, weth_delay, l1_now) {
        return BondClaimAction::Payout;
    }
    if is_finalized && credit == U256::ZERO && withdrawal_amount == U256::ZERO {
        return if closed { BondClaimAction::Done } else { BondClaimAction::Close };
    }
    BondClaimAction::Wait
}

/// Returns whether a recorded `DelayedWETH` withdrawal has matured at the
/// given L1 timestamp.
pub fn withdrawal_matured(withdrawal_ts: u64, weth_delay: u64, l1_now: u64) -> bool {
    withdrawal_ts != 0 &&
        withdrawal_ts.checked_add(weth_delay).is_some_and(|deadline| l1_now >= deadline)
}

/// Returns whether a game deadline is more than the maximum allowed lag
/// behind the anchor deadline.
pub const fn beyond_deadline_lag(anchor_deadline: u64, game_deadline: u64, max_lag: u64) -> bool {
    game_deadline.saturating_add(max_lag) < anchor_deadline
}

/// Policy for game creation when the registered prestate's programs cannot
/// be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownPrestatePolicy {
    /// Skip creation until the programs become loadable. The conservative
    /// default: never bond a game we could not defend.
    Pause,
    /// Warn and create anyway (liveness-first).
    Continue,
}

/// The active policy.
pub const UNKNOWN_PRESTATE_POLICY: UnknownPrestatePolicy = UnknownPrestatePolicy::Pause;

/// How long a failed prestate artifact load is cached before the next fetch
/// attempt. Bounds `OP_ZK_PROPOSER_PRESTATES_URL` traffic and log noise for genuinely
/// unknown prestates while keeping them retryable: an operator can publish
/// artifacts later and the proposer self-heals without a restart.
pub const UNKNOWN_PRESTATE_RETRY: Duration = Duration::from_secs(60);

/// A cached prestate: its program ELFs plus lazily initialized proving keys.
#[derive(Debug)]
pub struct PrestateEntry {
    programs: Arc<PrestatePrograms>,
    /// Lazily initialized proving keys and the vkey-verification verdict
    /// (SP1 providers only; mock mode never initializes this). A stored
    /// `Err` poisons the entry: setup already ran and a vkey check failed
    /// (or setup itself failed), so the outcome is deterministic and never
    /// retried.
    keys: OnceCell<Result<Arc<ProofKeys>, PrestateKeyError>>,
    /// One-shot latch claiming the right to start background key setup for
    /// this entry (see `try_kick_key_setup`).
    setup_kicked: AtomicBool,
}

/// Why a prestate's proving keys are unusable. Cloneable so the poisoned
/// verdict can be stored once and returned to every later caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrestateKeyError {
    /// The aggregation ELF's verifying key does not hash to the on-chain
    /// prestate: the published artifacts cannot prove games with this
    /// prestate.
    VkeyMismatch {
        /// The on-chain prestate the artifacts are keyed by.
        expected: B256,
        /// The verifying-key hash the aggregation ELF actually has.
        actual: B256,
    },
    /// A program ELF does not hold the verifying key of the program it verifies exactly once.
    PinnedVkeyMismatch {
        /// The program whose ELF must pin the key.
        program: &'static str,
        /// The bytes32 hash of the pinned program's verifying key.
        vkey: String,
        /// How many times the ELF holds the key.
        occurrences: usize,
    },
    /// SP1 proving-key setup failed.
    Setup(String),
}

impl std::fmt::Display for PrestateKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VkeyMismatch { expected, actual } => write!(
                f,
                "aggregation ELF verifying key {actual} does not hash to prestate {expected}"
            ),
            Self::PinnedVkeyMismatch { program, vkey, occurrences } => write!(
                f,
                "{program} ELF holds verifying key {vkey} {occurrences} times, expected exactly once"
            ),
            Self::Setup(err) => write!(f, "SP1 proving-key setup failed: {err}"),
        }
    }
}

impl std::error::Error for PrestateKeyError {}

/// Checks that `programs` are the programs that `prestate` pins: the aggregation vkey hashes to
/// `prestate`, the aggregation ELF pins the super-range vkey, and the super-range ELF pins the
/// log-commitment vkey, each exactly once. SP1 execution does not bind deferred proofs to the
/// guest's digests, so only this check finds a mismatch before a proof request.
fn verify_vkeys(
    prestate: B256,
    programs: &PrestatePrograms,
    keys: &ProofKeys,
) -> Result<(), PrestateKeyError> {
    let actual = B256::from(keys.agg_vk.bytes32_raw());
    if actual != prestate {
        return Err(PrestateKeyError::VkeyMismatch { expected: prestate, actual });
    }
    for (program, elf, pinned) in [
        ("super-aggregation", &programs.aggregation_elf, &keys.range_vk),
        ("super-range", &programs.range_elf, &keys.log_vk),
    ] {
        let occurrences = pinned_vkey_occurrences(elf, &pinned.hash_u32());
        if occurrences != 1 {
            return Err(PrestateKeyError::PinnedVkeyMismatch {
                program,
                vkey: pinned.bytes32(),
                occurrences,
            });
        }
    }
    Ok(())
}

/// The occurrences in `elf` of `vkey` as a guest embeds it: its words in little-endian order.
fn pinned_vkey_occurrences(elf: &[u8], vkey: &[u32; 8]) -> usize {
    let needle: Vec<u8> = vkey.iter().flat_map(|word| word.to_le_bytes()).collect();
    elf.windows(needle.len()).filter(|window| *window == needle.as_slice()).count()
}

/// Prestate program cache: loaded ELFs keyed by `absolutePrestate()` hash,
/// fetched from the base `OP_ZK_PROPOSER_PRESTATES_URL` on demand, plus per-prestate SP1
/// proving keys for the defend path.
///
/// The artifact directory is consulted live on every cache miss (subject to
/// the negative-cache retry window), so a hardfork that rotates the
/// registered prestate only requires publishing the new program artifacts,
/// not restarting the proposer.
#[derive(Debug)]
pub struct PrestateCache {
    programs: RwLock<HashMap<B256, Arc<PrestateEntry>>>,
    /// Negative cache: prestates whose last artifact load failed, with the
    /// time of that attempt. No re-fetch (or re-log) happens until
    /// `unknown_retry` elapses.
    misses: RwLock<HashMap<B256, Instant>>,
    url: Url,
    unknown_retry: Duration,
}

impl PrestateCache {
    /// Creates an empty cache backed by `url` with the default
    /// [`UNKNOWN_PRESTATE_RETRY`] window.
    pub fn new(url: Url) -> Self {
        Self::with_retry_window(url, UNKNOWN_PRESTATE_RETRY)
    }

    /// Creates an empty cache with the given negative-cache retry window.
    pub fn with_retry_window(url: Url, unknown_retry: Duration) -> Self {
        Self {
            programs: RwLock::new(HashMap::new()),
            misses: RwLock::new(HashMap::new()),
            url,
            unknown_retry,
        }
    }

    /// Loads program ELFs unless a recent miss is cached. An unpoisoned
    /// loaded entry returns true even when SP1 proving keys are not
    /// initialized; `prestate_usable_for_creation` applies that separate
    /// creation gate.
    ///
    /// Poisoned entries are re-fetched on the negative-cache cadence and
    /// replaced only when published bytes change. Load failures and unchanged
    /// poisoned artifacts follow [`UNKNOWN_PRESTATE_POLICY`].
    pub async fn ensure_loaded(&self, prestate: B256) -> bool {
        let poisoned_programs = match self.programs.read().await.get(&prestate) {
            Some(entry) if !matches!(entry.keys.get(), Some(Err(_))) => return true,
            Some(entry) => Some(entry.programs.clone()),
            None => None,
        };
        let unknown = match UNKNOWN_PRESTATE_POLICY {
            UnknownPrestatePolicy::Pause => false,
            UnknownPrestatePolicy::Continue => true,
        };
        if let Some(last_attempt) = self.misses.read().await.get(&prestate) &&
            last_attempt.elapsed() < self.unknown_retry
        {
            return unknown;
        }
        match load_prestate(&self.url, prestate).await {
            Ok(programs) => {
                if let Some(poisoned) = poisoned_programs {
                    if *poisoned == programs {
                        // Identical artifacts would poison again; keep the
                        // stored verdict and re-check on the next window.
                        let prestates_url = crate::env_var("PRESTATES_URL");
                        tracing::warn!(
                            prestate = %prestate,
                            "Prestate stays poisoned: published artifacts are unchanged \
                             (publish corrected artifacts under {prestates_url} to heal)"
                        );
                        self.misses.write().await.insert(prestate, Instant::now());
                        return unknown;
                    }
                    tracing::info!(
                        prestate = %prestate,
                        "Published artifacts changed; replacing poisoned prestate entry"
                    );
                }
                tracing::info!(
                    prestate = %prestate,
                    aggregation_elf_bytes = programs.aggregation_elf.len(),
                    range_elf_bytes = programs.range_elf.len(),
                    log_commitment_elf_bytes = programs.log_commitment_elf.len(),
                    "Loaded prestate programs"
                );
                self.misses.write().await.remove(&prestate);
                self.programs.write().await.insert(
                    prestate,
                    Arc::new(PrestateEntry {
                        programs: Arc::new(programs),
                        keys: OnceCell::new(),
                        setup_kicked: AtomicBool::new(false),
                    }),
                );
                true
            }
            Err(e) => {
                let prestates_url = crate::env_var("PRESTATES_URL");
                tracing::warn!(
                    prestate = %prestate,
                    error = %e,
                    retry_seconds = self.unknown_retry.as_secs(),
                    "Failed to load prestate programs \
                     (publish the artifacts under {prestates_url} if this is a hardfork)"
                );
                ProposerGauge::UnknownRegisteredPrestate.increment(1.0);
                self.misses.write().await.insert(prestate, Instant::now());
                unknown
            }
        }
    }

    /// Test-only: the loaded programs for `prestate`, if present.
    #[cfg(test)]
    pub(crate) async fn programs(&self, prestate: B256) -> Option<Arc<PrestatePrograms>> {
        self.programs.read().await.get(&prestate).map(|entry| entry.programs.clone())
    }

    /// Test-only: inserts programs for `prestate` without fetching.
    #[cfg(test)]
    pub(crate) async fn insert_for_tests(&self, prestate: B256, programs: PrestatePrograms) {
        self.programs.write().await.insert(
            prestate,
            Arc::new(PrestateEntry {
                programs: Arc::new(programs),
                keys: OnceCell::new(),
                setup_kicked: AtomicBool::new(false),
            }),
        );
    }

    /// Test-only: whether background key setup has been kicked for `prestate`, i.e. whether
    /// the creation gate got past its cheaper checks to the prestate verdict.
    #[cfg(test)]
    pub(crate) async fn setup_kicked_for_tests(&self, prestate: B256) -> bool {
        self.programs
            .read()
            .await
            .get(&prestate)
            .is_some_and(|entry| entry.setup_kicked.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Snapshot of the prestates the proposer can currently prove: loaded
    /// artifacts whose proving keys are not poisoned. Defending or resolving
    /// an owned game needs one; claims do not.
    pub async fn known_prestates(&self) -> HashSet<B256> {
        self.programs
            .read()
            .await
            .iter()
            .filter(|(_, entry)| !matches!(entry.keys.get(), Some(Err(_))))
            .map(|(prestate, _)| *prestate)
            .collect()
    }

    /// Non-blocking view of the proving-key verdict for `prestate`:
    /// `Some(true)` = set up and vkey-verified, `Some(false)` = poisoned,
    /// `None` = no verdict yet (setup pending or never started) or the
    /// prestate is not loaded.
    pub async fn key_verification_state(&self, prestate: B256) -> Option<bool> {
        self.programs
            .read()
            .await
            .get(&prestate)
            .and_then(|entry| entry.keys.get())
            .map(|outcome| outcome.is_ok())
    }

    /// Claims the one-shot right to start key setup for `prestate`'s entry.
    /// Returns true exactly once per entry; healing replaces the entry and
    /// re-arms the claim for the corrected artifacts.
    pub async fn try_kick_key_setup(&self, prestate: B256) -> bool {
        self.programs
            .read()
            .await
            .get(&prestate)
            .is_some_and(|entry| !entry.setup_kicked.swap(true, Ordering::Relaxed))
    }

    /// Returns the proving keys for `prestate`, running SP1 key setup on first
    /// use with an SP1 provider.
    ///
    /// Setup takes tens of seconds per ELF. The entry is cloned before setup
    /// so no map guard blocks cache readers or writers. When `verify_vkeys`
    /// fails, the entry is poisoned and excluded from [`Self::known_prestates`].
    pub async fn proof_keys(
        &self,
        prestate: B256,
        kind: ProofProviderKind,
    ) -> Result<Arc<ProofKeys>> {
        anyhow::ensure!(kind.proves_with_sp1(), "proving keys are unavailable in mock mode");
        let entry = self
            .programs
            .read()
            .await
            .get(&prestate)
            .cloned()
            .ok_or_else(|| anyhow!("prestate {prestate} is not loaded"))?;
        let programs = entry.programs.clone();
        let outcome = entry
            .keys
            .get_or_init(|| async move {
                match setup_proof_keys(&programs).await {
                    Ok(keys) => match verify_vkeys(prestate, &programs, &keys) {
                        Ok(()) => Ok(Arc::new(keys)),
                        Err(err) => {
                            tracing::error!(
                                prestate = %prestate,
                                error = %err,
                                "Prestate artifacts fail vkey verification; games with this \
                                 prestate cannot be defended with the published artifacts"
                            );
                            ProposerGauge::PrestateVkeyMismatch.increment(1.0);
                            Err(err)
                        }
                    },
                    Err(err) => Err(PrestateKeyError::Setup(err.to_string())),
                }
            })
            .await;
        outcome.clone().map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        sync::{
            Arc, Mutex as StdMutex,
            atomic::{AtomicU64, Ordering as AtomicOrdering},
        },
    };

    use alloy_eips::BlockId;
    use alloy_primitives::{Address, B256, U256, address, b256};
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_rpc_types_eth::Block;
    use alloy_signer_local::PrivateKeySigner;
    use async_trait::async_trait;
    use kona_sp1_host_utils::metrics::MetricsListen;
    use kona_sp1_super_range_executor::{
        BlockId as SuperBlockId, SuperRootAtTimestampResponse, SuperRootResponseData, SuperV1,
    };
    use tokio::sync::Barrier;

    use super::{
        ActionEligibility, AncestryDecision, ClaimPreflightDecision, CompactGameSummary,
        CreationGuard, Cursor, DEADLINE_WARNING_DIVISOR, DeadlineStatus, Game, GameFetchResult,
        GameSyncAction, GameSyncFacts, GameSyncRetention, InFlightCreation, LastSuccessfulSync,
        MAX_GAME_DEADLINE_LAG, OperationSummary, PrestateCache, Proposer, ProposerGauge,
        ProposerState, ProvingPurpose, SyncDisposition, TaskDeduplicationKey, TaskId, TaskSuccess,
        awaiting_proof, check_deadline_status, classify_claim_preflight, classify_game_sync,
        next_proposal_timestamp,
    };
    use crate::{
        TxErrorExt, ZK_GAME_TYPE,
        adapters::ProductionL1View,
        config::{
            AGGREGATION_ARTIFACT_SUFFIX, LOG_COMMITMENT_ARTIFACT_SUFFIX, PrestatePrograms,
            ProofProviderConfig, ProofProviderKind, ProposalSafety, ProposerConfig,
            RANGE_ARTIFACT_SUFFIX, RangeSplitCount,
        },
        contract::{
            BondDistributionMode, DisputeGameFactory, GameStatus, ProposalStatus, ZKGameArgs,
        },
        ports::{
            ActionExecutor, AnchorRoot, BondState, ClaimPreflight, FactoryGame, GameClaim,
            GameCreationReceipt, GameIdentity, GameLifecycle, GameStanding, GameValidity,
            L1BlockRef, L1View, NonceState, ProofEngine, ProofInputs, ProposalHorizon, QueryTime,
            SuperRootAtTimestamp, SuperRootSource, WithdrawalState,
        },
        prover::{MockProofProvider, ProofKeys, ProofProvider},
        proving::GameProofInputs,
        signer::{Signer, SignerLock},
        verifier::expected_verifier_hash,
    };

    struct TestQueryTime(u64);

    impl QueryTime for TestQueryTime {
        fn unix_timestamp(&self) -> anyhow::Result<u64> {
            Ok(self.0)
        }
    }

    struct ErrorQueryTime;

    impl QueryTime for ErrorQueryTime {
        fn unix_timestamp(&self) -> anyhow::Result<u64> {
            anyhow::bail!("query time unavailable")
        }
    }

    struct UnavailableSuperRootSource;

    #[async_trait]
    impl SuperRootSource for UnavailableSuperRootSource {
        async fn proposal_horizon(&self, _timestamp: u64) -> anyhow::Result<ProposalHorizon> {
            anyhow::bail!("super-root unavailable")
        }

        async fn super_root_at_timestamp(
            &self,
            _timestamp: u64,
        ) -> anyhow::Result<SuperRootAtTimestamp> {
            anyhow::bail!("super-root unavailable")
        }
    }

    struct ScriptedSuperRootSource {
        horizon: ProposalHorizon,
        roots: Vec<(u64, SuperRootAtTimestamp)>,
    }

    #[async_trait]
    impl SuperRootSource for ScriptedSuperRootSource {
        async fn proposal_horizon(&self, _timestamp: u64) -> anyhow::Result<ProposalHorizon> {
            Ok(self.horizon)
        }

        async fn super_root_at_timestamp(
            &self,
            timestamp: u64,
        ) -> anyhow::Result<SuperRootAtTimestamp> {
            self.roots
                .iter()
                .find(|(observed_timestamp, _)| *observed_timestamp == timestamp)
                .map(|(_, super_root_at)| super_root_at.clone())
                .ok_or_else(|| anyhow::anyhow!("missing super root at timestamp {timestamp}"))
        }
    }

    #[derive(Default)]
    pub(super) struct RecordingProofEngine {
        calls: StdMutex<Vec<(GameProofInputs, Vec<SuperRootAtTimestampResponse>)>>,
        proof: Vec<u8>,
        fail: bool,
        cleared: StdMutex<Vec<Address>>,
        pub(super) retried: parking_lot::Mutex<Vec<Address>>,
        cached: StdMutex<Option<Vec<u8>>>,
        generations: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ProofEngine for RecordingProofEngine {
        async fn prove_balance(&self) -> anyhow::Result<Option<f64>> {
            Ok(None)
        }

        async fn prove(
            &self,
            _game_address: Address,
            _keys: Option<Arc<ProofKeys>>,
            game: GameProofInputs,
            responses: Vec<SuperRootAtTimestampResponse>,
        ) -> anyhow::Result<Vec<u8>> {
            self.calls.lock().unwrap().push((game, responses));
            if self.fail {
                anyhow::bail!("proof execution failed")
            }
            let mut cached = self.cached.lock().unwrap();
            if let Some(proof) = cached.as_ref() {
                return Ok(proof.clone());
            }
            self.generations.fetch_add(1, AtomicOrdering::SeqCst);
            *cached = Some(self.proof.clone());
            Ok(self.proof.clone())
        }

        fn clear(&self, game_address: Address) {
            *self.cached.lock().unwrap() = None;
            self.cleared.lock().unwrap().push(game_address);
        }

        fn retry_terminal_requests(&self, game_address: Address) -> usize {
            self.retried.lock().push(game_address);
            0
        }

        fn request_counts(&self) -> crate::proving::ProofRequestCounts {
            crate::proving::ProofRequestCounts::new()
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum ActionCall {
        Create { root_claim: B256, extra_data: Vec<u8>, init_bond: U256 },
        Prove { game: Address, proof: Vec<u8> },
        Resolve(Address),
        ClaimCredit { game: Address, recipient: Address },
    }

    #[derive(Clone, Copy)]
    enum CreateFailure {
        Reverted,
        Uncertain,
    }

    #[derive(Default)]
    struct RecordingActionExecutor {
        calls: parking_lot::Mutex<Vec<ActionCall>>,
        create_failure: Option<CreateFailure>,
        prove_failures: StdMutex<usize>,
    }

    #[async_trait]
    impl ActionExecutor for RecordingActionExecutor {
        async fn create_game(
            &self,
            root_claim: B256,
            extra_data: Vec<u8>,
            init_bond: U256,
        ) -> anyhow::Result<GameCreationReceipt> {
            match self.create_failure {
                Some(CreateFailure::Reverted) => {
                    anyhow::bail!("{} receipt", crate::TX_REVERTED_PREFIX)
                }
                Some(CreateFailure::Uncertain) => {
                    anyhow::bail!("transaction submission uncertain")
                }
                None => {}
            }
            self.calls.lock().push(ActionCall::Create { root_claim, extra_data, init_bond });
            Ok(GameCreationReceipt {
                game_address: Address::left_padding_from(&[0xc1]),
                transaction_hash: B256::left_padding_from(&[0xc2]),
            })
        }

        async fn prove_game(&self, game: Address, proof: Vec<u8>) -> anyhow::Result<B256> {
            self.calls.lock().push(ActionCall::Prove { game, proof });
            let mut failures = self.prove_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                anyhow::bail!("prove transaction failed");
            }
            Ok(B256::left_padding_from(&[0xc3]))
        }

        async fn resolve_game(&self, game: Address) -> anyhow::Result<B256> {
            self.calls.lock().push(ActionCall::Resolve(game));
            Ok(B256::left_padding_from(&[0xd1]))
        }

        async fn claim_credit(&self, game: Address, recipient: Address) -> anyhow::Result<B256> {
            self.calls.lock().push(ActionCall::ClaimCredit { game, recipient });
            Ok(B256::left_padding_from(&[0xf1]))
        }
    }

    struct RecordingL1View {
        calls: StdMutex<Vec<&'static str>>,
        block_calls: StdMutex<Vec<(&'static str, BlockId)>>,
        anchor_targets: StdMutex<Vec<(Address, BlockId)>>,
        bond_targets: StdMutex<Vec<(Address, Address, Address, BlockId)>>,
        lifecycle_targets: StdMutex<Vec<(Address, Address, BlockId)>>,
        fail_on: Option<&'static str>,
        latest_head: Option<L1BlockRef>,
        block_ref: Option<L1BlockRef>,
        latest_game_index: Option<U256>,
        anchor_game: Address,
        registered_args: ZKGameArgs,
        anchor_root: AnchorRoot,
        anchor_snapshot: Option<(B256, Address, AnchorRoot)>,
        factory_game: FactoryGame,
        game_claim: GameClaim,
        game_identity: GameIdentity,
        game_validity: GameValidity,
        game_l1_head_number: u64,
        lifecycle: GameLifecycle,
        game_status: u8,
        game_statuses: HashMap<Address, u8>,
        game_status_barrier: StdMutex<Option<Arc<Barrier>>>,
        parent_status: u8,
        bond_state: BondState,
        claim_preflight: Option<(U256, WithdrawalState)>,
        init_bond: U256,
        game_by_uuid: Address,
        /// Game the uuid lookup returns once the pool has been read, in place of `game_by_uuid`.
        game_by_uuid_after_pool_read: Option<Address>,
        proof_inputs: ProofInputs,
        proof_standing: GameStanding,
        latest_l1_timestamp: u64,
        signer_balance: U256,
        lifecycles: HashMap<Address, GameLifecycle>,
        failing_lifecycle_game: Option<Address>,
        verifier_hash: B256,
        verifier_targets: StdMutex<Vec<Address>>,
        nonce_state: NonceState,
        /// Creator returned by `game_creator`; `None` panics, so a test fails on an unexpected
        /// read.
        game_creator: Option<Address>,
    }

    impl Default for RecordingL1View {
        fn default() -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
                block_calls: StdMutex::new(Vec::new()),
                anchor_targets: StdMutex::new(Vec::new()),
                bond_targets: StdMutex::new(Vec::new()),
                lifecycle_targets: StdMutex::new(Vec::new()),
                fail_on: None,
                latest_head: Some(L1BlockRef { hash: B256::ZERO, number: 1, timestamp: 1_000 }),
                block_ref: None,
                latest_game_index: None,
                anchor_game: Address::ZERO,
                registered_args: ZKGameArgs {
                    absolute_prestate: B256::ZERO,
                    verifier: Address::ZERO,
                    max_challenge_duration: 1,
                    max_prove_duration: 1,
                    challenger_bond: U256::ZERO,
                    anchor_state_registry: Address::ZERO,
                    weth: Address::ZERO,
                },
                anchor_root: AnchorRoot {
                    root: B256::left_padding_from(&[1]),
                    sequence_number: U256::ZERO,
                },
                anchor_snapshot: None,
                factory_game: FactoryGame { address: Address::ZERO, game_type: ZK_GAME_TYPE },
                game_claim: GameClaim {
                    status: ProposalStatus::Unchallenged as u8,
                    deadline: 2_000,
                    parent_index: u32::MAX,
                },
                game_identity: GameIdentity {
                    anchor_state_registry: Address::ZERO,
                    weth: Address::ZERO,
                    creator: TEST_SIGNER,
                    sequence_number: U256::ZERO,
                },
                game_validity: GameValidity {
                    root_claim: B256::ZERO,
                    was_respected: true,
                    status: GameStatus::InProgress,
                    absolute_prestate: B256::ZERO,
                },
                game_l1_head_number: 11,
                lifecycle: GameLifecycle {
                    proposal_status: ProposalStatus::Unchallenged,
                    deadline: 2_000,
                    parent_index: u32::MAX,
                    status: GameStatus::InProgress,
                    is_finalized: false,
                },
                game_status: GameStatus::InProgress as u8,
                game_statuses: HashMap::new(),
                game_status_barrier: StdMutex::new(None),
                parent_status: GameStatus::DefenderWins as u8,
                bond_state: BondState {
                    bond_distribution_mode: BondDistributionMode::Normal,
                    credit: U256::from(1),
                    refund_mode_credit: U256::ZERO,
                    withdrawal_amount: U256::ZERO,
                    withdrawal_timestamp: U256::ZERO,
                    delay: U256::ZERO,
                },
                claim_preflight: None,
                init_bond: U256::ZERO,
                game_by_uuid: Address::ZERO,
                game_by_uuid_after_pool_read: None,
                proof_inputs: ProofInputs::default(),
                proof_standing: GameStanding { blacklisted: false, retired: false },
                latest_l1_timestamp: 1_000,
                signer_balance: U256::ZERO,
                lifecycles: Default::default(),
                failing_lifecycle_game: None,
                verifier_hash: expected_verifier_hash(),
                verifier_targets: StdMutex::new(Vec::new()),
                nonce_state: NonceState { pending: 0, latest: 0 },
                game_creator: None,
            }
        }
    }

    impl RecordingL1View {
        fn record(&self, call: &'static str) {
            self.calls.lock().unwrap().push(call);
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }

        fn block_calls(&self) -> Vec<(&'static str, BlockId)> {
            self.block_calls.lock().unwrap().clone()
        }

        fn record_block(&self, call: &'static str, block: BlockId) {
            self.block_calls.lock().unwrap().push((call, block));
        }

        fn fail_if_configured(&self, call: &'static str) -> anyhow::Result<()> {
            if self.fail_on == Some(call) {
                anyhow::bail!("{call} unavailable")
            }
            Ok(())
        }
    }

    #[async_trait]
    impl L1View for RecordingL1View {
        async fn signer_balance(&self, _signer: Address) -> anyhow::Result<U256> {
            self.record("signer_balance");
            self.fail_if_configured("signer_balance")?;
            Ok(self.signer_balance)
        }

        async fn latest_head(&self) -> anyhow::Result<Option<L1BlockRef>> {
            self.record("latest_head");
            self.fail_if_configured("latest_head")?;
            Ok(self.latest_head)
        }

        async fn block_ref(&self, _number: u64) -> anyhow::Result<Option<L1BlockRef>> {
            self.record("block_ref");
            Ok(self.block_ref)
        }

        async fn registered_game_args(&self, block: BlockId) -> anyhow::Result<ZKGameArgs> {
            self.record("registered_game_args");
            self.record_block("registered_game_args", block);
            let mut args = self.registered_args.clone();
            if let Some((hash, registry, _)) = self.anchor_snapshot &&
                block == BlockId::hash(hash)
            {
                args.anchor_state_registry = registry;
            }
            Ok(args)
        }

        async fn anchor_root(
            &self,
            registry: Address,
            block: BlockId,
        ) -> anyhow::Result<AnchorRoot> {
            self.record("anchor_root");
            self.record_block("anchor_root", block);
            self.anchor_targets.lock().unwrap().push((registry, block));
            if let Some((hash, snapshot_registry, anchor)) = self.anchor_snapshot &&
                block == BlockId::hash(hash) &&
                registry == snapshot_registry
            {
                return Ok(anchor);
            }
            Ok(self.anchor_root)
        }

        async fn latest_game_index(&self, block: BlockId) -> anyhow::Result<Option<U256>> {
            self.record("latest_game_index");
            self.record_block("latest_game_index", block);
            self.fail_if_configured("latest_game_index")?;
            Ok(self.latest_game_index)
        }

        async fn registered_anchor_game(&self, block: BlockId) -> anyhow::Result<Address> {
            self.record("registered_anchor_game");
            self.record_block("registered_anchor_game", block);
            self.fail_if_configured("registered_anchor_game")?;
            Ok(self.anchor_game)
        }

        async fn game_type(&self, _game: Address, block: BlockId) -> anyhow::Result<u32> {
            self.record("game_type");
            self.record_block("game_type", block);
            Ok(self.factory_game.game_type)
        }

        async fn factory_game(&self, _index: U256, block: BlockId) -> anyhow::Result<FactoryGame> {
            self.record("factory_game");
            self.record_block("factory_game", block);
            self.fail_if_configured("factory_game")?;
            Ok(self.factory_game)
        }

        async fn game_claim(&self, _game: Address, block: BlockId) -> anyhow::Result<GameClaim> {
            self.record("game_claim");
            self.record_block("game_claim", block);
            self.fail_if_configured("game_claim")?;
            Ok(self.game_claim)
        }

        async fn game_identity(
            &self,
            _game: Address,
            block: BlockId,
        ) -> anyhow::Result<GameIdentity> {
            self.record("game_identity");
            self.record_block("game_identity", block);
            Ok(self.game_identity)
        }

        async fn game_validity(
            &self,
            _game: Address,
            block: BlockId,
        ) -> anyhow::Result<GameValidity> {
            self.record("game_validity");
            self.record_block("game_validity", block);
            Ok(self.game_validity)
        }

        async fn game_l1_head_number(&self, _game: Address, block: BlockId) -> anyhow::Result<u64> {
            self.record("game_l1_head_number");
            self.record_block("game_l1_head_number", block);
            self.fail_if_configured("game_l1_head_number")?;
            Ok(self.game_l1_head_number)
        }

        async fn game_lifecycle(
            &self,
            game: Address,
            registry: Address,
            block: BlockId,
        ) -> anyhow::Result<GameLifecycle> {
            self.record("game_lifecycle");
            self.record_block("game_lifecycle", block);
            self.lifecycle_targets.lock().unwrap().push((game, registry, block));
            if self.failing_lifecycle_game.is_none_or(|address| address == game) {
                self.fail_if_configured("game_lifecycle")?;
            }
            Ok(self.lifecycles.get(&game).copied().unwrap_or(self.lifecycle))
        }

        async fn parent_game_status(
            &self,
            _parent_index: u32,
            block: BlockId,
        ) -> anyhow::Result<u8> {
            self.record("parent_game_status");
            self.record_block("parent_game_status", block);
            Ok(self.parent_status)
        }

        async fn bond_state(
            &self,
            game: Address,
            weth: Address,
            proposer: Address,
            block: BlockId,
        ) -> anyhow::Result<BondState> {
            self.record("bond_state");
            self.record_block("bond_state", block);
            self.bond_targets.lock().unwrap().push((game, weth, proposer, block));
            Ok(self.bond_state)
        }

        async fn init_bond(&self) -> anyhow::Result<U256> {
            self.record("init_bond");
            Ok(self.init_bond)
        }

        async fn game_status(&self, game: Address, block: BlockId) -> anyhow::Result<u8> {
            self.record("game_status");
            self.record_block("game_status", block);
            let barrier = self.game_status_barrier.lock().unwrap().take();
            if let Some(barrier) = barrier {
                // Rendezvous on entry, then wait for the test to release the response.
                barrier.wait().await;
                barrier.wait().await;
            }
            Ok(self.game_statuses.get(&game).copied().unwrap_or(self.game_status))
        }

        async fn claim_preflight(
            &self,
            _game: Address,
            _weth: Address,
            _proposer: Address,
        ) -> ClaimPreflight {
            self.record("claim_preflight");
            let (credit, withdrawal) =
                self.claim_preflight.expect("unexpected L1 call: claim_preflight");
            ClaimPreflight {
                bond_distribution_mode: Ok(BondDistributionMode::Normal),
                credit: Ok(credit),
                refund_mode_credit: Ok(U256::ZERO),
                withdrawal: Ok(withdrawal),
            }
        }

        async fn weth_delay(&self, _weth: Address) -> anyhow::Result<U256> {
            panic!("unexpected L1 call: weth_delay")
        }

        async fn game_by_uuid(
            &self,
            _root_claim: B256,
            _extra_data: Vec<u8>,
        ) -> anyhow::Result<Address> {
            self.record("game_by_uuid");
            let landed =
                self.game_by_uuid_after_pool_read.filter(|_| self.calls().contains(&"nonce_state"));
            Ok(landed.unwrap_or(self.game_by_uuid))
        }

        async fn game_creator(&self, _game: Address) -> anyhow::Result<Address> {
            self.record("game_creator");
            Ok(self.game_creator.expect("unexpected L1 call: game_creator"))
        }

        async fn nonce_state(&self, _proposer: Address) -> anyhow::Result<NonceState> {
            self.record("nonce_state");
            self.fail_if_configured("nonce_state")?;
            Ok(self.nonce_state)
        }

        async fn respected_game_type(&self, _block: BlockId) -> anyhow::Result<u32> {
            panic!("unexpected L1 call: respected_game_type")
        }

        async fn parent_standing(
            &self,
            _game: Address,
            _registry: Address,
        ) -> anyhow::Result<GameStanding> {
            self.record("parent_standing");
            Ok(self.proof_standing)
        }

        async fn game_standing(
            &self,
            _game: Address,
            _registry: Address,
            block: BlockId,
        ) -> anyhow::Result<GameStanding> {
            self.record("game_standing");
            self.record_block("game_standing", block);
            self.fail_if_configured("game_standing")?;
            Ok(self.proof_standing)
        }

        async fn proof_status(&self, _game: Address) -> anyhow::Result<u8> {
            self.fail_if_configured("proof_status")?;
            Ok(self.game_claim.status)
        }

        async fn proof_inputs(&self, _game: Address) -> anyhow::Result<ProofInputs> {
            self.record("proof_inputs");
            Ok(self.proof_inputs)
        }

        async fn latest_l1_timestamp(&self) -> anyhow::Result<u64> {
            self.record("latest_l1_timestamp");
            Ok(self.latest_l1_timestamp)
        }

        async fn verifier_hash(&self, adapter: Address) -> anyhow::Result<B256> {
            self.record("verifier_hash");
            self.verifier_targets.lock().unwrap().push(adapter);
            self.fail_if_configured("verifier_hash")?;
            Ok(self.verifier_hash)
        }
    }

    fn super_root_at_timestamp(
        timestamp: u64,
        root: B256,
        current_l1: u64,
        required_l1: u64,
    ) -> SuperRootAtTimestamp {
        SuperRootAtTimestamp {
            response: SuperRootAtTimestampResponse {
                current_l1: SuperBlockId { number: current_l1, ..Default::default() },
                current_safe_timestamp: timestamp,
                current_local_safe_timestamp: timestamp,
                current_finalized_timestamp: timestamp,
                optimistic_at_timestamp: Default::default(),
                chain_ids: Vec::new(),
                data: Some(SuperRootResponseData {
                    verified_required_l1: SuperBlockId {
                        number: required_l1,
                        ..Default::default()
                    },
                    super_v1: SuperV1 { timestamp, chains: Vec::new() },
                    super_root: root,
                }),
            },
            root: Some(crate::superroot::SuperRootAt {
                proof_bytes: vec![timestamp as u8],
                super_root: root,
            }),
        }
    }

    fn canonical_super_root_at_timestamp(timestamp: u64) -> SuperRootAtTimestamp {
        use kona_sp1_super_range_executor::{ChainId, ChainIdAndOutput, proof_from_super_v1};

        let mut canonical = super_root_at_timestamp(timestamp, B256::ZERO, 12, 11);
        let data = canonical.response.data.as_mut().unwrap();
        data.super_v1.chains = vec![ChainIdAndOutput {
            chain_id: ChainId(U256::from(10)),
            output: B256::repeat_byte(0xab),
        }];
        data.super_root = B256::from(
            *kona_sp1_client_utils::super_root::hash_super_root_proof(
                &proof_from_super_v1(&data.super_v1).unwrap(),
            )
            .unwrap(),
        );
        canonical.root =
            crate::superroot::SuperrootClient::super_root_at(&canonical.response, timestamp)
                .unwrap();
        canonical
    }

    fn absent_super_root_at_timestamp(local_safe: u64) -> SuperRootAtTimestamp {
        SuperRootAtTimestamp {
            response: SuperRootAtTimestampResponse {
                current_l1: SuperBlockId::default(),
                current_safe_timestamp: local_safe,
                current_local_safe_timestamp: local_safe,
                current_finalized_timestamp: local_safe,
                optimistic_at_timestamp: Default::default(),
                chain_ids: Vec::new(),
                data: None,
            },
            root: None,
        }
    }

    /// The unit-test proposer signs with this fixed key, so test games default to an owned
    /// creator.
    const TEST_SIGNER_KEY: B256 =
        b256!("ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");
    const TEST_SIGNER: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");

    fn test_signer() -> SignerLock {
        SignerLock::new(Signer::LocalSigner(
            PrivateKeySigner::from_bytes(&TEST_SIGNER_KEY).unwrap(),
        ))
    }

    fn game_with(index: u64, parent_index: u32, l2_sequence_number: u64) -> Game {
        Game {
            index: U256::from(index),
            address: Address::left_padding_from(&[index as u8]),
            parent_index,
            l2_sequence_number,
            status: GameStatus::InProgress,
            proposal_status: ProposalStatus::Unchallenged,
            deadline: 0,
            should_attempt_to_resolve: false,
            should_attempt_to_claim_bond: false,
            absolute_prestate: B256::ZERO,
            creator: TEST_SIGNER,
            weth: Address::ZERO,
            anchor_state_registry: Address::ZERO,
            disallowed: false,
        }
    }

    fn write_test_prestate_artifacts(name: &str, prestate: B256) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("op-zk-proposer-sync-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for suffix in
            [AGGREGATION_ARTIFACT_SUFFIX, RANGE_ARTIFACT_SUFFIX, LOG_COMMITMENT_ARTIFACT_SUFFIX]
        {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut gz, b"elf").unwrap();
            std::fs::write(dir.join(format!("{prestate}{suffix}")), gz.finish().unwrap()).unwrap();
        }
        dir
    }

    fn test_config() -> ProposerConfig {
        ProposerConfig {
            l1_rpc: "http://127.0.0.1:1".parse().unwrap(),
            superroot_rpcs: vec!["http://127.0.0.1:1".parse().unwrap()],
            factory_address: Address::ZERO,
            prestates_url: "file:///nonexistent".parse().unwrap(),
            proposal_interval_seconds: 3600,
            max_proposal_span_intervals: std::num::NonZeroU64::MIN,
            proposal_safety: ProposalSafety::Finalized,
            fetch_interval: 30,
            metrics_listen: MetricsListen::Disabled,
            sync_l1_confirmations: 0,
            max_game_deadline_lag: MAX_GAME_DEADLINE_LAG,
            tx_confirmation_timeout: 60,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            proof_provider: ProofProviderKind::Mock,
            l1_beacon_rpc: "http://127.0.0.1:1".parse().unwrap(),
            l2_rpcs: Vec::new(),
            rollup_config_paths: None,
            l1_config_path: None,
            dependency_set_path: None,
            range_split_count: RangeSplitCount::one(),
            max_stdin_bytes: Default::default(),
            testing_max_range_chains: None,
            max_concurrent_range_proofs: std::num::NonZeroUsize::MIN,
            max_concurrent_defense_tasks: std::num::NonZeroU64::new(8).unwrap(),
            fast_finality_mode: false,
            fast_finality_proving_limit: std::num::NonZeroU64::MIN,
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
                max_price_per_pgu: Some(std::num::NonZeroU64::MIN),
                min_auction_period: 1,
            },
            local_cuda: Default::default(),
            log_path: crate::config::LogPath::Table,
            data_dir: None,
            owned_creators: Vec::new(),
        }
    }

    /// A proposer whose RPC endpoints are unreachable: everything that
    /// needs no chain read is exercisable (task accounting, undefendable
    /// set, deadline arms after a failed pre-flight read).
    async fn test_proposer() -> Proposer {
        test_proposer_with(test_config()).await
    }

    /// The same stub proposer with a caller-supplied config.
    async fn test_proposer_with(config: ProposerConfig) -> Proposer {
        let provider =
            ProviderBuilder::default().connect_http("http://127.0.0.1:1".parse().unwrap());
        test_proposer_with_config_and_provider(config, provider).await
    }

    async fn test_proposer_with_provider(provider: crate::L1Provider) -> Proposer {
        test_proposer_with_config_and_provider(test_config(), provider).await
    }

    /// An armed creation guard on `address` at `sequence_number`, with placeholder uuid inputs.
    fn guard_at(address: Address, sequence_number: u64) -> Option<CreationGuard> {
        Some(CreationGuard {
            address,
            sequence_number,
            root_claim: B256::ZERO,
            extra_data: Vec::new(),
        })
    }

    async fn test_proposer_with_config_and_provider(
        config: ProposerConfig,
        provider: crate::L1Provider,
    ) -> Proposer {
        let signer = test_signer();
        let factory = DisputeGameFactory::new(Address::ZERO, provider.clone());
        let l1_view =
            ProductionL1View::new(provider.clone(), factory.clone(), config.l1_rpc.clone());
        let mut proposer =
            Proposer::new(config, signer, factory, ProofProvider::Mock(MockProofProvider))
                .await
                .unwrap();
        proposer.l1_view = Arc::new(l1_view);
        proposer.query_time = Arc::new(TestQueryTime(1_000));
        proposer
    }

    fn push_claim_error_and_default_head(asserter: &Asserter) {
        push_claim_error_and_head(asserter, 1_000);
    }

    fn push_claim_error_and_head(asserter: &Asserter, timestamp: u64) {
        asserter.push_failure_msg("claimData unavailable");
        let mut block = Block::<alloy_rpc_types_eth::Transaction>::default();
        block.header.timestamp = timestamp;
        asserter.push_success(&block);
    }

    async fn insert_task(proposer: &Proposer, operation: OperationSummary) {
        let task_id = TaskId::allocate(&proposer.next_task_id);
        let handle = tokio::spawn(async { Ok(TaskSuccess::Completed) });
        proposer.tasks.lock().await.insert(task_id, (handle, operation));
    }

    mod alert_metrics {
        use super::*;
        use kona_sp1_host_utils::metrics::MetricsGauge;
        use metrics_exporter_prometheus::PrometheusBuilder;
        use std::num::NonZeroU64;

        async fn ready_proposer() -> Proposer {
            let mut proposer = test_proposer().await;
            proposer.l1_view = Arc::new(RecordingL1View::default());
            proposer.proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.superroot_source = Arc::new(UnavailableSuperRootSource);
            *proposer.last_successful_sync.write().await =
                RecordingL1View::default().latest_head.map(|pinned_l1| LastSuccessfulSync {
                    pinned_l1,
                    ancestry_decision: AncestryDecision::Allowed,
                });
            proposer.prestates.insert_for_tests(B256::ZERO, PrestatePrograms::stub(1)).await;
            proposer
        }

        #[tokio::test]
        async fn blocked_ancestry_reports_defense_deadline_unavailable() {
            let recorder = PrometheusBuilder::new().build_recorder();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let proposer = ready_proposer().await;
            proposer.last_successful_sync.write().await.as_mut().unwrap().ancestry_decision =
                AncestryDecision::Blocked;
            ProposerGauge::DefenseDeadlineRemainingSeconds.set(12.0);

            proposer.cycle().await.unwrap();

            assert!(
                recorder
                    .handle()
                    .render()
                    .contains("op_zk_proposer_defense_deadline_remaining_seconds NaN")
            );
        }

        #[tokio::test]
        async fn deadline_counter_tracks_windows_once_with_strict_expiry() {
            let recorder = PrometheusBuilder::new().build_recorder();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let mut proposer = ready_proposer().await;
            proposer.config.fast_finality_mode = true;
            let game = Game { creator: proposer.proposer_address, ..game_with(1, u32::MAX, 100) };
            assert!(
                !proposer
                    .record_game_deadline(&game, true, ProposalStatus::Unchallenged, 100, 100)
                    .await
            );
            assert!(
                proposer
                    .record_game_deadline(&game, true, ProposalStatus::Unchallenged, 100, 101)
                    .await
            );
            assert!(
                !proposer
                    .record_game_deadline(&game, true, ProposalStatus::Unchallenged, 100, 102)
                    .await
            );
            assert!(
                proposer
                    .record_game_deadline(&game, true, ProposalStatus::Challenged, 100, 102)
                    .await
            );
            assert!(
                !proposer
                    .record_game_deadline(&game, true, ProposalStatus::Challenged, 100, 103)
                    .await
            );
            assert!(
                proposer
                    .record_game_deadline(&game, true, ProposalStatus::Challenged, 110, 111)
                    .await
            );
            let scrape = recorder.handle().render();
            assert!(
                scrape.contains("op_zk_proposer_deadline_passed_total{window=\"fast_finality\"} 1")
            );
            assert!(scrape.contains("op_zk_proposer_deadline_passed_total{window=\"defense\"} 2"));
        }

        #[tokio::test]
        async fn sync_reports_queued_and_active_deadlines_without_metric_rpc_polling() {
            let recorder = PrometheusBuilder::new().build_recorder();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let mut proposer = ready_proposer().await;
            proposer.config.max_concurrent_defense_tasks = NonZeroU64::new(1).unwrap();
            let active = game_with(1, u32::MAX, 100);
            let queued = game_with(2, u32::MAX, 200);
            let lifecycle = GameLifecycle {
                proposal_status: ProposalStatus::Challenged,
                deadline: 1_010,
                ..RecordingL1View::default().lifecycle
            };
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(queued.index),
                lifecycle,
                lifecycles: HashMap::from([(
                    queued.address,
                    GameLifecycle { deadline: 995, ..lifecycle },
                )]),
                ..Default::default()
            });
            proposer.l1_view = view.clone();
            {
                let mut state = proposer.state.write().await;
                state.cursor = Cursor::from(queued.index);
                state.games =
                    HashMap::from([(active.index, active.clone()), (queued.index, queued)]);
            }
            insert_task(
                &proposer,
                OperationSummary::ProveGame {
                    factory_index: active.index,
                    address: active.address,
                    purpose: ProvingPurpose::FastFinality,
                },
            )
            .await;
            for _ in 0..2 {
                proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();
            }
            let calls_before = view.calls().len();
            proposer.fetch_proposer_metrics().await;
            let mut metric_calls = view.calls()[calls_before..].to_vec();
            metric_calls.sort_unstable();
            assert_eq!(metric_calls, ["nonce_state", "signer_balance"]);
            let scrape = recorder.handle().render();
            assert!(scrape.contains("op_zk_proposer_defense_deadline_remaining_seconds -5"));
            assert!(scrape.contains("op_zk_proposer_deadline_passed_total{window=\"defense\"} 1"));
            assert!(!scrape.contains("window=\"fast_finality\""));
        }

        #[tokio::test]
        async fn failed_sync_keeps_deadlines_unknown_without_blocking_balances() {
            let recorder = PrometheusBuilder::new().build_recorder();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let mut proposer = ready_proposer().await;
            let game = game_with(1, u32::MAX, 100);
            let other = game_with(2, u32::MAX, 200);
            {
                let mut state = proposer.state.write().await;
                state.cursor = Cursor::from(other.index);
                state.games.insert(game.index, game);
                state.games.insert(other.index, other.clone());
            }
            for (failure, now, expected, misses) in [
                (None, 1_000, "100", 0),
                (Some("game_lifecycle"), 1_101, "NaN", 1),
                (Some("game_standing"), 1_101, "NaN", 1),
                (None, 1_101, "-1", 2),
            ] {
                proposer.l1_view = Arc::new(RecordingL1View {
                    latest_game_index: Some(other.index),
                    fail_on: failure,
                    failing_lifecycle_game: Some(other.address),
                    signer_balance: U256::from(1_250_000_000_000_000_000u64),
                    lifecycle: GameLifecycle {
                        proposal_status: ProposalStatus::Challenged,
                        deadline: 1_100,
                        ..RecordingL1View::default().lifecycle
                    },
                    ..Default::default()
                });
                proposer.sync_games(BlockId::number(1), now).await.unwrap();
                proposer.fetch_proposer_metrics().await;
                let scrape = recorder.handle().render();
                assert!(scrape.contains(&format!(
                    "op_zk_proposer_defense_deadline_remaining_seconds {expected}"
                )));
                assert!(scrape.contains("op_zk_proposer_signer_balance_eth 1.25"));
                if misses > 0 {
                    assert!(scrape.contains(&format!(
                        "op_zk_proposer_deadline_passed_total{{window=\"defense\"}} {misses}"
                    )));
                }
            }
            proposer.l1_view =
                Arc::new(RecordingL1View { fail_on: Some("latest_head"), ..Default::default() });
            assert!(proposer.cycle().await.is_err());
            assert!(
                recorder
                    .handle()
                    .render()
                    .contains("op_zk_proposer_defense_deadline_remaining_seconds NaN")
            );
            proposer.l1_view = Arc::new(RecordingL1View::default());
            proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();
            let remaining = recorder
                .handle()
                .render()
                .lines()
                .find_map(|line| {
                    line.strip_prefix("op_zk_proposer_defense_deadline_remaining_seconds ")
                        .map(|value| value.parse::<f64>().unwrap())
                })
                .unwrap();
            assert_eq!(remaining, f64::INFINITY);
        }
    }

    #[tokio::test]
    async fn terminal_retry_skips_active_games() {
        let mut proposer = test_proposer().await;
        let engine = Arc::new(RecordingProofEngine::default());
        proposer.proof_engine = engine.clone();
        let defense = game_with(1, u32::MAX, 100);
        let fast_finality = game_with(2, u32::MAX, 100);
        let settled = game_with(3, u32::MAX, 100);
        for (game, purpose) in
            [(&defense, ProvingPurpose::Defense), (&fast_finality, ProvingPurpose::FastFinality)]
        {
            insert_task(
                &proposer,
                OperationSummary::ProveGame {
                    factory_index: game.index,
                    address: game.address,
                    purpose,
                },
            )
            .await;
        }
        for game in [&defense, &fast_finality, &settled] {
            proposer.state.write().await.games.insert(game.index, game.clone());
        }

        proposer.retry_terminal_proofs().await;
        assert_eq!(*engine.retried.lock(), vec![settled.address]);

        let tasks = proposer.tasks.lock().await.keys().copied().collect::<Vec<_>>();
        proposer.finalize_tasks(&tasks, None).await.unwrap();
        engine.retried.lock().clear();
        proposer.retry_terminal_proofs().await;
        assert_eq!(
            engine.retried.lock().iter().copied().collect::<HashSet<_>>(),
            HashSet::from([defense.address, fast_finality.address, settled.address]),
        );
    }

    #[test]
    fn task_id_allocation_rejects_exhaustion_without_wrapping() {
        let next_task_id = AtomicU64::new(u64::MAX);

        assert!(std::panic::catch_unwind(|| TaskId::allocate(&next_task_id)).is_err());
        assert_eq!(next_task_id.load(AtomicOrdering::Relaxed), u64::MAX);
    }

    async fn active_task_keys(proposer: &Proposer) -> HashSet<TaskDeduplicationKey> {
        proposer
            .tasks
            .lock()
            .await
            .values()
            .map(|(_, operation)| operation.deduplication_key())
            .collect()
    }

    #[tokio::test]
    async fn sync_state_pins_reads_to_selected_l1_hash() {
        let latest_hash = B256::repeat_byte(0x11);
        let confirmed_hash = B256::repeat_byte(0x22);
        let cases = [
            (0, L1BlockRef { hash: latest_hash, number: 5, timestamp: 1_000 }, None, latest_hash),
            (
                2,
                L1BlockRef { hash: latest_hash, number: 7, timestamp: 1_000 },
                Some(L1BlockRef { hash: confirmed_hash, number: 5, timestamp: 998 }),
                confirmed_hash,
            ),
        ];

        for (confirmations, latest_head, block_ref, expected_hash) in cases {
            let mut config = test_config();
            config.sync_l1_confirmations = confirmations;
            let mut proposer = test_proposer_with(config).await;
            let view = Arc::new(RecordingL1View {
                fail_on: Some("latest_game_index"),
                latest_head: Some(latest_head),
                block_ref,
                ..Default::default()
            });
            proposer.l1_view = view.clone();

            assert!(proposer.sync_state().await.is_err());
            assert_eq!(
                view.block_calls(),
                vec![("latest_game_index", BlockId::hash(expected_hash))]
            );
        }
    }

    #[tokio::test]
    async fn sync_head_failures_and_no_advance_outcomes_preserve_the_last_pin() {
        let cases = [
            (Some("latest_head"), 1, 3, 0, None, &["latest_head"] as &[_]),
            (None, 5, 5, 0, Some(SyncDisposition::UnchangedConfirmedHead), &["latest_head"]),
            (
                None,
                4,
                5,
                0,
                Some(SyncDisposition::ConfirmedHeadRegressed { observed_number: 4 }),
                &["latest_head"],
            ),
            (
                None,
                10,
                3,
                2,
                Some(SyncDisposition::ConfirmedBlockUnavailable),
                &["latest_head", "block_ref"],
            ),
        ];

        for (fail_on, head, previous_pin, confirmations, expected, expected_calls) in cases {
            let mut config = test_config();
            config.sync_l1_confirmations = confirmations;
            let mut proposer = test_proposer_with(config).await;
            let view = Arc::new(RecordingL1View {
                fail_on,
                latest_head: Some(L1BlockRef { hash: B256::ZERO, number: head, timestamp: 1_000 }),
                ..Default::default()
            });
            proposer.l1_view = view.clone();
            let previous_sync = LastSuccessfulSync {
                pinned_l1: L1BlockRef { hash: B256::ZERO, number: previous_pin, timestamp: 1_000 },
                ancestry_decision: AncestryDecision::Allowed,
            };
            *proposer.last_successful_sync.write().await = Some(previous_sync);
            match expected {
                Some(expected) => {
                    assert_eq!(proposer.sync_state().await.unwrap().disposition, expected)
                }
                None => assert!(proposer.sync_state().await.is_err()),
            }
            assert_eq!(*proposer.last_successful_sync.read().await, Some(previous_sync));
            assert_eq!(view.calls(), expected_calls);
        }
    }

    #[tokio::test]
    async fn sync_skip_paths_preserve_blocked_ancestry_work() {
        let cases = [
            (5, 5, 0, SyncDisposition::UnchangedConfirmedHead),
            (4, 5, 0, SyncDisposition::ConfirmedHeadRegressed { observed_number: 4 }),
            (10, 3, 2, SyncDisposition::ConfirmedBlockUnavailable),
        ];

        for (head, previous_pin, confirmations, expected_disposition) in cases {
            let mut config = test_config();
            config.sync_l1_confirmations = confirmations;
            let mut proposer = test_proposer_with(config).await;
            proposer.l1_view = Arc::new(RecordingL1View {
                latest_head: Some(L1BlockRef { hash: B256::ZERO, number: head, timestamp: 1_000 }),
                ..Default::default()
            });
            *proposer.last_successful_sync.write().await = Some(LastSuccessfulSync {
                pinned_l1: L1BlockRef { hash: B256::ZERO, number: previous_pin, timestamp: 900 },
                ancestry_decision: AncestryDecision::Blocked,
            });
            proposer.proof_retry_requested.store(true, AtomicOrdering::Relaxed);

            let result = proposer.cycle().await.unwrap();

            assert_eq!(result.snapshot.sync_disposition, expected_disposition);
            assert!(proposer.proof_retry_requested.load(AtomicOrdering::Relaxed));
            assert!(!result.scheduled.iter().any(|scheduled| matches!(
                scheduled.operation,
                OperationSummary::ProposeGame { .. } | OperationSummary::ProveGame { .. }
            )));
        }
    }

    #[tokio::test]
    async fn unavailable_confirmed_block_without_prior_sync_blocks_ancestry_work() {
        let mut config = test_config();
        config.sync_l1_confirmations = 2;
        let mut proposer = test_proposer_with(config).await;
        proposer.l1_view = Arc::new(RecordingL1View {
            latest_head: Some(L1BlockRef { hash: B256::ZERO, number: 10, timestamp: 1_000 }),
            block_ref: None,
            ..Default::default()
        });

        let outcome = proposer.sync_state().await.unwrap();

        assert_eq!(outcome.disposition, SyncDisposition::ConfirmedBlockUnavailable);
        assert_eq!(outcome.ancestry_decision, AncestryDecision::Blocked);
    }

    #[tokio::test]
    async fn sync_state_advances_only_once_when_head_is_block_zero() {
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            latest_head: Some(L1BlockRef { hash: B256::ZERO, number: 0, timestamp: 1_000 }),
            ..Default::default()
        });

        assert_eq!(proposer.sync_state().await.unwrap().disposition, SyncDisposition::Advanced);
        assert_eq!(
            proposer.sync_state().await.unwrap().disposition,
            SyncDisposition::UnchangedConfirmedHead
        );
    }

    #[tokio::test]
    async fn factory_failure_does_not_advance_the_successful_pin() {
        let view = Arc::new(RecordingL1View {
            latest_head: Some(L1BlockRef { hash: B256::ZERO, number: 5, timestamp: 1_000 }),
            fail_on: Some("latest_game_index"),
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = view.clone();
        let previous_sync = LastSuccessfulSync {
            pinned_l1: L1BlockRef { hash: B256::ZERO, number: 3, timestamp: 900 },
            ancestry_decision: AncestryDecision::Allowed,
        };
        *proposer.last_successful_sync.write().await = Some(previous_sync);
        let cursor = Cursor::from(U256::from(7));
        proposer.state.write().await.cursor = cursor.clone();

        assert!(proposer.sync_state().await.is_err());
        assert_eq!(*proposer.last_successful_sync.read().await, Some(previous_sync));
        assert_eq!(proposer.state.read().await.cursor, cursor);
        assert_eq!(view.calls(), vec!["latest_head", "latest_game_index"]);
    }

    #[tokio::test]
    async fn blocked_ancestry_still_reconciles_an_in_flight_creation() {
        let proposer = test_proposer().await;
        *proposer.in_flight_creation.lock().await = Some(InFlightCreation {
            root_claim: B256::left_padding_from(&[0x11]),
            extra_data: vec![0x22],
            sequence_number: 7_200,
            parent_game_index: 4,
        });

        let planned = proposer.determine_pending_operations(AncestryDecision::Blocked).await;

        assert!(planned.iter().any(|operation| matches!(
            operation,
            OperationSummary::ReconcileCreation { sequence_number: 7_200, parent_game_index: 4 }
        )));
        assert!(!planned.iter().any(|operation| matches!(
            operation,
            OperationSummary::ProposeGame { .. } | OperationSummary::ProveGame { .. }
        )));
    }

    #[tokio::test]
    async fn sync_factory_history_resets() {
        for (latest_game_index, cursor, expected_cursor) in [
            (None, Cursor::from(U256::from(7)), Cursor::none()),
            (Some(U256::ZERO), Cursor::from(U256::from(7)), Cursor::from(U256::ZERO)),
        ] {
            let view = Arc::new(RecordingL1View {
                latest_game_index,
                factory_game: FactoryGame {
                    address: Address::left_padding_from(&[0x44]),
                    game_type: ZK_GAME_TYPE + 1,
                },
                ..Default::default()
            });
            let mut proposer = test_proposer().await;
            proposer.l1_view = view;
            let proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.proof_engine = proof_engine.clone();
            let cached = game_with(4, u32::MAX, 100);
            let cached_address = cached.address;
            {
                let mut state = proposer.state.write().await;
                state.anchor_game = Some(cached.clone());
                state.canonical_head_index = Some(cached.index);
                state.canonical_head_sequence_number = Some(123);
                state.cursor = cursor;
                state.games.insert(cached.index, cached);
                state.invalid_games.insert(U256::from(3));
            }
            proposer.state.write().await.pending_games.insert(
                U256::from(9),
                CompactGameSummary {
                    factory_index: U256::from(9),
                    address: Address::ZERO,
                    parent_index: u32::MAX,
                    sequence_number: 0,
                },
            );
            *proposer.creation_guard.lock().await = guard_at(cached_address, 123);

            proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();

            let state = proposer.state.read().await;
            assert!(state.anchor_game.is_none());
            assert_eq!(state.canonical_head_index, None);
            assert_eq!(state.canonical_head_sequence_number, Some(123));
            assert_eq!(state.cursor, expected_cursor);
            assert!(state.games.is_empty());
            assert!(state.pending_games.is_empty());
            assert!(state.invalid_games.is_empty());
            drop(state);
            assert!(proposer.creation_guard.lock().await.is_none());
            assert_eq!(*proof_engine.cleared.lock().unwrap(), vec![cached_address]);
        }
    }

    #[tokio::test]
    async fn sync_failure_boundaries_preserve_cursor_and_isolate_existing_games() {
        let anchor_failure = Arc::new(RecordingL1View {
            latest_head: Some(L1BlockRef { hash: B256::ZERO, number: 5, timestamp: 1_000 }),
            latest_game_index: Some(U256::ZERO),
            fail_on: Some("registered_anchor_game"),
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = anchor_failure.clone();
        let previous_sync = LastSuccessfulSync {
            pinned_l1: L1BlockRef { hash: B256::ZERO, number: 3, timestamp: 900 },
            ancestry_decision: AncestryDecision::Allowed,
        };
        *proposer.last_successful_sync.write().await = Some(previous_sync);
        let cursor = Cursor::from(U256::ZERO);
        proposer.state.write().await.cursor = cursor.clone();
        assert!(proposer.sync_state().await.is_err());
        assert_eq!(*proposer.last_successful_sync.read().await, Some(previous_sync));
        assert_eq!(proposer.state.read().await.cursor, cursor);
        assert_eq!(
            anchor_failure.calls(),
            vec!["latest_head", "latest_game_index", "registered_anchor_game"]
        );

        let discovery_failure = Arc::new(RecordingL1View {
            latest_head: Some(L1BlockRef { hash: B256::ZERO, number: 5, timestamp: 1_000 }),
            latest_game_index: Some(U256::ZERO),
            fail_on: Some("factory_game"),
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = discovery_failure.clone();
        let previous_sync = LastSuccessfulSync {
            pinned_l1: L1BlockRef { hash: B256::ZERO, number: 3, timestamp: 900 },
            ancestry_decision: AncestryDecision::Allowed,
        };
        *proposer.last_successful_sync.write().await = Some(previous_sync);
        assert!(proposer.sync_state().await.is_err());
        assert_eq!(*proposer.last_successful_sync.read().await, Some(previous_sync));
        assert_eq!(proposer.state.read().await.cursor, Cursor::none());
        assert_eq!(
            discovery_failure.calls(),
            vec!["latest_head", "latest_game_index", "registered_anchor_game", "factory_game",]
        );

        let lifecycle_failure = Arc::new(RecordingL1View {
            latest_game_index: Some(U256::ZERO),
            fail_on: Some("game_lifecycle"),
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = lifecycle_failure.clone();
        let game = Game {
            status: GameStatus::DefenderWins,
            proposal_status: ProposalStatus::Challenged,
            deadline: 777,
            should_attempt_to_resolve: true,
            should_attempt_to_claim_bond: true,
            ..game_with(0, u32::MAX, 100)
        };
        {
            let mut state = proposer.state.write().await;
            state.cursor = Cursor::from(U256::ZERO);
            state.games.insert(game.index, game.clone());
        }
        proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();
        let cached = proposer.state.read().await.games.get(&game.index).unwrap().clone();
        assert_eq!(cached, game);
        assert_eq!(
            lifecycle_failure.calls(),
            vec!["latest_game_index", "registered_anchor_game", "game_lifecycle", "game_standing",]
        );

        let pending_failure = Arc::new(RecordingL1View {
            latest_game_index: Some(U256::ZERO),
            fail_on: Some("factory_game"),
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = pending_failure.clone();
        proposer.state.write().await.cursor = Cursor::from(U256::ZERO);
        proposer.state.write().await.pending_games.insert(
            U256::ZERO,
            CompactGameSummary {
                factory_index: U256::ZERO,
                address: Address::ZERO,
                parent_index: u32::MAX,
                sequence_number: 0,
            },
        );
        proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();
        assert!(proposer.state.read().await.pending_games.contains_key(&U256::ZERO));
        assert_eq!(
            pending_failure.calls(),
            vec!["latest_game_index", "registered_anchor_game", "factory_game"]
        );
    }

    #[tokio::test]
    async fn lifecycle_refresh_reads_the_active_status_branch_and_standing() {
        for (status, parent_index, expected_branch) in [
            (GameStatus::InProgress, 0, Some("parent_game_status")),
            (GameStatus::InProgress, u32::MAX, None),
            (GameStatus::DefenderWins, 0, Some("bond_state")),
            (GameStatus::ChallengerWins, 0, Some("bond_state")),
        ] {
            let prestate = B256::left_padding_from(&[0x77]);
            let game = Game {
                address: Address::left_padding_from(&[0x70]),
                absolute_prestate: prestate,
                anchor_state_registry: Address::left_padding_from(&[0xa1]),
                weth: Address::left_padding_from(&[0xb1]),
                ..game_with(0, parent_index, 100)
            };
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(U256::ZERO),
                anchor_game: Address::ZERO,
                lifecycle: GameLifecycle {
                    proposal_status: ProposalStatus::Unchallenged,
                    deadline: 2_000,
                    parent_index,
                    status,
                    is_finalized: false,
                },
                ..Default::default()
            });
            let mut proposer = test_proposer().await;
            let expected_lifecycle_target =
                (game.address, game.anchor_state_registry, BlockId::number(1));
            let expected_bond_target =
                (game.address, game.weth, proposer.proposer_address, BlockId::number(1));
            proposer.l1_view = view.clone();
            proposer.prestates.insert_for_tests(prestate, PrestatePrograms::stub(1)).await;
            if status == GameStatus::ChallengerWins {
                *proposer.creation_guard.lock().await = guard_at(game.address, 100);
            }
            {
                let mut state = proposer.state.write().await;
                state.cursor = Cursor::from(U256::ZERO);
                state.games.insert(game.index, game);
            }

            proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();

            let mut expected =
                vec!["latest_game_index", "registered_anchor_game", "game_lifecycle"];
            if let Some(branch) = expected_branch {
                expected.push(branch);
            }
            expected.push("game_standing");
            assert_eq!(
                view.block_calls(),
                expected.iter().map(|call| (*call, BlockId::number(1))).collect::<Vec<_>>(),
                "status {status:?}, parent {parent_index}"
            );
            assert_eq!(
                *view.lifecycle_targets.lock().unwrap(),
                vec![expected_lifecycle_target],
                "status {status:?}, parent {parent_index}"
            );
            if status != GameStatus::InProgress {
                assert_eq!(*view.bond_targets.lock().unwrap(), vec![expected_bond_target]);
            }

            let state = proposer.state.read().await;
            if status == GameStatus::ChallengerWins {
                assert!(state.invalid_games.contains(&U256::ZERO));
                assert!(proposer.creation_guard.lock().await.is_none());
            }
            let cached = state.games.get(&U256::ZERO).unwrap();
            assert_eq!(cached.status, status);
            assert_eq!(cached.proposal_status, ProposalStatus::Unchallenged);
            assert_eq!(cached.deadline, 2_000);
            assert!(!cached.should_attempt_to_resolve);
            assert!(!cached.should_attempt_to_claim_bond);
        }
    }

    #[tokio::test]
    async fn lifecycle_refresh_loads_cached_prestates() {
        let prestate = B256::left_padding_from(&[0x66]);
        let dir = write_test_prestate_artifacts("lifecycle", prestate);
        let mut config = test_config();
        config.prestates_url =
            alloy_transport_http::reqwest::Url::from_directory_path(&dir).unwrap();
        let mut proposer = test_proposer_with(config).await;
        let game = Game { absolute_prestate: prestate, ..game_with(0, u32::MAX, 100) };
        proposer.l1_view = Arc::new(RecordingL1View {
            latest_game_index: Some(U256::ZERO),
            lifecycle: GameLifecycle {
                proposal_status: ProposalStatus::Unchallenged,
                deadline: 999,
                parent_index: u32::MAX,
                status: GameStatus::InProgress,
                is_finalized: false,
            },
            ..Default::default()
        });
        {
            let mut state = proposer.state.write().await;
            state.cursor = Cursor::from(U256::ZERO);
            state.games.insert(game.index, game);
        }
        assert!(proposer.prestates.known_prestates().await.is_empty());

        proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();

        assert!(proposer.prestates.known_prestates().await.contains(&prestate));
        assert!(
            proposer.state.read().await.games.get(&U256::ZERO).unwrap().should_attempt_to_resolve
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn sync_games_applies_lifecycle_actions() {
        let prestate = B256::left_padding_from(&[0x55]);
        let retained = Game {
            absolute_prestate: prestate,
            should_attempt_to_resolve: true,
            should_attempt_to_claim_bond: true,
            ..game_with(0, u32::MAX, 100)
        };
        let completed = Game { absolute_prestate: prestate, ..game_with(1, 0, 101) };
        let retained_address = retained.address;
        let completed_address = completed.address;
        let mut proposer = test_proposer().await;
        let proof_engine = Arc::new(RecordingProofEngine::default());
        proposer.proof_engine = proof_engine.clone();
        proposer.l1_view = Arc::new(RecordingL1View {
            latest_game_index: Some(U256::ZERO),
            anchor_game: retained.address,
            lifecycle: GameLifecycle {
                proposal_status: ProposalStatus::Resolved,
                deadline: 321,
                parent_index: u32::MAX,
                status: GameStatus::DefenderWins,
                is_finalized: true,
            },
            bond_state: BondState {
                bond_distribution_mode: BondDistributionMode::Normal,
                credit: U256::ZERO,
                refund_mode_credit: U256::ZERO,
                withdrawal_amount: U256::ZERO,
                withdrawal_timestamp: U256::ZERO,
                delay: U256::ZERO,
            },
            ..Default::default()
        });
        proposer.prestates.insert_for_tests(prestate, PrestatePrograms::stub(1)).await;
        {
            let mut state = proposer.state.write().await;
            state.cursor = Cursor::from(U256::ZERO);
            state.canonical_head_index = Some(retained.index);
            state.games.insert(retained.index, retained);
            state.games.insert(completed.index, completed);
        }

        proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();

        let state = proposer.state.read().await;
        let cached = state.games.get(&U256::ZERO).unwrap();
        assert_eq!(cached.status, GameStatus::DefenderWins);
        assert_eq!(cached.proposal_status, ProposalStatus::Resolved);
        assert_eq!(cached.deadline, 321);
        assert!(!cached.should_attempt_to_resolve);
        assert!(!cached.should_attempt_to_claim_bond);
        assert!(state.games.contains_key(&U256::ONE));
        let cleared = proof_engine.cleared.lock().unwrap().iter().copied().collect::<HashSet<_>>();
        assert_eq!(cleared, HashSet::from([retained_address, completed_address]));
    }

    #[tokio::test]
    async fn challenger_wins_tombstones_cached_subtree_without_evicting_it() {
        let root = game_with(7, u32::MAX, 100);
        let child = game_with(8, 7, 101);
        let sibling = game_with(9, u32::MAX, 102);
        let blocked_addresses = HashSet::from([root.address, child.address]);
        let mut proposer = test_proposer().await;
        let proof_engine = Arc::new(RecordingProofEngine::default());
        proposer.proof_engine = proof_engine.clone();
        {
            let mut state = proposer.state.write().await;
            state.games.insert(root.index, root.clone());
            state.games.insert(child.index, child.clone());
            state.games.insert(sibling.index, sibling.clone());
        }

        proposer
            .apply_game_sync_actions(
                Vec::new(),
                vec![GameSyncAction::Update {
                    index: root.index,
                    lifecycle: GameLifecycle {
                        proposal_status: ProposalStatus::Resolved,
                        deadline: 0,
                        parent_index: u32::MAX,
                        status: GameStatus::ChallengerWins,
                        is_finalized: false,
                    },
                    should_attempt_to_resolve: false,
                    should_attempt_to_claim_bond: false,
                    retention: None,
                }],
            )
            .await;

        let state = proposer.state.read().await;
        assert_eq!(state.games.len(), 3);
        assert_eq!(state.invalid_games, HashSet::from([root.index, child.index]));
        assert!(!state.ancestry_eligible(&child));
        assert!(state.ancestry_eligible(&sibling));
        let cleared = proof_engine.cleared.lock().unwrap().iter().copied().collect::<HashSet<_>>();
        assert_eq!(cleared, blocked_addresses);
    }

    #[tokio::test]
    async fn disallowed_ancestor_sync_clears_proofs_outside_anchor_subtree() {
        let root = game_with(1, u32::MAX, 100);
        let child = game_with(2, 1, 101);
        let anchor = game_with(3, 1, 102);
        let protected = game_with(4, 3, 103);
        let unrelated = game_with(5, u32::MAX, 104);
        let mut proposer = test_proposer().await;
        let engine = Arc::new(RecordingProofEngine::default());
        proposer.proof_engine = engine.clone();
        *proposer.state.write().await = state(
            vec![root.clone(), child.clone(), anchor.clone(), protected.clone(), unrelated],
            Some(anchor),
        );

        for _ in 0..2 {
            *engine.cached.lock().unwrap() = Some(vec![0xaa]);
            engine.cleared.lock().unwrap().clear();
            proposer.apply_game_sync_actions(vec![(root.index, true)], Vec::new()).await;

            assert_eq!(
                engine.cleared.lock().unwrap().iter().copied().collect::<HashSet<_>>(),
                HashSet::from([root.address, child.address])
            );
            assert!(engine.cached.lock().unwrap().is_none());
            let state = proposer.state.read().await;
            assert_eq!(state.games.len(), 5);
            assert!(state.invalid_games.is_empty());
            assert!(!state.ancestry_eligible(&child));
            assert!(state.ancestry_eligible(&protected));
            assert_eq!(state.games[&child.index].status, GameStatus::InProgress);
        }

        proposer.apply_game_sync_actions(vec![(root.index, false)], Vec::new()).await;
        assert!(proposer.state.read().await.ancestry_eligible(&child));
    }

    #[tokio::test]
    async fn sync_clears_descendant_proofs_after_latest_ancestor_disallowance() {
        let root = game_with(1, u32::MAX, 100);
        let child = game_with(2, 1, 101);
        let sibling = game_with(3, 1, 102);
        let unrelated = game_with(4, u32::MAX, 103);
        let mut proposer = test_proposer().await;
        let engine = Arc::new(RecordingProofEngine {
            cached: StdMutex::new(Some(vec![0xaa])),
            ..Default::default()
        });
        proposer.proof_engine = engine.clone();
        proposer.l1_view = Arc::new(RecordingL1View {
            proof_standing: GameStanding { blacklisted: true, retired: false },
            ..Default::default()
        });
        *proposer.state.write().await =
            state(vec![root.clone(), child.clone(), sibling.clone(), unrelated], None);

        assert_eq!(
            proposer.latest_ancestry_eligibility(root.index, root.address, false).await.unwrap(),
            ActionEligibility::Ineligible
        );
        proposer.apply_game_sync_actions(Vec::new(), Vec::new()).await;
        assert_eq!(
            engine.cleared.lock().unwrap().iter().copied().collect::<HashSet<_>>(),
            HashSet::from([root.address, child.address, sibling.address])
        );
        assert!(engine.cached.lock().unwrap().is_none());
        let state = proposer.state.read().await;
        assert_eq!(state.games.len(), 4);
        assert!(state.invalid_games.is_empty());
        assert_eq!(state.games[&child.index].status, GameStatus::InProgress);
    }

    mod game_sync_classification {
        use super::*;

        fn lifecycle(status: GameStatus) -> GameLifecycle {
            GameLifecycle {
                proposal_status: ProposalStatus::Unchallenged,
                deadline: 100,
                parent_index: u32::MAX,
                status,
                is_finalized: false,
            }
        }

        fn bond(credit: U256) -> BondState {
            BondState {
                bond_distribution_mode: BondDistributionMode::Normal,
                credit,
                refund_mode_credit: U256::ZERO,
                withdrawal_amount: U256::ZERO,
                withdrawal_timestamp: U256::ZERO,
                delay: U256::ZERO,
            }
        }

        fn in_progress(
            proposal_status: ProposalStatus,
            parent_status: GameStatus,
            owned_provable: bool,
            proposer_created: bool,
        ) -> GameSyncFacts {
            GameSyncFacts::InProgress {
                index: U256::from(7),
                lifecycle: GameLifecycle { proposal_status, ..lifecycle(GameStatus::InProgress) },
                parent_status,
                owned_provable,
                proposer_created,
            }
        }

        fn resolved(
            lifecycle: GameLifecycle,
            bond: BondState,
            canonical_head_index: Option<U256>,
        ) -> GameSyncFacts {
            GameSyncFacts::Resolved {
                index: U256::from(7),
                game_address: Address::left_padding_from(&[0x77]),
                lifecycle,
                bond,
                canonical_head_index,
                owned: true,
            }
        }

        fn foreign(mut facts: GameSyncFacts) -> GameSyncFacts {
            if let GameSyncFacts::Resolved { owned, .. } = &mut facts {
                *owned = false;
            }
            facts
        }

        #[test]
        fn classifies_in_progress_resolution() {
            let waiting =
                in_progress(ProposalStatus::Unchallenged, GameStatus::DefenderWins, true, false);
            assert!(matches!(
                classify_game_sync(waiting, 100, Address::ZERO, false).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: false, .. }
            ));
            assert!(matches!(
                classify_game_sync(waiting, 101, Address::ZERO, false).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: true, .. }
            ));

            let proven = in_progress(
                ProposalStatus::ChallengedAndValidProofProvided,
                GameStatus::DefenderWins,
                true,
                false,
            );
            assert!(matches!(
                classify_game_sync(proven, 0, Address::ZERO, false).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: true, .. }
            ));

            let refundable =
                in_progress(ProposalStatus::Challenged, GameStatus::ChallengerWins, false, true);
            assert!(matches!(
                classify_game_sync(refundable, 0, Address::ZERO, true).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: true, .. }
            ));

            // Owned games this proposer created are resolved once they lose too.
            let lost =
                in_progress(ProposalStatus::Challenged, GameStatus::DefenderWins, true, true);
            assert!(matches!(
                classify_game_sync(lost, 101, Address::ZERO, false).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: true, .. }
            ));
            // A listed non-signer creator's lost game is not resolved by us.
            let listed_lost =
                in_progress(ProposalStatus::Challenged, GameStatus::DefenderWins, true, false);
            assert!(matches!(
                classify_game_sync(listed_lost, 101, Address::ZERO, false).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: false, .. }
            ));
            // A foreign winner is not resolved by us.
            let foreign_winner =
                in_progress(ProposalStatus::Unchallenged, GameStatus::DefenderWins, false, false);
            assert!(matches!(
                classify_game_sync(foreign_winner, 101, Address::ZERO, false).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: false, .. }
            ));
            let unowned_allowed =
                in_progress(ProposalStatus::Challenged, GameStatus::ChallengerWins, false, true);
            assert!(matches!(
                classify_game_sync(unowned_allowed, 0, Address::ZERO, false).unwrap(),
                GameSyncAction::Update { should_attempt_to_resolve: false, .. }
            ));
        }

        #[test]
        fn classifies_resolved_claims_and_retention() {
            let index = U256::from(7);
            let address = Address::left_padding_from(&[0x77]);
            let finalized =
                GameLifecycle { is_finalized: true, ..lifecycle(GameStatus::DefenderWins) };
            let done = bond(U256::ZERO);

            assert!(matches!(
                classify_game_sync(resolved(finalized, done, Some(index)), 100, address, false,)
                    .unwrap(),
                GameSyncAction::Update { retention: Some(GameSyncRetention::CanonicalHead), .. }
            ));
            assert!(matches!(
                classify_game_sync(resolved(finalized, done, None), 100, address, false,).unwrap(),
                GameSyncAction::Update { retention: Some(GameSyncRetention::Anchor), .. }
            ));
            // A foreign registered anchor is kept as the trust boundary.
            assert!(matches!(
                classify_game_sync(foreign(resolved(finalized, done, None)), 100, address, false)
                    .unwrap(),
                GameSyncAction::Update { retention: Some(GameSyncRetention::Anchor), .. }
            ));
            assert_eq!(
                classify_game_sync(resolved(finalized, done, None), 100, Address::ZERO, false,)
                    .unwrap(),
                GameSyncAction::Remove { index, lifecycle: finalized, keep_ahead_of_anchor: true }
            );

            let unlock = bond(U256::ONE);
            assert!(matches!(
                classify_game_sync(resolved(finalized, unlock, None), 100, Address::ZERO, false,)
                    .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, .. }
            ));

            let refund = BondState {
                bond_distribution_mode: BondDistributionMode::Undecided,
                refund_mode_credit: U256::from(2),
                ..done
            };
            assert!(matches!(
                classify_game_sync(resolved(finalized, refund, None), 100, Address::ZERO, true,)
                    .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, .. }
            ));

            // An open game owing this proposer nothing is closed when its creator is owned or
            // it is the anchor, then evicted; a foreign record is removed without a close.
            let open =
                BondState { bond_distribution_mode: BondDistributionMode::Undecided, ..done };
            assert!(matches!(
                classify_game_sync(resolved(finalized, open, None), 100, Address::ZERO, false)
                    .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, retention: None, .. }
            ));
            assert!(matches!(
                classify_game_sync(foreign(resolved(finalized, open, None)), 100, address, false)
                    .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, retention: None, .. }
            ));
            assert_eq!(
                classify_game_sync(
                    foreign(resolved(finalized, open, None)),
                    100,
                    Address::ZERO,
                    false
                )
                .unwrap(),
                GameSyncAction::Remove { index, lifecycle: finalized, keep_ahead_of_anchor: true }
            );
            // Credit owed to the signer on a foreign game is still claimed.
            assert!(matches!(
                classify_game_sync(
                    foreign(resolved(finalized, unlock, None)),
                    100,
                    Address::ZERO,
                    false
                )
                .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, .. }
            ));
            let unfinalized = lifecycle(GameStatus::DefenderWins);
            assert!(matches!(
                classify_game_sync(resolved(unfinalized, open, None), 100, Address::ZERO, false)
                    .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: false, retention: None, .. }
            ));
        }

        #[test]
        fn preserves_bond_conversion_boundaries() {
            let bond = BondState {
                withdrawal_amount: U256::ONE,
                withdrawal_timestamp: U256::MAX,
                ..bond(U256::ZERO)
            };
            assert!(matches!(
                classify_game_sync(
                    resolved(lifecycle(GameStatus::DefenderWins), bond, None),
                    u64::MAX,
                    Address::ZERO,
                    false,
                )
                .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, .. }
            ));

            let error = classify_game_sync(
                resolved(
                    lifecycle(GameStatus::DefenderWins),
                    BondState { delay: U256::from(u64::MAX) + U256::ONE, ..bond },
                    None,
                ),
                u64::MAX,
                Address::ZERO,
                false,
            )
            .unwrap_err();
            assert!(error.to_string().contains("DelayedWETH delay exceeds u64"));
        }

        #[test]
        fn challenger_wins_is_tracked_until_closed_and_claimed() {
            let lifecycle =
                GameLifecycle { is_finalized: true, ..lifecycle(GameStatus::ChallengerWins) };
            let index = U256::from(7);
            let open = BondState {
                bond_distribution_mode: BondDistributionMode::Undecided,
                ..bond(U256::ZERO)
            };
            assert!(matches!(
                classify_game_sync(resolved(lifecycle, open, None), 100, Address::ZERO, false)
                    .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, .. }
            ));

            let refund_bond = BondState { refund_mode_credit: U256::from(2), ..open };
            assert!(matches!(
                classify_game_sync(
                    resolved(lifecycle, refund_bond, None),
                    100,
                    Address::ZERO,
                    true
                )
                .unwrap(),
                GameSyncAction::Update { should_attempt_to_claim_bond: true, .. }
            ));

            assert_eq!(
                classify_game_sync(
                    resolved(lifecycle, bond(U256::ZERO), None),
                    100,
                    Address::ZERO,
                    false,
                )
                .unwrap(),
                GameSyncAction::Remove { index, lifecycle, keep_ahead_of_anchor: true }
            );
            // A foreign loser can never become the anchor: only a cached child keeps it.
            assert_eq!(
                classify_game_sync(
                    foreign(resolved(lifecycle, open, None)),
                    100,
                    Address::ZERO,
                    false
                )
                .unwrap(),
                GameSyncAction::Remove { index, lifecycle, keep_ahead_of_anchor: false }
            );
        }

        /// A foreign winner stays cached while ahead of the anchor, since it may become the
        /// anchor; one in refund mode never can.
        #[test]
        fn foreign_winner_is_kept_ahead_of_the_anchor_unless_refunded() {
            let lifecycle =
                GameLifecycle { is_finalized: true, ..lifecycle(GameStatus::DefenderWins) };
            let index = U256::from(7);
            for (bond_distribution_mode, keep_ahead_of_anchor) in
                [(BondDistributionMode::Normal, true), (BondDistributionMode::Refund, false)]
            {
                let done = BondState { bond_distribution_mode, ..bond(U256::ZERO) };
                assert_eq!(
                    classify_game_sync(
                        foreign(resolved(lifecycle, done, None)),
                        100,
                        Address::ZERO,
                        false
                    )
                    .unwrap(),
                    GameSyncAction::Remove { index, lifecycle, keep_ahead_of_anchor }
                );
            }
        }
    }

    mod pending_revalidation_transitions {
        use super::*;

        fn pending_view(prestate: B256) -> RecordingL1View {
            RecordingL1View {
                factory_game: FactoryGame {
                    address: Address::left_padding_from(&[0x44]),
                    game_type: ZK_GAME_TYPE,
                },
                game_claim: GameClaim {
                    status: ProposalStatus::Unchallenged as u8,
                    deadline: 0,
                    parent_index: u32::MAX,
                },
                game_identity: GameIdentity {
                    sequence_number: U256::from(100),
                    creator: TEST_SIGNER,
                    ..Default::default()
                },
                game_validity: GameValidity {
                    root_claim: B256::ZERO,
                    was_respected: true,
                    status: GameStatus::InProgress,
                    absolute_prestate: prestate,
                },
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn loads_pending_prestate_before_eviction_check() {
            let prestate = B256::left_padding_from(&[0x11]);
            let dir = write_test_prestate_artifacts("pending-owned", prestate);
            let mut config = test_config();
            config.prestates_url =
                alloy_transport_http::reqwest::Url::from_directory_path(&dir).unwrap();
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(U256::ZERO),
                ..pending_view(prestate)
            });
            let mut proposer = test_proposer_with(config).await;
            proposer.l1_view = view;
            proposer.superroot_source = Arc::new(UnavailableSuperRootSource);
            let mut anchor = game_with(9, u32::MAX, 100);
            anchor.deadline = MAX_GAME_DEADLINE_LAG + 10;
            {
                let mut state = proposer.state.write().await;
                state.cursor = Cursor::from(U256::ZERO);
                state.anchor_game = Some(anchor);
            }
            proposer.state.write().await.pending_games.insert(
                U256::ZERO,
                CompactGameSummary {
                    factory_index: U256::ZERO,
                    address: Address::left_padding_from(&[0x44]),
                    parent_index: u32::MAX,
                    sequence_number: 100,
                },
            );
            assert!(proposer.prestates.known_prestates().await.is_empty());

            proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();

            assert!(proposer.state.read().await.pending_games.contains_key(&U256::ZERO));
            assert!(proposer.prestates.known_prestates().await.contains(&prestate));
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[tokio::test]
        async fn newly_discovered_pending_game_is_not_revalidated_same_cycle() {
            let prestate = B256::left_padding_from(&[0x33]);
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(U256::ZERO),
                ..pending_view(prestate)
            });
            let mut proposer = test_proposer().await;
            proposer.l1_view = view.clone();
            proposer.superroot_source = Arc::new(UnavailableSuperRootSource);

            proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();

            assert!(proposer.state.read().await.pending_games.contains_key(&U256::ZERO));
            assert_eq!(view.calls().into_iter().filter(|call| *call == "factory_game").count(), 1);
        }

        #[tokio::test]
        async fn tombstoned_pending_parent_blocks_cached_descendant() {
            let prestate = B256::left_padding_from(&[0x44]);
            let mut proposer = test_proposer().await;
            let view = pending_view(prestate);
            let revalidated_parent_address = view.factory_game.address;
            proposer.l1_view = Arc::new(view);
            proposer.superroot_source = Arc::new(UnavailableSuperRootSource);
            let proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.proof_engine = proof_engine.clone();
            let parent = game_with(0, u32::MAX, 100);
            let cached_descendant =
                Game { should_attempt_to_claim_bond: true, ..game_with(1, 0, 200) };
            {
                let mut state = proposer.state.write().await;
                state.cursor = Cursor::from(cached_descendant.index);
                state.games.insert(cached_descendant.index, cached_descendant.clone());
                state.pending_games.insert(parent.index, CompactGameSummary::from(&parent));
            }

            proposer
                .revalidate_pending_games(
                    &[],
                    Some(MAX_GAME_DEADLINE_LAG + 1),
                    Address::ZERO,
                    BlockId::number(1),
                )
                .await
                .unwrap();

            let state = proposer.state.read().await;
            assert!(!state.pending_games.contains_key(&parent.index));
            assert!(state.invalid_games.contains(&parent.index));
            assert!(state.invalid_games.contains(&cached_descendant.index));
            let cached_game = state.games.get(&cached_descendant.index).unwrap();
            assert!(cached_game.should_attempt_to_claim_bond);
            assert!(!state.ancestry_eligible(cached_game));
            let cleared =
                proof_engine.cleared.lock().unwrap().iter().copied().collect::<HashSet<_>>();
            assert_eq!(
                cleared,
                HashSet::from([
                    parent.address,
                    revalidated_parent_address,
                    cached_descendant.address
                ])
            );
        }

        #[tokio::test]
        async fn tombstoned_pending_anchor_ancestor_retains_claimable_lifecycle() {
            let prestate = B256::left_padding_from(&[0x55]);
            let owned_prestate = B256::left_padding_from(&[0x56]);
            let mut proposer = test_proposer().await;
            let mut view = pending_view(prestate);
            view.claim_preflight = Some((
                U256::from(1),
                WithdrawalState { amount: U256::ZERO, timestamp: U256::ZERO },
            ));
            let revalidated_parent_address = view.factory_game.address;
            proposer.l1_view = Arc::new(view);
            proposer.superroot_source = Arc::new(UnavailableSuperRootSource);
            let proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.proof_engine = proof_engine.clone();
            let actions = Arc::new(RecordingActionExecutor::default());
            proposer.action_executor = actions.clone();
            let parent = game_with(0, u32::MAX, 100);
            let middle = Game {
                absolute_prestate: owned_prestate,
                should_attempt_to_claim_bond: true,
                ..game_with(1, 0, 200)
            };
            let anchor = game_with(2, 1, 300);
            proposer.prestates.insert_for_tests(owned_prestate, PrestatePrograms::stub(1)).await;
            {
                let mut state = proposer.state.write().await;
                state.games.insert(middle.index, middle.clone());
                state.games.insert(anchor.index, anchor.clone());
                state.anchor_game = Some(anchor.clone());
                state.pending_games.insert(parent.index, CompactGameSummary::from(&parent));
            }

            proposer
                .revalidate_pending_games(
                    &[],
                    Some(MAX_GAME_DEADLINE_LAG + 1),
                    anchor.address,
                    BlockId::number(1),
                )
                .await
                .unwrap();

            let state = proposer.state.read().await;
            let cached_middle = state.games.get(&middle.index).unwrap();
            assert!(cached_middle.should_attempt_to_claim_bond);
            assert!(!state.ancestry_eligible(cached_middle));
            assert!(state.invalid_games.contains(&parent.index));
            assert!(state.invalid_games.contains(&middle.index));
            assert!(!state.invalid_games.contains(&anchor.index));
            assert_eq!(state.anchor_game.as_ref().map(|game| game.index), Some(anchor.index));
            drop(state);
            let cleared =
                proof_engine.cleared.lock().unwrap().iter().copied().collect::<HashSet<_>>();
            assert_eq!(
                cleared,
                HashSet::from([parent.address, revalidated_parent_address, middle.address])
            );

            proposer.claim_bonds().await.unwrap();
            assert_eq!(
                *actions.calls.lock(),
                vec![ActionCall::ClaimCredit {
                    game: middle.address,
                    recipient: proposer.proposer_address,
                }]
            );
        }

        #[tokio::test]
        async fn anchor_promotion_clears_only_inherited_tombstones() {
            let prestate = B256::left_padding_from(&[0x57]);
            let mut proposer = test_proposer().await;
            proposer.l1_view = Arc::new(pending_view(prestate));
            proposer.superroot_source = Arc::new(UnavailableSuperRootSource);
            let root = game_with(0, u32::MAX, 100);
            let promoted = game_with(1, 0, 200);
            let trusted_child = game_with(2, 1, 300);
            let independently_invalid = game_with(3, 1, 300);
            let blocked_sibling = game_with(4, 0, 250);
            let independently_blocked_child = game_with(5, 3, 400);
            {
                let mut state = proposer.state.write().await;
                for game in [
                    promoted.clone(),
                    trusted_child.clone(),
                    blocked_sibling.clone(),
                    independently_blocked_child.clone(),
                ] {
                    state.games.insert(game.index, game);
                }
                state.pending_games.insert(root.index, CompactGameSummary::from(&root));
                state.pending_games.insert(
                    independently_invalid.index,
                    CompactGameSummary::from(&independently_invalid),
                );
            }

            proposer
                .revalidate_pending_games(
                    &[],
                    Some(MAX_GAME_DEADLINE_LAG + 1),
                    Address::ZERO,
                    BlockId::number(1),
                )
                .await
                .unwrap();

            proposer.sync_anchor_game(promoted.address).await;

            let state = proposer.state.read().await;
            assert!(state.ancestry_eligible(&trusted_child));
            assert!(!state.invalid_games.contains(&promoted.index));
            assert!(!state.invalid_games.contains(&trusted_child.index));
            assert!(state.invalid_games.contains(&independently_invalid.index));
            assert!(state.invalid_games.contains(&independently_blocked_child.index));
            assert!(!state.ancestry_eligible(&independently_blocked_child));
            assert!(state.invalid_games.contains(&blocked_sibling.index));
        }

        #[tokio::test]
        async fn foreign_descendant_after_tombstone_is_removed_without_closing() {
            let foreign_prestate = B256::left_padding_from(&[0x64]);
            let foreign = Game {
                absolute_prestate: foreign_prestate,
                creator: Address::repeat_byte(0xbb),
                ..game_with(1, 0, 200)
            };
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(foreign.index),
                lifecycle: GameLifecycle {
                    proposal_status: ProposalStatus::Resolved,
                    deadline: 0,
                    parent_index: 0,
                    status: GameStatus::ChallengerWins,
                    is_finalized: true,
                },
                bond_state: BondState {
                    bond_distribution_mode: BondDistributionMode::Undecided,
                    credit: U256::ZERO,
                    refund_mode_credit: U256::ZERO,
                    withdrawal_amount: U256::ZERO,
                    withdrawal_timestamp: U256::ZERO,
                    delay: U256::ZERO,
                },
                ..Default::default()
            });
            let mut proposer = test_proposer().await;
            proposer.l1_view = view.clone();
            {
                let mut state = proposer.state.write().await;
                state.cursor = Cursor::from(foreign.index);
                state.invalid_games.insert(U256::ZERO);
                state.games.insert(foreign.index, foreign.clone());
            }

            proposer.sync_games(BlockId::number(1), 1_000).await.unwrap();

            let state = proposer.state.read().await;
            assert!(!state.games.contains_key(&foreign.index));
            assert!(state.invalid_games.contains(&foreign.index));
            assert_eq!(
                *view.lifecycle_targets.lock().unwrap(),
                vec![(foreign.address, foreign.anchor_state_registry, BlockId::number(1))]
            );
            assert!(view.calls().contains(&"bond_state"));
            assert!(!view.calls().contains(&"parent_game_status"));
            assert!(!view.calls().contains(&"game_standing"));
        }

        #[tokio::test]
        async fn unsupported_anchor_preserves_cache_across_syncs() {
            let anchor_address = Address::left_padding_from(&[0x66]);
            let mut proposer = test_proposer().await;
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(U256::ZERO),
                anchor_game: anchor_address,
                factory_game: FactoryGame { address: anchor_address, game_type: ZK_GAME_TYPE + 1 },
                ..Default::default()
            });
            proposer.l1_view = view.clone();

            let outcome = proposer.sync_state().await.unwrap();
            assert_eq!(outcome.ancestry_decision, AncestryDecision::UnsupportedAnchor);
            assert_eq!(outcome.disposition, SyncDisposition::Advanced);
            let state = proposer.state.read().await;
            assert!(state.anchor_game.is_none());
            drop(state);
            assert_eq!(view.calls().into_iter().filter(|call| *call == "factory_game").count(), 1);

            let unchanged = proposer.sync_state().await.unwrap();
            assert_eq!(unchanged.disposition, SyncDisposition::UnchangedConfirmedHead);
            assert_eq!(unchanged.ancestry_decision, AncestryDecision::UnsupportedAnchor);
            assert_eq!(view.calls().into_iter().filter(|call| *call == "game_type").count(), 1);
        }

        #[tokio::test]
        async fn supported_anchor_missing_after_rescan_checks_its_type_once() {
            let anchor_address = Address::left_padding_from(&[0x77]);
            let mut proposer = test_proposer().await;
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(U256::ZERO),
                anchor_game: anchor_address,
                factory_game: FactoryGame { address: anchor_address, game_type: ZK_GAME_TYPE },
                game_identity: GameIdentity { sequence_number: U256::MAX, ..Default::default() },
                ..Default::default()
            });
            proposer.l1_view = view.clone();
            let guarded_address = Address::left_padding_from(&[0x88]);
            *proposer.creation_guard.lock().await = guard_at(guarded_address, 123);

            assert!(
                proposer
                    .sync_state()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("registered anchor remained unavailable")
            );
            assert_eq!(view.calls().into_iter().filter(|call| *call == "game_type").count(), 1);
            let guard = proposer.creation_guard.lock().await.clone();
            assert_eq!(
                guard.map(|guard| (guard.address, guard.sequence_number)),
                Some((guarded_address, 123))
            );
        }

        #[tokio::test]
        async fn missing_registered_anchor_is_recovered_by_rescan() {
            let prestate = B256::left_padding_from(&[0x77]);
            let game = Game {
                address: Address::left_padding_from(&[0x77]),
                ..game_with(0, u32::MAX, 100)
            };
            let mut proposer = test_proposer().await;
            proposer.superroot_source = Arc::new(UnavailableSuperRootSource);
            let view = Arc::new(RecordingL1View {
                latest_game_index: Some(game.index),
                anchor_game: game.address,
                factory_game: FactoryGame { address: game.address, game_type: ZK_GAME_TYPE },
                game_identity: GameIdentity {
                    sequence_number: U256::from(game.l2_sequence_number),
                    ..Default::default()
                },
                game_validity: GameValidity {
                    root_claim: B256::ZERO,
                    was_respected: true,
                    status: GameStatus::InProgress,
                    absolute_prestate: prestate,
                },
                ..Default::default()
            });
            proposer.l1_view = view.clone();
            {
                let mut state = proposer.state.write().await;
                state.cursor = Cursor::from(game.index);
            }

            assert_eq!(proposer.sync_state().await.unwrap().disposition, SyncDisposition::Advanced);
            let state = proposer.state.read().await;
            assert_eq!(state.anchor_game.as_ref().map(|game| game.address), Some(game.address));
            assert_eq!(state.canonical_head_index, Some(game.index));
            drop(state);
            assert_eq!(view.calls().into_iter().filter(|call| *call == "factory_game").count(), 1);
        }
    }

    #[tokio::test]
    async fn discovery_stops_after_each_terminal_classification_boundary() {
        let game_address = Address::left_padding_from(&[0x44]);
        let unsupported = Arc::new(RecordingL1View {
            factory_game: FactoryGame { address: game_address, game_type: ZK_GAME_TYPE + 1 },
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = unsupported.clone();
        assert!(matches!(
            proposer.fetch_game(U256::ZERO, Address::ZERO, BlockId::number(1)).await.unwrap(),
            GameFetchResult::UnsupportedType { game_address: address } if address == game_address
        ));
        assert_eq!(unsupported.calls(), vec!["factory_game"]);

        let sequence_overflow = Arc::new(RecordingL1View {
            factory_game: FactoryGame { address: game_address, game_type: ZK_GAME_TYPE },
            game_identity: GameIdentity { sequence_number: U256::MAX, ..Default::default() },
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = sequence_overflow.clone();
        assert!(matches!(
            proposer.fetch_game(U256::ZERO, Address::ZERO, BlockId::number(1)).await.unwrap(),
            GameFetchResult::InvalidGame { .. }
        ));
        assert_eq!(
            sequence_overflow.block_calls(),
            vec![
                ("factory_game", BlockId::number(1)),
                ("game_claim", BlockId::number(1)),
                ("game_identity", BlockId::number(1)),
            ]
        );
    }

    #[tokio::test]
    async fn discovery_defers_game_when_super_root_rpc_is_unavailable() {
        let prestate = B256::left_padding_from(&[0x77]);
        let view = Arc::new(RecordingL1View {
            factory_game: FactoryGame {
                address: Address::left_padding_from(&[0x44]),
                game_type: ZK_GAME_TYPE,
            },
            game_identity: GameIdentity {
                sequence_number: U256::from(100),
                creator: Address::repeat_byte(0x5a),
                ..Default::default()
            },
            game_validity: GameValidity {
                root_claim: B256::ZERO,
                was_respected: true,
                status: GameStatus::InProgress,
                absolute_prestate: prestate,
            },
            ..Default::default()
        });
        let config =
            ProposerConfig { owned_creators: vec![Address::repeat_byte(0x5a)], ..test_config() };
        let mut proposer = test_proposer_with(config).await;
        proposer.l1_view = view.clone();
        proposer.superroot_source = Arc::new(UnavailableSuperRootSource);

        assert!(matches!(
            proposer.fetch_game(U256::ZERO, Address::ZERO, BlockId::number(1)).await.unwrap(),
            GameFetchResult::Pending { index, deadline: 2_000, prestate: observed, .. }
                if index == U256::ZERO && observed == prestate
        ));
        assert_eq!(
            view.block_calls(),
            vec![
                ("factory_game", BlockId::number(1)),
                ("game_claim", BlockId::number(1)),
                ("game_identity", BlockId::number(1)),
                ("game_validity", BlockId::number(1)),
            ]
        );
    }

    #[tokio::test]
    async fn discovery_classifies_super_root_at_timestamp_results() {
        enum Expected {
            Pending,
            Invalid,
            LifecycleOnly,
            Valid,
        }

        let canonical = B256::repeat_byte(0x11);
        // The game's L1 head is block 11.
        let cases = [
            (100, absent_super_root_at_timestamp(99), canonical, false, Expected::Pending),
            (
                super::MAX_FUTURE_GAME_TIMESTAMP_LAG + 101,
                absent_super_root_at_timestamp(100),
                canonical,
                false,
                Expected::Invalid,
            ),
            (
                100,
                super_root_at_timestamp(100, canonical, 12, 11),
                canonical,
                false,
                Expected::Valid,
            ),
            (
                100,
                super_root_at_timestamp(100, canonical, 12, 11),
                B256::repeat_byte(0x22),
                false,
                Expected::Invalid,
            ),
            (
                100,
                super_root_at_timestamp(100, canonical, 12, 11),
                B256::repeat_byte(0x22),
                true,
                Expected::LifecycleOnly,
            ),
            (
                100,
                super_root_at_timestamp(100, canonical, 11, 11),
                B256::repeat_byte(0x22),
                false,
                Expected::Pending,
            ),
            (
                100,
                super_root_at_timestamp(100, canonical, 11, 11),
                B256::repeat_byte(0x22),
                true,
                Expected::Pending,
            ),
            // Canonical root, but a trusted response needs L1 block 12, past the game's L1 head.
            (
                100,
                super_root_at_timestamp(100, canonical, 13, 12),
                canonical,
                false,
                Expected::Invalid,
            ),
            (
                100,
                super_root_at_timestamp(100, canonical, 13, 12),
                canonical,
                true,
                Expected::LifecycleOnly,
            ),
            // The same requirement from an untrusted response (current_l1 == required_l1) defers.
            (
                100,
                super_root_at_timestamp(100, canonical, 12, 12),
                canonical,
                false,
                Expected::Pending,
            ),
        ];

        let listed = Address::repeat_byte(0x5a);
        let foreign = Address::repeat_byte(0xbb);
        for (sequence_number, super_root_at, claim, own_game, expected) in cases {
            let game_address = Address::repeat_byte(0x44);
            let config = ProposerConfig { owned_creators: vec![listed], ..test_config() };
            let mut proposer = test_proposer_with(config).await;
            // Rows that are not the signer's own game use a listed creator: validated, but not
            // retained through the signer-only lifecycle paths.
            let creator = if own_game { proposer.proposer_address } else { listed };
            let view = Arc::new(RecordingL1View {
                factory_game: FactoryGame { address: game_address, game_type: ZK_GAME_TYPE },
                game_identity: GameIdentity {
                    sequence_number: U256::from(sequence_number),
                    creator,
                    ..Default::default()
                },
                game_validity: GameValidity {
                    root_claim: claim,
                    was_respected: true,
                    status: GameStatus::InProgress,
                    absolute_prestate: B256::ZERO,
                },
                game_l1_head_number: 11,
                ..Default::default()
            });
            proposer.l1_view = view;
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon { safe_timestamp: 100, finalized_timestamp: 100 },
                roots: vec![(sequence_number, super_root_at)],
            });

            let result =
                proposer.fetch_game(U256::ZERO, Address::ZERO, BlockId::number(1)).await.unwrap();
            assert!(match expected {
                Expected::Pending => matches!(result, GameFetchResult::Pending { .. }),
                Expected::Invalid => matches!(result, GameFetchResult::InvalidGame { .. }),
                Expected::LifecycleOnly => matches!(
                    result,
                    GameFetchResult::LifecycleOnly { game_address: observed, .. }
                        if observed == game_address
                ),
                Expected::Valid => matches!(
                    result,
                    GameFetchResult::ValidGame { game_address: observed, .. }
                        if observed == game_address
                ),
            });
        }

        // A foreign creator's game is cached as a record without consulting the supernode.
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            factory_game: FactoryGame {
                address: Address::repeat_byte(0x44),
                game_type: ZK_GAME_TYPE,
            },
            game_identity: GameIdentity {
                sequence_number: U256::from(super::MAX_FUTURE_GAME_TIMESTAMP_LAG + 101),
                creator: foreign,
                ..Default::default()
            },
            game_validity: GameValidity {
                root_claim: B256::repeat_byte(0x22),
                was_respected: false,
                status: GameStatus::ChallengerWins,
                absolute_prestate: B256::ZERO,
            },
            ..Default::default()
        });
        proposer.superroot_source = Arc::new(UnavailableSuperRootSource);
        assert!(matches!(
            proposer.fetch_game(U256::ZERO, Address::ZERO, BlockId::number(1)).await.unwrap(),
            GameFetchResult::ValidGame { game_address, deadline: 2_000 }
                if game_address == Address::repeat_byte(0x44)
        ));
        let state = proposer.state.read().await;
        assert!(state.games.contains_key(&U256::ZERO));
        assert!(state.pending_games.is_empty());
    }

    #[tokio::test]
    async fn anchor_validation_uses_one_l1_snapshot() {
        let pinned = canonical_super_root_at_timestamp(100);
        let latest = canonical_super_root_at_timestamp(200);
        let head = L1BlockRef { hash: B256::repeat_byte(0x11), number: 1, timestamp: 1_000 };
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            latest_head: Some(head),
            registered_args: ZKGameArgs {
                anchor_state_registry: Address::repeat_byte(0xbb),
                ..RecordingL1View::default().registered_args
            },
            anchor_root: AnchorRoot {
                root: latest.root.as_ref().unwrap().super_root,
                sequence_number: U256::from(200),
            },
            anchor_snapshot: Some((
                head.hash,
                Address::repeat_byte(0xaa),
                AnchorRoot {
                    root: pinned.root.as_ref().unwrap().super_root,
                    sequence_number: U256::from(100),
                },
            )),
            ..Default::default()
        });
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 200, finalized_timestamp: 200 },
            roots: vec![(100, pinned), (200, latest)],
        });

        proposer.validate_and_init().await.unwrap();

        assert_eq!(proposer.state.read().await.canonical_head_sequence_number, Some(100));
    }

    #[tokio::test]
    async fn creation_pauses_when_registered_verifier_rejects_this_sdk() {
        let prestate = B256::left_padding_from(&[0x11]);
        let registered_adapter = Address::repeat_byte(0x71);
        let registered_args = ZKGameArgs {
            absolute_prestate: prestate,
            verifier: registered_adapter,
            ..RecordingL1View::default().registered_args
        };
        let programs = PrestatePrograms::stub(1);

        // Network mode: a foreign VERIFIER_HASH on the registered adapter pauses creation
        // before the prestate gate runs (key setup is never kicked). Real proving keys need
        // a real ELF, so the latch is the observable that separates the two rejections.
        let config = ProposerConfig { proof_provider: ProofProviderKind::Network, ..test_config() };
        let mut proposer = test_proposer_with(config.clone()).await;
        proposer.prestates.insert_for_tests(prestate, programs.clone()).await;
        let view = Arc::new(RecordingL1View {
            verifier_hash: B256::repeat_byte(0xaa),
            registered_args: registered_args.clone(),
            ..Default::default()
        });
        proposer.l1_view = view.clone();
        assert!(!proposer.registered_args_usable_for_creation().await.unwrap());
        assert_eq!(*view.verifier_targets.lock().unwrap(), vec![registered_adapter]);
        assert!(!proposer.prestates.setup_kicked_for_tests(prestate).await);

        // Network mode with the matching hash reaches the prestate gate.
        let mut proposer = test_proposer_with(config).await;
        proposer.prestates.insert_for_tests(prestate, programs.clone()).await;
        proposer.l1_view = Arc::new(RecordingL1View {
            registered_args: registered_args.clone(),
            ..Default::default()
        });
        assert!(!proposer.registered_args_usable_for_creation().await.unwrap());
        assert!(proposer.prestates.setup_kicked_for_tests(prestate).await);

        // Mock mode: the hash is read but never compared.
        let mut proposer = test_proposer().await;
        proposer.prestates.insert_for_tests(prestate, programs).await;
        let view = Arc::new(RecordingL1View {
            verifier_hash: B256::repeat_byte(0xaa),
            registered_args,
            ..Default::default()
        });
        proposer.l1_view = view.clone();
        assert!(proposer.registered_args_usable_for_creation().await.unwrap());
        assert_eq!(*view.verifier_targets.lock().unwrap(), vec![registered_adapter]);
    }

    /// Planning and dispatch are separate tasks; a registration rotated in between must not
    /// bond a game this SDK cannot defend.
    #[tokio::test]
    async fn creation_dispatch_rechecks_the_registration() {
        let root = B256::repeat_byte(0x11);
        let config = ProposerConfig { proof_provider: ProofProviderKind::Network, ..test_config() };
        let mut proposer = test_proposer_with(config).await;
        // The registered prestate is loaded, so only the verifier can stop dispatch.
        proposer.prestates.insert_for_tests(B256::ZERO, PrestatePrograms::stub(1)).await;
        let view = Arc::new(RecordingL1View {
            verifier_hash: B256::repeat_byte(0xaa),
            ..Default::default()
        });
        proposer.l1_view = view.clone();
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 100, finalized_timestamp: 100 },
            roots: vec![(100, super_root_at_timestamp(100, root, 12, 11))],
        });
        let actions = Arc::new(RecordingActionExecutor::default());
        proposer.action_executor = actions.clone();

        proposer.handle_game_creation(100, u32::MAX).await.unwrap();

        assert!(actions.calls.lock().is_empty());
        assert!(proposer.in_flight_creation.lock().await.is_none());
        assert_eq!(*view.verifier_targets.lock().unwrap(), vec![Address::ZERO]);
        assert!(!proposer.prestates.setup_kicked_for_tests(B256::ZERO).await);
    }

    #[tokio::test]
    async fn prove_game_gives_up_before_proving_when_game_verifier_rejects_this_sdk() {
        let game_adapter = Address::repeat_byte(0x72);
        let game = game_with(7, u32::MAX, 101);
        let view = Arc::new(RecordingL1View {
            verifier_hash: B256::repeat_byte(0xaa),
            registered_args: ZKGameArgs {
                verifier: Address::repeat_byte(0x71),
                ..RecordingL1View::default().registered_args
            },
            proof_inputs: ProofInputs { verifier: game_adapter, ..Default::default() },
            ..Default::default()
        });
        let engine = Arc::new(RecordingProofEngine::default());
        let config = ProposerConfig { proof_provider: ProofProviderKind::Network, ..test_config() };
        let mut proposer = test_proposer_with(config).await;
        proposer.l1_view = view.clone();
        proposer.proof_engine = engine.clone();
        proposer.state.write().await.games.insert(game.index, game.clone());

        let outcome = proposer.prove_game(game.address).await.unwrap();
        assert_eq!(outcome, TaskSuccess::TerminallyUnprovable);

        assert!(engine.calls.lock().unwrap().is_empty());
        assert!(proposer.undefendable.lock().await.contains(&game.address));
        assert_eq!(*view.verifier_targets.lock().unwrap(), vec![game_adapter]);
    }

    #[tokio::test]
    async fn anchor_validation_rejects_mismatched_starting_root() {
        let canonical = canonical_super_root_at_timestamp(100);
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            anchor_root: AnchorRoot {
                root: B256::repeat_byte(0xff),
                sequence_number: U256::from(100),
            },
            ..Default::default()
        });
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 200, finalized_timestamp: 200 },
            roots: vec![(100, canonical)],
        });

        assert!(
            proposer.validate_and_init().await.is_err(),
            "initialization accepted a mismatched anchor root"
        );
        assert_eq!(proposer.state.read().await.canonical_head_sequence_number, None);
    }

    #[tokio::test]
    async fn anchor_validation_rejects_zero_root_and_timestamp_overflow() {
        for anchor in [
            AnchorRoot { root: B256::ZERO, sequence_number: U256::ZERO },
            AnchorRoot { root: B256::repeat_byte(0x11), sequence_number: U256::MAX },
        ] {
            let mut proposer = test_proposer().await;
            proposer.l1_view =
                Arc::new(RecordingL1View { anchor_root: anchor, ..Default::default() });
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon {
                    safe_timestamp: u64::MAX,
                    finalized_timestamp: u64::MAX,
                },
                roots: vec![
                    (0, super_root_at_timestamp(0, anchor.root, 12, 11)),
                    (u64::MAX, super_root_at_timestamp(u64::MAX, anchor.root, 12, 11)),
                ],
            });

            assert!(proposer.validate_and_init().await.is_err());
            assert_eq!(proposer.state.read().await.canonical_head_sequence_number, None);
        }
    }

    #[tokio::test]
    async fn anchor_validation_timestamp_zero_requires_trusted_matching_data() {
        let canonical = canonical_super_root_at_timestamp(0);
        let mut untrusted = canonical.clone();
        untrusted.response.current_l1.number =
            untrusted.response.data.as_ref().unwrap().verified_required_l1.number;
        for (response, expected) in [
            (Some(canonical.clone()), Some(0)),
            (Some(untrusted), None),
            (Some(absent_super_root_at_timestamp(0)), None),
            (None, None),
        ] {
            let mut proposer = test_proposer().await;
            proposer.l1_view = Arc::new(RecordingL1View {
                anchor_root: AnchorRoot {
                    root: canonical.root.as_ref().unwrap().super_root,
                    sequence_number: U256::ZERO,
                },
                ..Default::default()
            });
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon { safe_timestamp: 100, finalized_timestamp: 100 },
                roots: response.into_iter().map(|response| (0, response)).collect(),
            });

            assert_eq!(proposer.validate_and_init().await.is_ok(), expected.is_some());
            assert_eq!(proposer.state.read().await.canonical_head_sequence_number, expected);
        }
    }

    #[tokio::test]
    async fn initialization_snapshots_proving_durations_across_registry_rotation() {
        fn registered_view(
            prestate: B256,
            registry: Address,
            weth: Address,
            durations: (u64, u64),
            sequence_number: u64,
        ) -> Arc<RecordingL1View> {
            Arc::new(RecordingL1View {
                registered_args: ZKGameArgs {
                    absolute_prestate: prestate,
                    verifier: Address::ZERO,
                    max_challenge_duration: durations.0,
                    max_prove_duration: durations.1,
                    challenger_bond: U256::ZERO,
                    anchor_state_registry: registry,
                    weth,
                },
                anchor_root: AnchorRoot {
                    root: canonical_super_root_at_timestamp(sequence_number)
                        .root
                        .unwrap()
                        .super_root,
                    sequence_number: U256::from(sequence_number),
                },
                ..Default::default()
            })
        }

        let first_prestate = B256::left_padding_from(&[0x11]);
        let second_prestate = B256::left_padding_from(&[0x22]);
        let first_registry = Address::left_padding_from(&[0xa1]);
        let second_registry = Address::left_padding_from(&[0xa2]);
        let first = registered_view(
            first_prestate,
            first_registry,
            Address::left_padding_from(&[0xb1]),
            (10, 20),
            100,
        );
        let second = registered_view(
            second_prestate,
            second_registry,
            Address::left_padding_from(&[0xb2]),
            (30, 40),
            200,
        );
        let mut proposer = test_proposer().await;
        for prestate in [first_prestate, second_prestate] {
            proposer.prestates.insert_for_tests(prestate, PrestatePrograms::stub(1)).await;
        }
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 200, finalized_timestamp: 200 },
            roots: vec![
                (100, canonical_super_root_at_timestamp(100)),
                (200, canonical_super_root_at_timestamp(200)),
            ],
        });

        proposer.l1_view = first;
        assert_eq!(proposer.startup_validations().await.unwrap(), 100);
        proposer.l1_view = second;
        assert_eq!(proposer.startup_validations().await.unwrap(), 200);

        assert_eq!(proposer.max_challenge_duration.get(), Some(&10));
        assert_eq!(proposer.max_prove_duration.get(), Some(&20));
    }

    #[tokio::test]
    async fn query_time_failure_stops_before_the_superroot_request() {
        let mut proposer = test_proposer().await;
        proposer.query_time = Arc::new(ErrorQueryTime);

        let err = proposer.max_proposable_timestamp().await.unwrap_err();
        assert!(err.to_string().contains("query time unavailable"));
    }

    #[tokio::test]
    async fn proposal_safety_selects_the_injected_horizon() {
        for (safety, expected) in [(ProposalSafety::Safe, 120), (ProposalSafety::Finalized, 110)] {
            let mut config = test_config();
            config.proposal_safety = safety;
            let mut proposer = test_proposer_with(config).await;
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon { safe_timestamp: 120, finalized_timestamp: 110 },
                roots: Vec::new(),
            });

            assert_eq!(proposer.max_proposable_timestamp().await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn semantic_action_ports_receive_policy_inputs() {
        let actions = Arc::new(RecordingActionExecutor::default());
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            claim_preflight: Some((
                U256::from(1),
                WithdrawalState { amount: U256::ZERO, timestamp: U256::ZERO },
            )),
            ..Default::default()
        });
        proposer.action_executor = actions.clone();
        let root_claim = B256::left_padding_from(&[0x11]);
        let extra_data = vec![0x22, 0x33];
        let prestate = B256::left_padding_from(&[0x44]);
        let mut game = game_with(7, u32::MAX, 100);
        game.absolute_prestate = prestate;
        game.should_attempt_to_claim_bond = true;
        proposer.prestates.insert_for_tests(prestate, PrestatePrograms::stub(1)).await;
        proposer.state.write().await.games.insert(game.index, game.clone());

        assert_eq!(
            proposer.create_game(root_claim, extra_data.clone()).await.unwrap(),
            Address::left_padding_from(&[0xc1])
        );
        proposer.submit_resolution_transaction(&game).await.unwrap();
        proposer.claim_bonds().await.unwrap();

        assert_eq!(
            *actions.calls.lock(),
            vec![
                ActionCall::Create { root_claim, extra_data, init_bond: U256::ZERO },
                ActionCall::Resolve(game.address),
                ActionCall::ClaimCredit {
                    game: game.address,
                    recipient: proposer.proposer_address,
                },
            ]
        );
    }

    #[tokio::test]
    async fn anchor_sync_retry_reuses_cached_proof() {
        let starting_root = B256::repeat_byte(0x11);
        let root_claim = B256::repeat_byte(0x22);
        let parent = game_with(1, u32::MAX, 100);
        let game = game_with(2, 1, 101);
        let view = Arc::new(RecordingL1View {
            anchor_game: parent.address,
            proof_inputs: ProofInputs {
                l1_head: B256::repeat_byte(0x33),
                l1_head_number: 20,
                starting_root,
                starting_sequence_number: 100,
                root_claim,
                sequence_number: 101,
                verifier: Address::ZERO,
            },
            ..Default::default()
        });
        let engine =
            Arc::new(RecordingProofEngine { proof: vec![0xaa, 0xbb], ..Default::default() });
        let actions = Arc::new(RecordingActionExecutor::default());
        let mut proposer = test_proposer().await;
        proposer.l1_view = view;
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 101, finalized_timestamp: 101 },
            roots: vec![
                (100, super_root_at_timestamp(100, starting_root, 12, 10)),
                (101, super_root_at_timestamp(101, root_claim, 12, 10)),
            ],
        });
        proposer.proof_engine = engine.clone();
        proposer.action_executor = actions.clone();
        *proposer.state.write().await = state(vec![parent.clone(), game.clone()], None);

        let first = proposer.prove_game(game.address).await.unwrap();
        assert_eq!(first, TaskSuccess::Completed);
        assert_eq!(engine.generations.load(AtomicOrdering::SeqCst), 1);
        assert!(actions.calls.lock().is_empty());
        assert!(engine.cached.lock().unwrap().is_some());
        assert!(engine.cleared.lock().unwrap().is_empty());

        proposer.sync_anchor_game(parent.address).await;
        let second = proposer.prove_game(game.address).await.unwrap();
        assert_eq!(second, TaskSuccess::Completed);
        assert_eq!(engine.calls.lock().unwrap().len(), 2);
        assert_eq!(actions.calls.lock().len(), 1);
        assert_eq!(
            engine.generations.load(AtomicOrdering::SeqCst),
            1,
            "retrying after anchor synchronization must reuse the completed proof"
        );
        assert_eq!(*engine.cleared.lock().unwrap(), vec![game.address]);
        assert!(engine.cached.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn unconfirmed_ancestor_loss_retains_proof_until_sync_confirms_loss() {
        let starting_root = B256::repeat_byte(0x11);
        let root_claim = B256::repeat_byte(0x22);
        let parent = game_with(1, u32::MAX, 100);
        let game = game_with(2, 1, 101);
        let observed_head =
            L1BlockRef { hash: B256::repeat_byte(0x44), number: 31, timestamp: 1_000 };
        let mut proposer = test_proposer().await;
        proposer.config.sync_l1_confirmations = 1;
        proposer.l1_view = Arc::new(RecordingL1View {
            latest_head: Some(observed_head),
            game_statuses: HashMap::from([(parent.address, GameStatus::ChallengerWins as u8)]),
            proof_inputs: ProofInputs {
                l1_head: B256::repeat_byte(0x33),
                l1_head_number: 20,
                starting_root,
                starting_sequence_number: 100,
                root_claim,
                sequence_number: 101,
                ..Default::default()
            },
            ..Default::default()
        });
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 101, finalized_timestamp: 101 },
            roots: vec![
                (100, super_root_at_timestamp(100, starting_root, 12, 10)),
                (101, super_root_at_timestamp(101, root_claim, 12, 10)),
            ],
        });
        let engine =
            Arc::new(RecordingProofEngine { proof: vec![0xaa, 0xbb], ..Default::default() });
        let actions = Arc::new(RecordingActionExecutor::default());
        proposer.proof_engine = engine.clone();
        proposer.action_executor = actions.clone();
        *proposer.state.write().await = state(vec![parent.clone(), game.clone()], None);
        proposer.state.write().await.cursor = Cursor::from(game.index);

        assert_eq!(proposer.prove_game(game.address).await.unwrap(), TaskSuccess::Completed);
        assert_eq!(engine.generations.load(AtomicOrdering::SeqCst), 1);
        assert!(engine.cached.lock().unwrap().is_some());
        assert!(engine.cleared.lock().unwrap().is_empty());
        assert!(actions.calls.lock().is_empty());
        assert!(proposer.state.read().await.invalid_games.is_empty());

        let lifecycle = RecordingL1View::default().lifecycle;
        proposer.l1_view = Arc::new(RecordingL1View {
            latest_head: Some(L1BlockRef {
                hash: B256::repeat_byte(0x55),
                number: observed_head.number + 1,
                timestamp: observed_head.timestamp + 1,
            }),
            block_ref: Some(observed_head),
            latest_game_index: Some(game.index),
            parent_status: GameStatus::ChallengerWins as u8,
            lifecycles: HashMap::from([
                (
                    parent.address,
                    GameLifecycle {
                        status: GameStatus::ChallengerWins,
                        proposal_status: ProposalStatus::Resolved,
                        ..lifecycle
                    },
                ),
                (game.address, GameLifecycle { parent_index: 1, ..lifecycle }),
            ]),
            ..Default::default()
        });
        proposer.prestates.insert_for_tests(B256::ZERO, PrestatePrograms::stub(1)).await;
        proposer.sync_state().await.unwrap();

        assert_eq!(
            proposer.last_successful_sync.read().await.as_ref().unwrap().pinned_l1,
            observed_head
        );
        let invalid = &proposer.state.read().await.invalid_games;
        assert!(invalid.contains(&parent.index));
        assert!(invalid.contains(&game.index));
        assert!(engine.cleared.lock().unwrap().contains(&game.address));
        assert!(engine.cached.lock().unwrap().is_none());
        assert!(actions.calls.lock().is_empty());
    }

    #[tokio::test]
    async fn anchor_sync_during_rpc_reads_reuses_cached_proof() {
        let starting_root = B256::repeat_byte(0x11);
        let root_claim = B256::repeat_byte(0x22);
        let parent = Game {
            status: GameStatus::DefenderWins,
            proposal_status: ProposalStatus::Resolved,
            ..game_with(1, u32::MAX, 100)
        };
        let game = game_with(2, 1, 101);
        let proof_inputs = ProofInputs {
            l1_head: B256::repeat_byte(0x33),
            l1_head_number: 20,
            starting_root,
            starting_sequence_number: 100,
            root_claim,
            sequence_number: 101,
            ..Default::default()
        };
        let barrier = Arc::new(Barrier::new(2));
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            proof_inputs,
            game_statuses: HashMap::from([(parent.address, GameStatus::DefenderWins as u8)]),
            game_status_barrier: StdMutex::new(Some(barrier.clone())),
            ..Default::default()
        });
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 101, finalized_timestamp: 101 },
            roots: vec![
                (100, super_root_at_timestamp(100, starting_root, 12, 10)),
                (101, super_root_at_timestamp(101, root_claim, 12, 10)),
            ],
        });
        let engine =
            Arc::new(RecordingProofEngine { proof: vec![0xaa, 0xbb], ..Default::default() });
        let actions = Arc::new(RecordingActionExecutor::default());
        proposer.proof_engine = engine.clone();
        proposer.action_executor = actions.clone();
        *proposer.state.write().await = state(vec![parent.clone(), game.clone()], None);

        let (first, ()) = tokio::join!(proposer.prove_game(game.address), async {
            barrier.wait().await;
            proposer.sync_anchor_game(parent.address).await;
            barrier.wait().await;
        });
        assert_eq!(first.unwrap(), TaskSuccess::Completed);
        assert_eq!(engine.generations.load(AtomicOrdering::SeqCst), 1);
        assert!(engine.cached.lock().unwrap().is_some());
        assert!(engine.cleared.lock().unwrap().is_empty());
        assert!(actions.calls.lock().is_empty());

        proposer.l1_view = Arc::new(RecordingL1View {
            proof_inputs,
            anchor_game: parent.address,
            ..Default::default()
        });
        assert_eq!(proposer.prove_game(game.address).await.unwrap(), TaskSuccess::Completed);
        assert_eq!(engine.calls.lock().unwrap().len(), 2);
        assert_eq!(engine.generations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(actions.calls.lock().len(), 1);
        assert_eq!(*engine.cleared.lock().unwrap(), vec![game.address]);
        assert!(engine.cached.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn ineligible_game_during_anchor_sync_clears_cached_proof() {
        for evict_game in [false, true] {
            let starting_root = B256::repeat_byte(0x11);
            let root_claim = B256::repeat_byte(0x22);
            let parent = Game {
                status: GameStatus::DefenderWins,
                proposal_status: ProposalStatus::Resolved,
                ..game_with(1, u32::MAX, 100)
            };
            let game = game_with(2, 1, 101);
            let proof_inputs = ProofInputs {
                l1_head: B256::repeat_byte(0x33),
                l1_head_number: 20,
                starting_root,
                starting_sequence_number: 100,
                root_claim,
                sequence_number: 101,
                ..Default::default()
            };
            let barrier = Arc::new(Barrier::new(2));
            let mut proposer = test_proposer().await;
            proposer.l1_view = Arc::new(RecordingL1View {
                proof_inputs,
                game_statuses: HashMap::from([(parent.address, GameStatus::DefenderWins as u8)]),
                game_status_barrier: StdMutex::new(Some(barrier.clone())),
                ..Default::default()
            });
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon { safe_timestamp: 101, finalized_timestamp: 101 },
                roots: vec![
                    (100, super_root_at_timestamp(100, starting_root, 12, 10)),
                    (101, super_root_at_timestamp(101, root_claim, 12, 10)),
                ],
            });
            let engine =
                Arc::new(RecordingProofEngine { proof: vec![0xaa, 0xbb], ..Default::default() });
            let actions = Arc::new(RecordingActionExecutor::default());
            proposer.proof_engine = engine.clone();
            proposer.action_executor = actions.clone();
            *proposer.state.write().await = state(vec![parent.clone(), game.clone()], None);

            let (result, ()) = tokio::join!(proposer.prove_game(game.address), async {
                barrier.wait().await;
                proposer.sync_anchor_game(parent.address).await;
                {
                    let mut state = proposer.state.write().await;
                    if evict_game {
                        state.games.remove(&game.index);
                    } else {
                        state.games.get_mut(&game.index).unwrap().disallowed = true;
                    }
                }
                barrier.wait().await;
            });
            assert_eq!(result.unwrap(), TaskSuccess::Completed);
            assert_eq!(engine.generations.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(*engine.cleared.lock().unwrap(), vec![game.address]);
            assert!(engine.cached.lock().unwrap().is_none());
            assert!(actions.calls.lock().is_empty());
        }
    }

    #[tokio::test]
    async fn l1_submission_retry_reuses_cached_proof() {
        let starting_root = B256::repeat_byte(0x11);
        let root_claim = B256::repeat_byte(0x22);
        let proof = vec![0xaa, 0xbb];
        let game = game_with(7, u32::MAX, 101);
        let view = Arc::new(RecordingL1View {
            proof_inputs: ProofInputs {
                l1_head: B256::repeat_byte(0x33),
                l1_head_number: 20,
                starting_root,
                starting_sequence_number: 100,
                root_claim,
                sequence_number: 101,
                verifier: Address::ZERO,
            },
            ..Default::default()
        });
        let engine = Arc::new(RecordingProofEngine {
            calls: StdMutex::new(Vec::new()),
            proof: proof.clone(),
            fail: false,
            cleared: StdMutex::new(Vec::new()),
            retried: parking_lot::Mutex::default(),
            cached: StdMutex::new(None),
            generations: std::sync::atomic::AtomicUsize::new(0),
        });
        let actions = Arc::new(RecordingActionExecutor {
            prove_failures: StdMutex::new(1),
            ..Default::default()
        });
        let mut proposer = test_proposer().await;
        proposer.l1_view = view;
        proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
            horizon: ProposalHorizon { safe_timestamp: 101, finalized_timestamp: 101 },
            roots: vec![
                (100, super_root_at_timestamp(100, starting_root, 12, 10)),
                (101, super_root_at_timestamp(101, root_claim, 12, 10)),
            ],
        });
        proposer.proof_engine = engine.clone();
        proposer.action_executor = actions.clone();
        proposer.state.write().await.games.insert(game.index, game.clone());

        assert!(proposer.prove_game(game.address).await.is_err());
        assert_eq!(engine.generations.load(AtomicOrdering::SeqCst), 1);
        assert!(engine.cleared.lock().unwrap().is_empty());

        proposer.prove_game(game.address).await.unwrap();

        let calls = engine.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0.starting_root, starting_root);
        assert_eq!(calls[0].0.root_claim, root_claim);
        assert_eq!(calls[0].0.prover, proposer.proposer_address);
        assert_eq!(calls[0].1.len(), 2);
        drop(calls);
        assert_eq!(engine.generations.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            *actions.calls.lock(),
            vec![
                ActionCall::Prove { game: game.address, proof: proof.clone() },
                ActionCall::Prove { game: game.address, proof },
            ]
        );
        assert_eq!(*engine.cleared.lock().unwrap(), vec![game.address]);
    }

    #[tokio::test]
    async fn proof_generation_errors_and_proven_or_resolved_games_skip_submission() {
        for (fail, status) in [
            (true, ProposalStatus::Unchallenged),
            (false, ProposalStatus::UnchallengedAndValidProofProvided),
            (false, ProposalStatus::ChallengedAndValidProofProvided),
            (false, ProposalStatus::Resolved),
        ] {
            let starting_root = B256::repeat_byte(0x11);
            let root_claim = B256::repeat_byte(0x22);
            let game = game_with(7, u32::MAX, 101);
            let view = Arc::new(RecordingL1View {
                game_claim: GameClaim {
                    status: status as u8,
                    deadline: 2_000,
                    parent_index: u32::MAX,
                },
                proof_inputs: ProofInputs {
                    l1_head_number: 20,
                    starting_root,
                    starting_sequence_number: 100,
                    root_claim,
                    sequence_number: 101,
                    ..Default::default()
                },
                ..Default::default()
            });
            let engine = Arc::new(RecordingProofEngine {
                calls: StdMutex::new(Vec::new()),
                proof: vec![0xaa],
                fail,
                cleared: StdMutex::new(Vec::new()),
                retried: parking_lot::Mutex::default(),
                cached: StdMutex::new(None),
                generations: std::sync::atomic::AtomicUsize::new(0),
            });
            let actions = Arc::new(RecordingActionExecutor::default());
            let mut proposer = test_proposer().await;
            proposer.l1_view = view;
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon { safe_timestamp: 101, finalized_timestamp: 101 },
                roots: vec![
                    (100, super_root_at_timestamp(100, starting_root, 12, 10)),
                    (101, super_root_at_timestamp(101, root_claim, 12, 10)),
                ],
            });
            proposer.proof_engine = engine.clone();
            proposer.action_executor = actions.clone();
            proposer.state.write().await.games.insert(game.index, game.clone());

            let result = proposer.prove_game(game.address).await;
            assert_eq!(result.is_err(), fail);
            assert!(actions.calls.lock().is_empty());
            let expected_clears = if fail { Vec::new() } else { vec![game.address] };
            assert_eq!(*engine.cleared.lock().unwrap(), expected_clears);
        }
    }

    #[tokio::test]
    async fn create_revert_clears_in_flight_while_uncertainty_retains_it() {
        for (failure, should_retain) in
            [(CreateFailure::Reverted, false), (CreateFailure::Uncertain, true)]
        {
            let root = B256::repeat_byte(0x11);
            let mut proposer = test_proposer().await;
            proposer.l1_view = Arc::new(RecordingL1View::default());
            // Dispatch rechecks the registration; the default fake registers prestate zero.
            proposer.prestates.insert_for_tests(B256::ZERO, PrestatePrograms::stub(1)).await;
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon { safe_timestamp: 100, finalized_timestamp: 100 },
                roots: vec![(100, super_root_at_timestamp(100, root, 12, 11))],
            });
            proposer.action_executor = Arc::new(RecordingActionExecutor {
                create_failure: Some(failure),
                ..Default::default()
            });

            let error = proposer.handle_game_creation(100, u32::MAX).await.unwrap_err();
            assert_eq!(error.is_revert(), !should_retain);
            assert_eq!(proposer.in_flight_creation.lock().await.is_some(), should_retain);
        }
    }

    /// Pins that a create already mined when the pool reads as drained is adopted. Clearing the
    /// record instead leaves the creation guard unarmed, and planning bonds a sibling while the
    /// pinned cache lags.
    #[tokio::test]
    async fn create_mined_as_the_pool_drains_is_adopted() {
        let game = Address::repeat_byte(0x88);
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            game_by_uuid_after_pool_read: Some(game),
            game_creator: Some(TEST_SIGNER),
            ..Default::default()
        });
        *proposer.in_flight_creation.lock().await = Some(InFlightCreation {
            root_claim: B256::repeat_byte(0x11),
            extra_data: vec![0x22],
            sequence_number: 100,
            parent_game_index: u32::MAX,
        });

        proposer.resolve_in_flight_creation().await.unwrap();

        let guard = proposer.creation_guard.lock().await.clone();
        assert_eq!(guard.map(|guard| (guard.address, guard.sequence_number)), Some((game, 100)));
        assert!(proposer.in_flight_creation.lock().await.is_none());
    }

    /// Pins that a failed pool read bubbles and keeps the record.
    #[tokio::test]
    async fn failed_pool_read_keeps_the_in_flight_record() {
        let mut proposer = test_proposer().await;
        proposer.l1_view =
            Arc::new(RecordingL1View { fail_on: Some("nonce_state"), ..Default::default() });
        *proposer.in_flight_creation.lock().await = Some(InFlightCreation {
            root_claim: B256::repeat_byte(0x11),
            extra_data: vec![0x22],
            sequence_number: 100,
            parent_game_index: u32::MAX,
        });

        assert!(proposer.resolve_in_flight_creation().await.is_err());
        assert!(proposer.in_flight_creation.lock().await.is_some());
    }

    #[tokio::test]
    async fn proof_submission_allows_deadline_equality_but_rejects_expiry() {
        for (deadline, expected) in
            [(999, ActionEligibility::Ineligible), (1_000, ActionEligibility::Eligible)]
        {
            let mut proposer = test_proposer().await;
            proposer.l1_view = Arc::new(RecordingL1View {
                game_claim: GameClaim {
                    status: ProposalStatus::Unchallenged as u8,
                    deadline,
                    parent_index: u32::MAX,
                },
                latest_l1_timestamp: 1_000,
                ..Default::default()
            });
            let game = game_with(1, u32::MAX, 100);
            proposer.state.write().await.games.insert(game.index, game.clone());

            assert_eq!(proposer.pre_submit_checks(game.address).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn proof_submission_rejects_blacklisted_or_retired_games() {
        for proof_standing in [
            GameStanding { blacklisted: true, retired: false },
            GameStanding { blacklisted: false, retired: true },
        ] {
            let mut proposer = test_proposer().await;
            proposer.l1_view = Arc::new(RecordingL1View { proof_standing, ..Default::default() });
            let game = game_with(1, u32::MAX, 100);
            proposer.state.write().await.games.insert(game.index, game.clone());

            assert_eq!(
                proposer.pre_submit_checks(game.address).await.unwrap(),
                ActionEligibility::Ineligible
            );
            assert!(proposer.state.read().await.games[&game.index].disallowed);
        }
    }

    #[tokio::test]
    async fn proof_submission_propagates_claim_read_errors() {
        let view = Arc::new(RecordingL1View { fail_on: Some("game_claim"), ..Default::default() });
        let mut proposer = test_proposer().await;
        proposer.l1_view = view;
        let game = game_with(1, u32::MAX, 100);
        proposer.state.write().await.games.insert(game.index, game.clone());

        assert!(proposer.pre_submit_checks(game.address).await.is_err());
    }

    #[tokio::test]
    async fn private_constructor_preserves_injected_identity_cache_and_ports() {
        let config = test_config();
        let signer = SignerLock::new(Signer::LocalSigner(PrivateKeySigner::random()));
        let injected_address = Address::left_padding_from(&[0xaa]);
        assert_ne!(injected_address, signer.address());
        let prestates = Arc::new(PrestateCache::new(config.prestates_url.clone()));

        let proposer = Proposer::new_with_dependencies(
            config,
            injected_address,
            Arc::new(RecordingL1View::default()),
            Arc::new(TestQueryTime(1_000)),
            Arc::new(UnavailableSuperRootSource),
            Arc::new(RecordingProofEngine::default()),
            Arc::new(RecordingActionExecutor::default()),
            prestates.clone(),
        )
        .await
        .unwrap();

        assert_eq!(proposer.proposer_address, injected_address);
        assert!(Arc::ptr_eq(&proposer.prestates, &prestates));
        let proof_inputs = proposer.game_proof_inputs(ProofInputs::default(), B256::ZERO);
        assert_eq!(proof_inputs.prover, injected_address);
    }

    #[test]
    fn claim_preflight_degradation_preserves_submit_and_skip_decisions() {
        let withdrawal = WithdrawalState { amount: U256::from(1), timestamp: U256::from(2) };
        let credit_error = ClaimPreflight {
            bond_distribution_mode: Ok(BondDistributionMode::Normal),
            credit: Err(anyhow::anyhow!("credit unavailable")),
            refund_mode_credit: Ok(U256::ZERO),
            withdrawal: Ok(withdrawal),
        };
        assert_eq!(classify_claim_preflight(&credit_error, false), ClaimPreflightDecision::Submit);
        let done = ClaimPreflight {
            bond_distribution_mode: Ok(BondDistributionMode::Normal),
            credit: Ok(U256::ZERO),
            refund_mode_credit: Ok(U256::ZERO),
            withdrawal: Ok(WithdrawalState { amount: U256::ZERO, timestamp: U256::ZERO }),
        };
        assert_eq!(classify_claim_preflight(&done, false), ClaimPreflightDecision::AlreadyClaimed);
        let payout = ClaimPreflight {
            bond_distribution_mode: Ok(BondDistributionMode::Normal),
            credit: Ok(U256::ZERO),
            refund_mode_credit: Ok(U256::ZERO),
            withdrawal: Ok(withdrawal),
        };
        assert_eq!(
            classify_claim_preflight(&payout, false),
            ClaimPreflightDecision::AwaitMaturity { withdrawal_timestamp: U256::from(2) }
        );
        let refund = ClaimPreflight {
            bond_distribution_mode: Ok(BondDistributionMode::Undecided),
            credit: Ok(U256::ZERO),
            refund_mode_credit: Ok(U256::from(2)),
            withdrawal: Ok(WithdrawalState { amount: U256::ZERO, timestamp: U256::ZERO }),
        };
        assert_eq!(classify_claim_preflight(&refund, true), ClaimPreflightDecision::Submit);
        // Nothing owed on an open game: claimCredit still closes it instead of reverting.
        let open = ClaimPreflight {
            bond_distribution_mode: Ok(BondDistributionMode::Undecided),
            credit: Ok(U256::ZERO),
            refund_mode_credit: Ok(U256::ZERO),
            withdrawal: Ok(WithdrawalState { amount: U256::ZERO, timestamp: U256::ZERO }),
        };
        assert_eq!(classify_claim_preflight(&open, false), ClaimPreflightDecision::Close);
    }

    mod ownership {
        use std::collections::HashSet;

        use super::*;

        #[tokio::test]
        async fn owned_creators_always_include_the_signer() {
            let listed = [Address::left_padding_from(&[0xbb]), Address::left_padding_from(&[0xcc])];
            assert_eq!(*test_proposer().await.owned_creators, HashSet::from([TEST_SIGNER]));
            let config = ProposerConfig { owned_creators: listed.to_vec(), ..test_config() };
            assert_eq!(
                *test_proposer_with(config).await.owned_creators,
                HashSet::from([TEST_SIGNER, listed[0], listed[1]])
            );
        }
    }

    mod defense {
        use alloy_primitives::Bytes;
        use alloy_sol_types::SolValue;

        use super::*;
        use crate::proving::GameUnprovable;

        pub(super) async fn plan_defenses(
            proposer: &Proposer,
        ) -> anyhow::Result<Vec<OperationSummary>> {
            let mut planned = Vec::new();
            let mut active = active_task_keys(proposer).await;
            proposer.plan_game_defense_tasks(&mut planned, &mut active).await?;
            Ok(planned)
        }

        #[test]
        fn challenged_candidates_sorted_and_filtered() {
            let mut challenged_late = game_with(1, u32::MAX, 100);
            challenged_late.proposal_status = ProposalStatus::Challenged;
            challenged_late.deadline = 500;
            let mut challenged_early = game_with(2, 1, 200);
            challenged_early.proposal_status = ProposalStatus::Challenged;
            challenged_early.deadline = 100;
            // Excluded: unchallenged, proven, and resolved games.
            let unchallenged = game_with(3, 2, 300);
            let mut proven = game_with(4, 3, 400);
            proven.proposal_status = ProposalStatus::ChallengedAndValidProofProvided;
            let mut resolved = game_with(5, 4, 500);
            resolved.proposal_status = ProposalStatus::Challenged;
            resolved.status = GameStatus::DefenderWins;

            let state = ProposerState {
                games: [challenged_late, challenged_early, unchallenged, proven, resolved]
                    .into_iter()
                    .map(|game| (game.index, game))
                    .collect(),
                ..Default::default()
            };

            let candidates = state.challenged_candidates(&HashSet::from([TEST_SIGNER]));
            // Deadline-ascending: the game closest to expiry first.
            assert_eq!(
                candidates.iter().map(|(index, ..)| *index).collect::<Vec<_>>(),
                vec![U256::from(2), U256::from(1)]
            );
        }

        #[tokio::test]
        async fn should_skip_proving_honors_undefendable_set() {
            let proposer = test_proposer().await;
            let game = Address::left_padding_from(&[0xcc]);
            proposer.undefendable.lock().await.insert(game);
            // Arm (e) fires before any chain read: no RPC needed.
            assert!(proposer.should_skip_proving(game, u64::MAX, true).await.unwrap());
        }

        #[tokio::test]
        async fn game_standing_rejects_blacklisted_or_retired() {
            let asserter = Asserter::new();
            let yes: Bytes = true.abi_encode().into();
            let no: Bytes = false.abi_encode().into();
            asserter.push_success(&yes);
            asserter.push_success(&no);
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let factory = DisputeGameFactory::new(Address::ZERO, provider.clone());
            let view =
                ProductionL1View::new(provider, factory, "http://127.0.0.1:1".parse().unwrap());
            let game_address = Address::left_padding_from(&[0x11]);
            let registry_address = Address::left_padding_from(&[0x22]);

            assert!(
                view.game_standing(game_address, registry_address, BlockId::latest())
                    .await
                    .unwrap()
                    .disallowed()
            );

            asserter.push_success(&no);
            asserter.push_success(&yes);
            assert!(
                view.game_standing(game_address, registry_address, BlockId::latest())
                    .await
                    .unwrap()
                    .disallowed()
            );

            asserter.push_success(&no);
            asserter.push_success(&no);
            assert!(
                !view
                    .game_standing(game_address, registry_address, BlockId::latest())
                    .await
                    .unwrap()
                    .disallowed()
            );
        }

        #[tokio::test]
        async fn latest_l1_timestamp_comes_from_head() {
            let asserter = Asserter::new();
            let mut block = Block::<alloy_rpc_types_eth::Transaction>::default();
            block.header.timestamp = 1_234;
            asserter.push_success(&block);
            let provider = ProviderBuilder::default().connect_mocked_client(asserter);
            let factory = DisputeGameFactory::new(Address::ZERO, provider.clone());
            let view =
                ProductionL1View::new(provider, factory, "http://127.0.0.1:1".parse().unwrap());

            assert_eq!(view.latest_l1_timestamp().await.unwrap(), 1_234);
        }

        #[tokio::test]
        async fn unprovable_result_invalidates_cached_subtree() {
            let mut proposer = test_proposer().await;
            let proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.proof_engine = proof_engine.clone();
            let root = game_with(1, u32::MAX, 100);
            let child = game_with(2, 1, 200);
            let sibling = game_with(3, u32::MAX, 150);
            {
                let mut state = proposer.state.write().await;
                state.games = [root.clone(), child.clone(), sibling.clone()]
                    .into_iter()
                    .map(|game| (game.index, game))
                    .collect();
            }
            *proposer.creation_guard.lock().await =
                guard_at(child.address, child.l2_sequence_number);

            let result = Err(anyhow::Error::new(GameUnprovable("trusted mismatch".into())));
            proposer.handle_game_proving_result(root.index, root.address, result).await.unwrap();

            assert!(proposer.undefendable.lock().await.contains(&root.address));
            let state = proposer.state.read().await;
            assert_eq!(state.invalid_games, HashSet::from([root.index, child.index]));
            assert_eq!(state.games.len(), 3);
            assert!(!state.ancestry_eligible(&child));
            assert!(state.ancestry_eligible(&sibling));
            drop(state);
            assert!(proposer.creation_guard.lock().await.is_none());
            let cleared =
                proof_engine.cleared.lock().unwrap().iter().copied().collect::<HashSet<_>>();
            assert_eq!(cleared, HashSet::from([root.address, child.address]));
        }

        #[tokio::test]
        async fn stale_unprovable_result_does_not_invalidate_replacement() {
            let mut proposer = test_proposer().await;
            let proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.proof_engine = proof_engine.clone();
            let old_game = game_with(1, u32::MAX, 100);
            let mut replacement = game_with(1, u32::MAX, 101);
            replacement.address = Address::left_padding_from(&[0xaa]);
            let child = game_with(2, 1, 200);
            {
                let mut state = proposer.state.write().await;
                state.games = [replacement.clone(), child.clone()]
                    .into_iter()
                    .map(|game| (game.index, game))
                    .collect();
            }

            let result = Err(anyhow::Error::new(GameUnprovable("trusted mismatch".into())));
            proposer
                .handle_game_proving_result(old_game.index, old_game.address, result)
                .await
                .unwrap();

            let state = proposer.state.read().await;
            assert!(state.games.contains_key(&replacement.index));
            assert!(state.games.contains_key(&child.index));
            assert!(state.invalid_games.is_empty());
            assert_eq!(*proof_engine.cleared.lock().unwrap(), vec![old_game.address]);
        }

        #[tokio::test]
        async fn transient_error_retains_progress_only_while_game_can_retry() {
            let mut proposer = test_proposer().await;
            let proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.proof_engine = proof_engine.clone();
            let active = game_with(1, u32::MAX, 100);
            proposer.state.write().await.games.insert(active.index, active.clone());

            let result = Err(anyhow::anyhow!("transient proving error"));
            assert!(
                proposer
                    .handle_game_proving_result(active.index, active.address, result)
                    .await
                    .is_err()
            );
            assert!(proof_engine.cleared.lock().unwrap().is_empty());

            proposer.state.write().await.games.remove(&active.index);
            let result = Err(anyhow::anyhow!("transient proving error"));
            assert!(
                proposer
                    .handle_game_proving_result(active.index, active.address, result)
                    .await
                    .is_err()
            );

            let mut terminal = game_with(2, u32::MAX, 101);
            terminal.proposal_status = ProposalStatus::Resolved;
            proposer.state.write().await.games.insert(terminal.index, terminal.clone());
            let result = Err(anyhow::anyhow!("transient proving error"));
            assert!(
                proposer
                    .handle_game_proving_result(terminal.index, terminal.address, result)
                    .await
                    .is_err()
            );
            assert_eq!(
                *proof_engine.cleared.lock().unwrap(),
                vec![active.address, terminal.address]
            );
        }

        #[tokio::test]
        async fn should_skip_proving_uses_l1_time_and_strict_expiry() {
            let asserter = Asserter::new();
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let mut proposer = test_proposer_with_provider(provider).await;
            let proof_engine = Arc::new(RecordingProofEngine::default());
            proposer.proof_engine = proof_engine.clone();
            proposer.max_prove_duration.set(7200).unwrap();
            let game = Address::left_padding_from(&[0xdd]);

            push_claim_error_and_head(&asserter, 1_000);
            assert!(
                !proposer.should_skip_proving(game, 1_000, true).await.unwrap(),
                "deadline equality is not expired"
            );

            push_claim_error_and_head(&asserter, 1_001);
            assert!(
                proposer.should_skip_proving(game, 1_000, true).await.unwrap(),
                "L1 timestamp past the deadline must skip"
            );
            assert_eq!(*proof_engine.cleared.lock().unwrap(), vec![game]);

            push_claim_error_and_head(&asserter, 1_000);
            assert!(
                !proposer.should_skip_proving(game, 100_000, true).await.unwrap(),
                "distant deadline must proceed"
            );
        }

        #[tokio::test]
        async fn proof_submission_rejects_evicted_games() {
            let proposer = test_proposer().await;
            // A game evicted after a parent loss is never submitted.
            let evicted = Address::left_padding_from(&[0xee]);
            assert_eq!(
                proposer.pre_submit_checks(evicted).await.unwrap(),
                ActionEligibility::Ineligible
            );
        }

        #[test]
        fn deadline_status_tiers() {
            const MAX_DURATION: u64 = 4 * 3600;
            const HOUR: u64 = 3600;

            // (now, deadline, expected)
            let cases = [
                (1000, 900, DeadlineStatus::Passed),
                (1000, 1000, DeadlineStatus::Approaching { hours_remaining: 0.0 }),
                (1000, 1000 + 5 * HOUR, DeadlineStatus::Ok),
                // Exactly at the threshold is still Ok (strict less-than).
                (1000, 1000 + MAX_DURATION / DEADLINE_WARNING_DIVISOR, DeadlineStatus::Ok),
            ];
            for (now, deadline, expected) in cases {
                assert_eq!(
                    check_deadline_status(now, deadline, MAX_DURATION),
                    expected,
                    "now={now} deadline={deadline}"
                );
            }

            // Inside the warning window: Approaching with the right hours.
            match check_deadline_status(1000, 1000 + HOUR, MAX_DURATION) {
                DeadlineStatus::Approaching { hours_remaining } => {
                    assert!((hours_remaining - 1.0).abs() < 0.01);
                }
                other => panic!("Expected Approaching, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn defense_planning_skips_unknown_prestate_games() {
            let proposer = test_proposer().await;
            let mut challenged = game_with(1, u32::MAX, 100);
            challenged.proposal_status = ProposalStatus::Challenged;
            challenged.deadline = u64::MAX;
            proposer.state.write().await.games.insert(challenged.index, challenged);

            assert!(plan_defenses(&proposer).await.unwrap().is_empty());
        }

        /// Defense and its deadline gauge cover a listed creator's game, even with an unknown
        /// prestate, and skip a foreign one.
        #[tokio::test]
        async fn defense_and_its_deadline_gauge_skip_foreign_games() {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let listed = Address::repeat_byte(0x5a);
            let config = ProposerConfig { owned_creators: vec![listed], ..test_config() };
            let proposer = test_proposer_with(config).await;
            let mut listed_game = game_with(1, u32::MAX, 100);
            listed_game.creator = listed;
            listed_game.proposal_status = ProposalStatus::Challenged;
            listed_game.deadline = 1_500;
            let mut foreign_game = game_with(2, u32::MAX, 200);
            foreign_game.creator = Address::repeat_byte(0xbb);
            foreign_game.proposal_status = ProposalStatus::Challenged;
            foreign_game.deadline = 1_100;
            for game in [listed_game, foreign_game] {
                proposer.state.write().await.games.insert(game.index, game);
            }

            assert!(plan_defenses(&proposer).await.unwrap().is_empty());
            proposer.record_deadline_metrics(1_000, &[U256::from(1), U256::from(2)], true).await;

            let scrape = recorder.handle().render();
            assert!(scrape.contains("op_zk_proposer_unknown_prestate_challenged 1"), "{scrape}");
            assert!(
                scrape.contains("op_zk_proposer_defense_deadline_remaining_seconds 500"),
                "{scrape}"
            );
        }

        #[tokio::test]
        async fn defense_planning_skips_blacklisted_games() {
            let asserter = Asserter::new();
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let proposer = test_proposer_with_provider(provider).await;
            proposer.max_prove_duration.set(7200).unwrap();
            let prestate = B256::left_padding_from(&[0x77]);
            proposer.prestates.insert_for_tests(prestate, PrestatePrograms::stub(1)).await;
            let mut game = game_with(1, u32::MAX, 100);
            game.proposal_status = ProposalStatus::Challenged;
            game.deadline = u64::MAX;
            game.absolute_prestate = prestate;
            proposer.state.write().await.games.insert(game.index, game);

            push_claim_error_and_default_head(&asserter);
            let yes: Bytes = true.abi_encode().into();
            let no: Bytes = false.abi_encode().into();
            asserter.push_success(&yes);
            asserter.push_success(&no);

            assert!(plan_defenses(&proposer).await.unwrap().is_empty());
        }

        /// Network mode keeps creation closed until key setup verifies the
        /// prestate. Failed setup poisons the entry and leaves the gate closed.
        #[tokio::test]
        async fn network_creation_gate_requires_verified_keys() {
            let mut config = test_config();
            config.proof_provider = ProofProviderKind::Network;
            let signer = SignerLock::new(Signer::LocalSigner(PrivateKeySigner::random()));
            let provider =
                ProviderBuilder::default().connect_http("http://127.0.0.1:1".parse().unwrap());
            let factory = DisputeGameFactory::new(Address::ZERO, provider);
            let proposer =
                Proposer::new(config, signer, factory, ProofProvider::Mock(MockProofProvider))
                    .await
                    .unwrap();

            let prestate = B256::left_padding_from(&[0x77]);
            proposer
                .prestates
                .insert_for_tests(
                    prestate,
                    PrestatePrograms {
                        aggregation_elf: b"not an elf".to_vec(),
                        range_elf: b"not an elf".to_vec(),
                        log_commitment_elf: b"not an elf".to_vec(),
                    },
                )
                .await;

            // Artifacts load, but the keys are unverified: creation must
            // pause immediately, and the gate kicks setup off the scheduler
            // path onto a background task.
            assert!(!proposer.prestate_usable_for_creation(prestate).await);

            // Setup on garbage ELFs fails and poisons the entry; wait for
            // the background verdict to land.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while proposer.prestates.key_verification_state(prestate).await.is_none() {
                assert!(std::time::Instant::now() < deadline, "key setup verdict did not land");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }

            // Poisoned: the gate stays closed on the cheap paths too.
            assert!(!proposer.prestate_usable_for_creation(prestate).await);
            assert!(!proposer.prestates.ensure_loaded(prestate).await);
        }

        /// Prestate rotation pauses creation until the new artifacts exist
        /// while games on the old prestate remain owned.
        #[tokio::test]
        async fn prestate_rotation_pauses_creation_and_keeps_old_games_owned() {
            let proposer = test_proposer().await;
            let old = B256::left_padding_from(&[0x0a]);
            let new = B256::left_padding_from(&[0x0b]);
            proposer.prestates.insert_for_tests(old, PrestatePrograms::stub(1)).await;

            // Old prestate: usable (mock mode never initializes keys).
            assert!(proposer.prestate_usable_for_creation(old).await);
            // Rotated-in prestate with unpublished artifacts: creation
            // pauses...
            assert!(!proposer.prestate_usable_for_creation(new).await);
            // ...while the old prestate stays known, so existing games on it
            // keep being defended and resolved.
            assert!(proposer.prestates.known_prestates().await.contains(&old));

            // Operator publishes the new artifacts: creation resumes.
            proposer.prestates.insert_for_tests(new, PrestatePrograms::stub(2)).await;
            assert!(proposer.prestate_usable_for_creation(new).await);
        }
    }

    mod fast_finality {
        use super::*;
        use alloy_primitives::Bytes;
        use alloy_sol_types::SolValue;

        fn ff_config(limit: u64) -> ProposerConfig {
            let mut config = test_config();
            config.fast_finality_mode = true;
            config.fast_finality_proving_limit = std::num::NonZeroU64::new(limit).unwrap();
            config
        }

        async fn insert_prestate(proposer: &Proposer, prestate: B256) {
            proposer
                .prestates
                .insert_for_tests(prestate, crate::config::PrestatePrograms::stub(1))
                .await;
        }

        async fn plan_creation(
            proposer: &Proposer,
        ) -> (anyhow::Result<(bool, u64, u32)>, Vec<OperationSummary>) {
            let mut planned = Vec::new();
            let mut active = active_task_keys(proposer).await;
            let decision = proposer
                .plan_game_creation_decision(&mut planned, &mut active, AncestryDecision::Allowed)
                .await;
            (decision, planned)
        }

        #[test]
        fn fast_finality_candidates_filters_and_sorts() {
            let mut unchallenged_late = game_with(1, u32::MAX, 100);
            unchallenged_late.deadline = 500;
            let mut unchallenged_early = game_with(2, 1, 200);
            unchallenged_early.deadline = 100;
            // Excluded: challenged, proven, and resolved games.
            let mut challenged = game_with(3, 2, 300);
            challenged.proposal_status = ProposalStatus::Challenged;
            let mut proven = game_with(4, 3, 400);
            proven.proposal_status = ProposalStatus::UnchallengedAndValidProofProvided;
            let mut resolved = game_with(5, 4, 500);
            resolved.status = GameStatus::DefenderWins;

            let state = ProposerState {
                games: [unchallenged_late, unchallenged_early, challenged, proven, resolved]
                    .into_iter()
                    .map(|game| (game.index, game))
                    .collect(),
                ..Default::default()
            };

            let candidates = state.fast_finality_candidates(TEST_SIGNER);
            // Deadline-ascending: the game closest to its challenge deadline first.
            assert_eq!(
                candidates.iter().map(|(index, ..)| *index).collect::<Vec<_>>(),
                vec![U256::from(2), U256::from(1)]
            );
        }

        #[tokio::test]
        async fn fast_finality_capacity_gate_skips_creation() {
            for purpose in [ProvingPurpose::Defense, ProvingPurpose::FastFinality] {
                let proposer = test_proposer_with(ff_config(1)).await;
                insert_task(
                    &proposer,
                    OperationSummary::ProveGame {
                        factory_index: U256::ZERO,
                        address: Address::left_padding_from(&[0xaa]),
                        purpose,
                    },
                )
                .await;

                let (decision, planned) = plan_creation(&proposer).await;
                let (should_create, _, _) = decision.unwrap();

                assert!(!should_create, "purpose: {purpose:?}");
                assert!(planned.is_empty(), "purpose: {purpose:?}");
            }
        }

        #[tokio::test]
        async fn fast_finality_plans_nearest_deadlines_up_to_limit() {
            let asserter = Asserter::new();
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let proposer = test_proposer_with_config_and_provider(ff_config(3), provider).await;
            proposer.max_challenge_duration.set(7200).unwrap();
            let prestate = B256::left_padding_from(&[0x88]);
            insert_prestate(&proposer, prestate).await;

            for (index, deadline) in [(1u64, 30_000), (2, 10_000), (3, 40_000), (4, 20_000)] {
                let mut game = game_with(index, u32::MAX, 100 * index);
                game.deadline = deadline;
                game.absolute_prestate = prestate;
                game.creator = proposer.proposer_address;
                proposer.state.write().await.games.insert(game.index, game);
            }

            let no: Bytes = false.abi_encode().into();
            for _ in 0..3 {
                push_claim_error_and_default_head(&asserter);
                asserter.push_success(&no);
                asserter.push_success(&no);
            }

            let (decision, planned) = plan_creation(&proposer).await;
            let (should_create, _, _) = decision.unwrap();
            assert!(!should_create);
            let proving = planned
                .iter()
                .filter_map(|operation| match operation {
                    OperationSummary::ProveGame {
                        address,
                        purpose: ProvingPurpose::FastFinality,
                        ..
                    } => Some(*address),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            let expected = [2u8, 4, 1]
                .map(|index| Address::left_padding_from(&[index]))
                .into_iter()
                .collect::<HashSet<_>>();
            assert_eq!(proving, expected);
        }

        #[tokio::test]
        async fn fast_finality_planning_skips_foreign_creator() {
            let asserter = Asserter::new();
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let proposer = test_proposer_with_config_and_provider(ff_config(1), provider).await;
            proposer.max_challenge_duration.set(7200).unwrap();
            let prestate = B256::left_padding_from(&[0x88]);
            insert_prestate(&proposer, prestate).await;

            let mut game = game_with(1, u32::MAX, 100);
            game.deadline = 100_000;
            game.absolute_prestate = prestate;
            game.creator = Address::left_padding_from(&[0xff]);
            proposer.state.write().await.games.insert(game.index, game);

            push_claim_error_and_default_head(&asserter);
            let (_, planned) = plan_creation(&proposer).await;
            assert!(planned.is_empty());
        }

        #[tokio::test]
        async fn fast_finality_planning_skips_blacklisted_game() {
            let asserter = Asserter::new();
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let proposer = test_proposer_with_config_and_provider(ff_config(1), provider).await;
            proposer.max_challenge_duration.set(7200).unwrap();
            let prestate = B256::left_padding_from(&[0x88]);
            insert_prestate(&proposer, prestate).await;

            let mut game = game_with(1, u32::MAX, 100);
            game.deadline = 100_000;
            game.absolute_prestate = prestate;
            game.creator = proposer.proposer_address;
            proposer.state.write().await.games.insert(game.index, game);

            push_claim_error_and_default_head(&asserter);
            let yes: Bytes = true.abi_encode().into();
            let no: Bytes = false.abi_encode().into();
            asserter.push_success(&yes);
            asserter.push_success(&no);
            let (_, planned) = plan_creation(&proposer).await;
            assert!(planned.is_empty());
        }

        #[tokio::test]
        async fn fast_finality_planning_filters_candidates() {
            let asserter = Asserter::new();
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let proposer = test_proposer_with_config_and_provider(ff_config(8), provider).await;
            proposer.max_challenge_duration.set(7200).unwrap();
            let prestate = B256::left_padding_from(&[0x88]);
            insert_prestate(&proposer, prestate).await;

            // Unknown prestate: not ours to prove.
            let mut foreign_prestate = game_with(1, u32::MAX, 100);
            foreign_prestate.deadline = u64::MAX;
            foreign_prestate.absolute_prestate = B256::left_padding_from(&[0x99]);
            foreign_prestate.creator = proposer.proposer_address;
            // An in-flight proving task exercises per-game dedup.
            let mut in_flight = game_with(2, 1, 200);
            in_flight.deadline = u64::MAX;
            in_flight.absolute_prestate = prestate;
            in_flight.creator = proposer.proposer_address;
            // Challenged games belong to the defense scan.
            let mut challenged = game_with(3, 2, 300);
            challenged.proposal_status = ProposalStatus::Challenged;
            challenged.deadline = u64::MAX;
            challenged.absolute_prestate = prestate;
            challenged.creator = proposer.proposer_address;
            let mut eligible = game_with(4, 3, 400);
            eligible.deadline = u64::MAX;
            eligible.absolute_prestate = prestate;
            eligible.creator = proposer.proposer_address;

            let in_flight_address = in_flight.address;
            let eligible_address = eligible.address;
            for game in [foreign_prestate, in_flight, challenged, eligible] {
                proposer.state.write().await.games.insert(game.index, game);
            }
            insert_task(
                &proposer,
                OperationSummary::ProveGame {
                    factory_index: U256::ZERO,
                    address: in_flight_address,
                    purpose: ProvingPurpose::FastFinality,
                },
            )
            .await;

            push_claim_error_and_default_head(&asserter);
            let no: Bytes = false.abi_encode().into();
            asserter.push_success(&no);
            asserter.push_success(&no);
            let (_, planned) = plan_creation(&proposer).await;

            let proving = planned
                .iter()
                .filter_map(|operation| match operation {
                    OperationSummary::ProveGame { address, .. } => Some(*address),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            assert_eq!(proving, HashSet::from([eligible_address]));
        }

        #[test]
        fn awaiting_proof_status_table() {
            assert!(awaiting_proof(ProposalStatus::Unchallenged));
            assert!(awaiting_proof(ProposalStatus::Challenged));
            assert!(!awaiting_proof(ProposalStatus::UnchallengedAndValidProofProvided));
            assert!(!awaiting_proof(ProposalStatus::ChallengedAndValidProofProvided));
            assert!(!awaiting_proof(ProposalStatus::Resolved));
        }

        #[tokio::test]
        async fn should_skip_proving_selects_duration_by_task_kind() {
            let asserter = Asserter::new();
            let provider = ProviderBuilder::default().connect_mocked_client(asserter.clone());
            let proposer = test_proposer_with_provider(provider).await;
            // Only the fast-finality duration is set: the defense arm must
            // error on its missing cell, proving the selection wiring.
            proposer.max_challenge_duration.set(7200).unwrap();
            let game = Address::left_padding_from(&[0xab]);
            push_claim_error_and_default_head(&asserter);
            assert!(!proposer.should_skip_proving(game, 100_000, false).await.unwrap());
            push_claim_error_and_default_head(&asserter);
            assert!(proposer.should_skip_proving(game, 100_000, true).await.is_err());
        }

        #[tokio::test]
        async fn defense_planning_skips_game_with_inflight_fast_finality_task() {
            let proposer = test_proposer().await;
            proposer.max_prove_duration.set(7200).unwrap();
            let prestate = B256::left_padding_from(&[0x88]);
            insert_prestate(&proposer, prestate).await;
            // A challenged game with a far deadline and a known prestate:
            // the per-game dedup is the ONLY guard between it and a defense
            // spawn (a deadline of 0 would deadline-skip and make this pin
            // vacuous).
            let mut challenged = game_with(1, u32::MAX, 100);
            challenged.proposal_status = ProposalStatus::Challenged;
            challenged.deadline = u64::MAX;
            challenged.absolute_prestate = prestate;
            let game_address = challenged.address;
            proposer.state.write().await.games.insert(challenged.index, challenged);
            insert_task(
                &proposer,
                OperationSummary::ProveGame {
                    factory_index: U256::ZERO,
                    address: game_address,
                    purpose: ProvingPurpose::FastFinality,
                },
            )
            .await;

            assert!(super::defense::plan_defenses(&proposer).await.unwrap().is_empty());
            assert_eq!(proposer.tasks.lock().await.len(), 1, "no second task for the game");
        }
    }

    mod prestate_gate {
        use std::collections::HashSet;

        use alloy_primitives::B256;
        use alloy_transport_http::reqwest::Url;

        use super::super::{PrestateCache, PrestateKeyError, pinned_vkey_occurrences};
        use crate::config::{
            AGGREGATION_ARTIFACT_SUFFIX, LOG_COMMITMENT_ARTIFACT_SUFFIX, PrestatePrograms,
            ProofProviderKind, RANGE_ARTIFACT_SUFFIX,
        };

        const HASH_A: &str = "0x0101010101010101010101010101010101010101010101010101010101010101";

        fn artifact_dir(name: &str) -> std::path::PathBuf {
            let dir = std::env::temp_dir()
                .join(format!("kona-sp1-gate-test-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn write_artifacts(dir: &std::path::Path) {
            write_artifacts_with(dir, b"elf");
        }

        fn write_artifacts_with(dir: &std::path::Path, contents: &[u8]) {
            for s in
                [AGGREGATION_ARTIFACT_SUFFIX, RANGE_ARTIFACT_SUFFIX, LOG_COMMITMENT_ARTIFACT_SUFFIX]
            {
                let mut gz =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                std::io::Write::write_all(&mut gz, contents).unwrap();
                std::fs::write(dir.join(format!("{HASH_A}{s}")), gz.finish().unwrap()).unwrap();
            }
        }

        #[tokio::test]
        async fn loadable_programs_allow_creation_and_fill_cache() {
            let dir = artifact_dir("available");
            let hash: B256 = HASH_A.parse().unwrap();
            write_artifacts(&dir);
            let base = Url::from_directory_path(&dir).unwrap();
            let cache = PrestateCache::new(base);
            assert!(cache.ensure_loaded(hash).await);
            let programs = cache.programs(hash).await.expect("cached");
            assert_eq!(programs.aggregation_elf, b"elf");
            assert_eq!(programs.range_elf, b"elf");
            assert_eq!(programs.log_commitment_elf, b"elf");

            // Cache hit: succeeds even if the directory disappears.
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(cache.ensure_loaded(hash).await);
        }

        #[tokio::test]
        async fn missing_programs_hard_pause() {
            let dir = artifact_dir("pause");
            let hash: B256 = HASH_A.parse().unwrap();
            let base = Url::from_directory_path(&dir).unwrap();
            // A zero retry window isolates immediate self-healing from
            // negative-cache pacing.
            let cache = PrestateCache::with_retry_window(base, std::time::Duration::from_secs(0));
            assert!(!cache.ensure_loaded(hash).await);
            assert!(
                cache.programs(hash).await.is_none(),
                "failed load must not populate the cache"
            );

            // Hardfork flow: publishing the artifacts self-heals the gate
            // without a restart.
            write_artifacts(&dir);
            assert!(cache.ensure_loaded(hash).await);
        }

        #[tokio::test]
        async fn unknown_prestate_negative_cache_gates_refetch() {
            let dir = artifact_dir("negative-cache");
            let hash: B256 = HASH_A.parse().unwrap();
            let base = Url::from_directory_path(&dir).unwrap();
            let cache =
                PrestateCache::with_retry_window(base, std::time::Duration::from_secs(3600));
            assert!(!cache.ensure_loaded(hash).await);

            // The retry window prevents a refetch after artifacts are published.
            write_artifacts(&dir);
            assert!(!cache.ensure_loaded(hash).await);
            assert!(cache.programs(hash).await.is_none());
            assert!(!cache.known_prestates().await.contains(&hash));
        }

        #[tokio::test]
        async fn known_prestates_tracks_loaded_entries() {
            let dir = artifact_dir("known-set");
            let hash: B256 = HASH_A.parse().unwrap();
            write_artifacts(&dir);
            let base = Url::from_directory_path(&dir).unwrap();
            let cache = PrestateCache::new(base);
            assert!(cache.known_prestates().await.is_empty());
            assert!(cache.ensure_loaded(hash).await);
            assert_eq!(cache.known_prestates().await, HashSet::from([hash]));
        }

        #[tokio::test]
        async fn failed_check_hard_pauses() {
            let hash: B256 = HASH_A.parse().unwrap();
            let base = Url::parse("ftp://example.com/prestates").unwrap();
            assert!(!PrestateCache::new(base).ensure_loaded(hash).await);
        }

        #[tokio::test]
        async fn proof_keys_unavailable_in_mock_mode() {
            let cache = PrestateCache::new(Url::parse("file:///nonexistent").unwrap());
            let hash: B256 = HASH_A.parse().unwrap();
            cache.insert_for_tests(hash, PrestatePrograms::stub(1)).await;
            let err = cache.proof_keys(hash, ProofProviderKind::Mock).await.unwrap_err();
            assert!(err.to_string().contains("mock mode"), "unexpected error: {err}");
        }

        /// Network-mode key setup on artifacts that are not valid ELFs (the
        /// stub-artifact scenario) must poison the entry: the prestate
        /// leaves the known set, and later calls return the stored verdict
        /// without re-running setup.
        #[tokio::test]
        async fn invalid_elf_setup_poisons_and_excludes() {
            let cache = PrestateCache::new(Url::parse("file:///nonexistent").unwrap());
            let hash: B256 = HASH_A.parse().unwrap();
            cache
                .insert_for_tests(
                    hash,
                    PrestatePrograms {
                        aggregation_elf: b"not an elf".to_vec(),
                        range_elf: b"not an elf".to_vec(),
                        log_commitment_elf: b"not an elf".to_vec(),
                    },
                )
                .await;
            assert!(cache.known_prestates().await.contains(&hash));

            let err = cache.proof_keys(hash, ProofProviderKind::Network).await.unwrap_err();
            let verdict = err.to_string();
            assert!(
                matches!(err.downcast_ref::<PrestateKeyError>(), Some(PrestateKeyError::Setup(_))),
                "expected a Setup poisoning, got: {verdict}"
            );
            assert!(!cache.known_prestates().await.contains(&hash));

            // The poisoned verdict is stored: same error, no re-setup.
            let again = cache.proof_keys(hash, ProofProviderKind::Network).await.unwrap_err();
            assert_eq!(again.to_string(), verdict);
        }

        /// The built ELFs and their prestate, when `KONA_SP1_ELF_DIR` is set.
        fn real_elfs() -> Option<(B256, PrestatePrograms)> {
            let dir = std::path::PathBuf::from(std::env::var("KONA_SP1_ELF_DIR").ok()?);
            let manifest = std::fs::read_to_string(dir.join("vkeys.toml")).unwrap();
            let prestate: B256 = manifest
                .lines()
                .find_map(|line| line.strip_prefix("super-aggregation = \""))
                .and_then(|rest| rest.strip_suffix('"'))
                .expect("vkeys.toml lacks a super-aggregation entry")
                .parse()
                .unwrap();
            let read = |name: &str| std::fs::read(dir.join(name)).unwrap();
            Some((
                prestate,
                PrestatePrograms {
                    aggregation_elf: read("super-aggregation-elf"),
                    range_elf: read("super-range-elf"),
                    log_commitment_elf: read("log-commitment-elf"),
                },
            ))
        }

        async fn cache_with(prestate: B256, programs: PrestatePrograms) -> PrestateCache {
            let cache = PrestateCache::new(Url::parse("file:///nonexistent").unwrap());
            cache.insert_for_tests(prestate, programs).await;
            cache
        }

        /// Pins the built ELFs to the `vkeys.toml` prestate and to each other's vkeys.
        #[tokio::test]
        async fn real_elf_pins_log_and_range_vkeys() {
            let Some((prestate, programs)) = real_elfs() else { return };
            let cache = cache_with(prestate, programs).await;
            cache
                .proof_keys(prestate, ProofProviderKind::Network)
                .await
                .expect("built ELFs must hash to the vkeys.toml prestate and pin each other");
            assert!(cache.known_prestates().await.contains(&prestate));
        }

        /// Pins the poison of a prestate whose ELF does not hold the next program's vkey.
        #[tokio::test]
        async fn real_elf_pinned_vkey_mismatch_poisons_prestate() {
            let Some((prestate, programs)) = real_elfs() else { return };
            let cases = [
                (
                    "super-range",
                    PrestatePrograms {
                        log_commitment_elf: programs.aggregation_elf.clone(),
                        ..programs.clone()
                    },
                ),
                (
                    "super-aggregation",
                    PrestatePrograms {
                        range_elf: programs.log_commitment_elf.clone(),
                        ..programs.clone()
                    },
                ),
            ];
            for (pinning, programs) in cases {
                let cache = cache_with(prestate, programs).await;
                let err = cache.proof_keys(prestate, ProofProviderKind::Network).await.unwrap_err();
                assert!(
                    matches!(
                        err.downcast_ref::<PrestateKeyError>(),
                        Some(PrestateKeyError::PinnedVkeyMismatch { program, occurrences: 0, .. })
                            if *program == pinning
                    ),
                    "{err}"
                );
                assert!(!cache.known_prestates().await.contains(&prestate));
            }
        }

        /// Pins the embedded form of a vkey: its words in little-endian order.
        #[test]
        fn pinned_vkey_occurrences_counts_little_endian_words() {
            let vkey: [u32; 8] = [1, 2, 3, 4, 5, 6, 7, 0x0a0b_0c0d];
            let embedded: Vec<u8> = vkey.iter().flat_map(|word| word.to_le_bytes()).collect();
            let big_endian: Vec<u8> = vkey.iter().flat_map(|word| word.to_be_bytes()).collect();
            let elf = |parts: &[&[u8]]| parts.concat();
            assert_eq!(pinned_vkey_occurrences(&elf(&[b"head", &embedded, b"tail"]), &vkey), 1);
            assert_eq!(pinned_vkey_occurrences(&elf(&[&embedded, b"x", &embedded]), &vkey), 2);
            assert_eq!(pinned_vkey_occurrences(&elf(&[b"head", &big_endian]), &vkey), 0);
            assert_eq!(pinned_vkey_occurrences(&embedded[1..], &vkey), 0);
        }

        /// A poisoned prestate must close the creation gate (never bond a
        /// game the proposer has proven it cannot defend) and must heal
        /// only when the published artifacts actually change.
        #[tokio::test]
        async fn poisoned_prestate_closes_creation_gate_until_artifacts_change() {
            let dir = artifact_dir("poison-gate");
            let hash: B256 = HASH_A.parse().unwrap();
            write_artifacts_with(&dir, b"not an elf");
            let base = Url::from_directory_path(&dir).unwrap();
            let cache = PrestateCache::with_retry_window(base, std::time::Duration::from_secs(0));

            // Loads fine (existence only), then key setup poisons it.
            assert!(cache.ensure_loaded(hash).await);
            cache.proof_keys(hash, ProofProviderKind::Network).await.unwrap_err();
            assert!(!cache.known_prestates().await.contains(&hash));

            // Identical published bytes do not clear the poisoned verdict.
            assert!(!cache.ensure_loaded(hash).await);
            assert!(!cache.known_prestates().await.contains(&hash));

            // Changed artifacts replace the entry and re-arm key setup.
            write_artifacts_with(&dir, b"corrected elf");
            assert!(cache.ensure_loaded(hash).await);
            assert!(cache.known_prestates().await.contains(&hash));
            assert_eq!(cache.programs(hash).await.unwrap().aggregation_elf, b"corrected elf");
        }
    }

    fn state(games: Vec<Game>, anchor: Option<Game>) -> ProposerState {
        ProposerState {
            games: games.into_iter().map(|g| (g.index, g)).collect(),
            anchor_game: anchor,
            ..Default::default()
        }
    }

    #[test]
    fn ancestry_eligibility_stops_at_the_registered_anchor() {
        let disallowed_game = Game { disallowed: true, ..game_with(1, u32::MAX, 100) };

        let disallowed_ancestor = Game { disallowed: true, ..game_with(10, u32::MAX, 100) };
        let descendant = game_with(11, 10, 200);

        let old_disallowed_ancestor = Game { disallowed: true, ..game_with(20, u32::MAX, 100) };
        let anchor = game_with(21, 20, 200);
        let restored_descendant = game_with(22, 21, 300);

        let invalid_ancestor = game_with(30, u32::MAX, 100);
        let invalid_descendant = game_with(31, 30, 200);
        let mut invalid_state =
            state(vec![invalid_ancestor.clone(), invalid_descendant.clone()], None);
        invalid_state.invalid_games.insert(invalid_ancestor.index);

        let missing_parent = game_with(40, 39, 200);
        let rooted = game_with(50, u32::MAX, 100);
        let cases = vec![
            (
                "disallowed game",
                state(vec![disallowed_game.clone()], None),
                disallowed_game.index,
                false,
            ),
            (
                "disallowed ancestor",
                state(vec![disallowed_ancestor, descendant.clone()], None),
                descendant.index,
                false,
            ),
            (
                "registered anchor boundary",
                state(
                    vec![old_disallowed_ancestor, anchor.clone(), restored_descendant.clone()],
                    Some(anchor),
                ),
                restored_descendant.index,
                true,
            ),
            ("terminally invalid ancestor", invalid_state, invalid_descendant.index, false),
            (
                "uncached parent",
                state(vec![missing_parent.clone()], None),
                missing_parent.index,
                true,
            ),
            ("rooted chain", state(vec![rooted.clone()], None), rooted.index, true),
        ];

        for (name, state, index, expected) in cases {
            let game = state.games.get(&index).expect("test game must be cached");
            assert_eq!(state.ancestry_eligible(game), expected, "{name}");
        }
    }

    #[test]
    fn pending_parent_blocks_cached_descendant() {
        let pending_parent = game_with(40, u32::MAX, 100);
        let descendant = game_with(41, 40, 200);
        let mut state = state(vec![descendant.clone()], None);
        state.pending_games.insert(pending_parent.index, CompactGameSummary::from(&pending_parent));

        assert!(!state.ancestry_eligible(&descendant));
        assert!(state.eligibility_chain(descendant.index).is_none());
    }

    #[tokio::test]
    async fn latest_ancestry_recheck_defers_when_registered_anchor_changes() {
        let cached_anchor = game_with(1, u32::MAX, 100);
        let candidate = game_with(2, 1, 200);
        let mut proposer = test_proposer().await;
        proposer.l1_view = Arc::new(RecordingL1View {
            anchor_game: Address::repeat_byte(0xaa),
            ..Default::default()
        });
        *proposer.state.write().await =
            state(vec![cached_anchor.clone(), candidate.clone()], Some(cached_anchor));

        assert_eq!(
            proposer
                .latest_ancestry_eligibility(candidate.index, candidate.address, false)
                .await
                .unwrap(),
            ActionEligibility::Deferred
        );
    }

    #[tokio::test]
    async fn latest_challenger_wins_does_not_permanently_invalidate_ancestry() {
        let game = game_with(1, u32::MAX, 100);
        let mut proposer = test_proposer().await;
        *proposer.state.write().await = state(vec![game.clone()], None);
        proposer.l1_view = Arc::new(RecordingL1View {
            game_status: GameStatus::ChallengerWins as u8,
            ..Default::default()
        });

        assert_eq!(
            proposer.latest_ancestry_eligibility(game.index, game.address, false).await.unwrap(),
            ActionEligibility::Deferred
        );

        proposer.l1_view = Arc::new(RecordingL1View::default());
        assert_eq!(
            proposer.latest_ancestry_eligibility(game.index, game.address, false).await.unwrap(),
            ActionEligibility::Eligible
        );
    }

    #[test]
    fn non_decreasing_ancestry_fails_closed() {
        let ancestor = game_with(60, 61, 100);
        let descendant = game_with(61, 60, 200);
        let state = state(vec![ancestor, descendant.clone()], None);

        assert!(!state.ancestry_eligible(&descendant));
        assert!(state.eligibility_chain(descendant.index).is_none());
    }

    #[test]
    fn games_ahead_of_the_anchor_remain_available_as_ancestry() {
        let anchor = game_with(1, u32::MAX, 100);
        let ahead = game_with(2, u32::MAX, 101);
        let level = game_with(3, u32::MAX, 100);
        let pending = HashSet::new();
        let anchored = state(vec![anchor.clone(), ahead.clone(), level.clone()], Some(anchor));

        assert!(anchored.has_ancestry_dependent(ahead.index, &pending));
        assert!(!anchored.has_ancestry_dependent(level.index, &pending));
        assert!(state(vec![level.clone()], None).has_ancestry_dependent(level.index, &pending));
    }

    #[test]
    fn invalidating_game_tombstones_cached_subtree_without_evicting_it() {
        let mut s = state(
            vec![
                game_with(0, u32::MAX, 100),
                game_with(1, 0, 200),
                game_with(2, 1, 300),
                game_with(3, 0, 250),
            ],
            None,
        );

        let blocked = s.invalidate_subtree(U256::from(1)).into_iter().collect::<HashSet<_>>();

        assert_eq!(s.invalid_games, HashSet::from([U256::from(1), U256::from(2)]));
        assert_eq!(s.games.len(), 4);
        assert_eq!(
            blocked,
            HashSet::from([Address::left_padding_from(&[1]), Address::left_padding_from(&[2]),])
        );
    }

    #[test]
    fn invalidating_old_ancestor_preserves_registered_anchor_subtree() {
        let root = game_with(1, 0, 200);
        let anchor = game_with(2, 1, 300);
        let child = game_with(3, 2, 400);
        let sibling = game_with(4, 1, 350);
        let mut s = state(
            vec![
                game_with(0, u32::MAX, 100),
                root.clone(),
                anchor.clone(),
                child.clone(),
                sibling.clone(),
            ],
            Some(anchor.clone()),
        );

        let blocked = s.invalidate_subtree(root.index).into_iter().collect::<HashSet<_>>();

        assert!(s.invalid_games.contains(&root.index));
        assert!(s.invalid_games.contains(&sibling.index));
        assert!(!s.invalid_games.contains(&anchor.index));
        assert!(!s.invalid_games.contains(&child.index));
        assert_eq!(s.games.len(), 5);
        assert_eq!(blocked, HashSet::from([root.address, sibling.address]));
    }

    #[test]
    fn factory_cache_reset_forgets_prior_history() {
        let anchor = game_with(0, u32::MAX, 100);
        let mut s = state(vec![anchor.clone(), game_with(1, 0, 200)], Some(anchor));
        s.cursor = Cursor::from(U256::from(1));
        s.canonical_head_index = Some(U256::from(1));
        s.canonical_head_sequence_number = Some(200);
        s.invalid_games.insert(U256::from(1));

        let removed = s.reset_factory_cache().into_iter().collect::<HashSet<_>>();

        assert_eq!(s.cursor, Cursor::none());
        assert!(s.games.is_empty());
        assert!(s.invalid_games.is_empty());
        assert!(s.anchor_game.is_none());
        assert!(s.canonical_head_index.is_none());
        assert_eq!(s.canonical_head_sequence_number, Some(200));
        assert_eq!(
            removed,
            HashSet::from([Address::left_padding_from(&[0]), Address::left_padding_from(&[1]),])
        );
    }

    /// Pins which foreign games a restart re-adopts: every foreign ancestor of an owned game, a
    /// listed creator's included, up to an owned-creator game, the anchor, or a settled game at
    /// or below it. An in-progress copy below an anchor on another branch stays adopted, since
    /// our child on it still needs it to win.
    #[test]
    fn refresh_adoptions_re_adopts_foreign_ancestors_of_owned_games() {
        let foreign = Address::repeat_byte(0xbb);
        let listed = Address::repeat_byte(0x5a);
        let copy = |index, parent, seq| Game { creator: foreign, ..game_with(index, parent, seq) };
        let anchor = Game { status: GameStatus::DefenderWins, ..copy(0, u32::MAX, 100) };
        let (copy_a, copy_b, copy_c) = (copy(1, 0, 200), copy(2, 1, 300), copy(4, 3, 500));
        let off_branch = copy(6, u32::MAX, 50);
        let settled = Game { status: GameStatus::DefenderWins, ..copy(8, u32::MAX, 60) };
        let mut s = state(
            vec![
                anchor.clone(),
                copy_a.clone(),
                copy_b.clone(),
                Game { creator: listed, ..game_with(3, 2, 400) },
                copy_c.clone(),
                game_with(5, 4, 600),
                off_branch.clone(),
                game_with(7, 6, 150),
                settled,
                game_with(9, 8, 160),
            ],
            Some(anchor),
        );
        // The guard's adopted game may not be cached yet under a lagging pin; it survives.
        let (guarded, uncached) = (Address::repeat_byte(0x88), Address::repeat_byte(0x99));
        s.adopted.extend([guarded, uncached]);

        s.refresh_adoptions(&HashSet::from([TEST_SIGNER, listed]), guarded);

        assert_eq!(
            s.adopted,
            HashSet::from([
                copy_a.address,
                copy_b.address,
                copy_c.address,
                off_branch.address,
                guarded
            ])
        );
    }

    /// A pending parent does not block a game that has itself won, since nothing below it can
    /// make it lose; it still blocks one that has not.
    #[test]
    fn pending_parent_blocks_only_a_game_that_has_not_won() {
        let parent = game_with(6, u32::MAX, 200);
        let mut s = state(Vec::new(), None);
        s.pending_games.insert(parent.index, CompactGameSummary::from(&parent));
        let mut tip = game_with(7, 6, 300);
        assert!(!s.ancestry_eligible(&tip));
        tip.status = GameStatus::DefenderWins;
        assert!(s.ancestry_eligible(&tip));
    }

    mod canonical_head {
        use super::*;

        const FOREIGN: Address = Address::repeat_byte(0xbb);

        fn head(s: &ProposerState) -> Option<U256> {
            s.select_canonical_head(&HashSet::from([TEST_SIGNER])).map(|game| game.index)
        }

        fn foreign(game: Game) -> Game {
            Game { creator: FOREIGN, ..game }
        }

        #[test]
        fn no_anchor_selects_highest_sequence_game() {
            let s = state(vec![game_with(0, u32::MAX, 100), game_with(1, 0, 200)], None);
            assert_eq!(head(&s), Some(U256::from(1)));
        }

        #[test]
        fn anchor_subtree_selects_its_tip() {
            let anchor = game_with(5, 4, 100);
            let s = state(
                vec![anchor.clone(), game_with(6, 5, 200), game_with(7, 6, 300)],
                Some(anchor),
            );
            assert_eq!(head(&s), Some(U256::from(7)));
        }

        #[test]
        fn genesis_rooted_catchup_chain_follows_to_tip() {
            // Anchor 5 was the canonical head; the proposer could not parent on it (the contract
            // reverts when the parent is the anchor), so it built a fresh anchor-rooted chain
            // 6 <- 7 above it. The head must track the chain tip (7), not its root (6).
            let anchor = game_with(5, 4, 100);
            let s = state(
                vec![anchor.clone(), game_with(6, u32::MAX, 200), game_with(7, 6, 300)],
                Some(anchor),
            );
            assert_eq!(head(&s), Some(U256::from(7)));
        }

        #[test]
        fn genesis_rooted_deep_chain_follows_to_tip() {
            let anchor = game_with(5, 4, 100);
            let s = state(
                vec![
                    anchor.clone(),
                    game_with(6, u32::MAX, 200),
                    game_with(7, 6, 300),
                    game_with(8, 7, 400),
                ],
                Some(anchor),
            );
            assert_eq!(head(&s), Some(U256::from(8)));
        }

        #[test]
        fn multiple_catchup_chains_select_highest_tip() {
            // Repeated stall/recovery cycles can leave several anchor-rooted catch-up chains in
            // the cache at once. The head must be the highest-sequence tip across all qualifying
            // chains pooled together.
            let anchor = game_with(5, 4, 100);
            let s = state(
                vec![
                    anchor.clone(),
                    game_with(6, u32::MAX, 200),
                    game_with(7, 6, 300),
                    game_with(8, u32::MAX, 250),
                    game_with(9, 8, 400),
                ],
                Some(anchor),
            );
            assert_eq!(head(&s), Some(U256::from(9)));
        }

        #[test]
        fn foreign_tip_is_ignored() {
            let anchor = game_with(5, 4, 100);
            let s = state(
                vec![anchor.clone(), game_with(6, 5, 200), foreign(game_with(7, 6, 300))],
                Some(anchor),
            );
            assert_eq!(head(&s), Some(U256::from(6)));
        }

        #[test]
        fn owned_child_of_a_foreign_non_anchor_parent_is_ignored() {
            let anchor = game_with(5, 4, 100);
            let s = state(
                vec![anchor.clone(), foreign(game_with(6, 5, 200)), game_with(7, 6, 300)],
                Some(anchor.clone()),
            );
            assert_eq!(head(&s), Some(anchor.index));
        }

        #[test]
        fn foreign_anchor_with_owned_children_is_selected() {
            let anchor = foreign(game_with(5, 4, 100));
            let s = state(vec![anchor.clone(), game_with(6, 5, 200)], Some(anchor.clone()));
            assert_eq!(head(&s), Some(U256::from(6)));
            let s = state(vec![anchor.clone()], Some(anchor.clone()));
            assert_eq!(head(&s), Some(anchor.index));
        }

        #[test]
        fn missing_cached_parent_fails_closed() {
            let anchor = game_with(5, 4, 100);
            let s = state(vec![anchor.clone(), game_with(7, 6, 300)], Some(anchor.clone()));
            assert_eq!(head(&s), Some(anchor.index));
            let s = state(vec![game_with(7, 6, 300)], None);
            assert_eq!(head(&s), None);
        }

        #[test]
        fn owned_won_link_with_an_uncached_parent_ends_the_walk() {
            let mut won = game_with(6, 5, 200);
            won.status = GameStatus::DefenderWins;
            let s = state(vec![won, game_with(7, 6, 300)], None);
            assert_eq!(head(&s), Some(U256::from(7)));
        }

        /// The creator check runs before the `DefenderWins` stop, so a foreign won link still
        /// fails the walk.
        #[test]
        fn owned_child_of_a_foreign_won_parent_is_ignored() {
            let mut parent = foreign(game_with(6, u32::MAX, 200));
            parent.status = GameStatus::DefenderWins;
            let s = state(vec![parent, game_with(7, 6, 300)], None);
            assert_eq!(head(&s), None);
        }

        #[test]
        fn listed_creator_links_are_owned() {
            let listed = Address::repeat_byte(0x5a);
            let root = Game { creator: listed, ..game_with(6, u32::MAX, 200) };
            let s = state(vec![root, game_with(7, 6, 300)], None);
            assert_eq!(head(&s), None);
            assert_eq!(
                s.select_canonical_head(&HashSet::from([TEST_SIGNER, listed])).map(|g| g.index),
                Some(U256::from(7))
            );
        }
    }

    mod creation_guard_release {
        use super::{super::CreationGuard, *};

        fn guarded() -> CreationGuard {
            CreationGuard {
                address: Address::repeat_byte(0x88),
                sequence_number: 5,
                root_claim: B256::repeat_byte(0x01),
                extra_data: vec![0x02],
            }
        }

        async fn proposer_with(view: Arc<RecordingL1View>) -> Proposer {
            let mut proposer = test_proposer().await;
            proposer.l1_view = view;
            // The root at the guarded timestamp needs L1 block 11.
            proposer.superroot_source = Arc::new(ScriptedSuperRootSource {
                horizon: ProposalHorizon { safe_timestamp: 5, finalized_timestamp: 5 },
                roots: vec![(5, super_root_at_timestamp(5, B256::ZERO, 12, 11))],
            });
            proposer.prestates.insert_for_tests(B256::ZERO, PrestatePrograms::stub(1)).await;
            *proposer.creation_guard.lock().await = Some(guarded());
            proposer
        }

        /// Pins keep, relocate or release for each L1 outcome of an uncached guarded game; a copy
        /// it follows is adopted, and one whose l1Head predates its root's L1 data is released.
        #[tokio::test]
        async fn keeps_relocates_or_releases_by_l1_outcome() {
            let guarded = guarded();
            let relocated = Address::repeat_byte(0x99);
            let copier = Address::repeat_byte(0xbb);
            let idle = NonceState { pending: 0, latest: 0 };
            let looked_up = vec!["nonce_state", "game_by_uuid"];
            let classified =
                vec!["nonce_state", "game_by_uuid", "game_validity", "game_claim", "game_creator"];
            let copy_read =
                [classified.clone(), vec!["proof_inputs", "registered_game_args", "anchor_root"]]
                    .concat();
            let copy_checked = [copy_read.clone(), vec!["verifier_hash"]].concat();
            for (nonce_state, game_by_uuid, game_creator, l1_head, address_after, calls) in [
                (
                    NonceState { pending: 1, latest: 0 },
                    Address::ZERO,
                    None,
                    11,
                    Some(guarded.address),
                    vec!["nonce_state"],
                ),
                // Pending below latest only comes from inconsistent reads.
                (
                    NonceState { pending: 0, latest: 1 },
                    Address::ZERO,
                    None,
                    11,
                    Some(guarded.address),
                    vec!["nonce_state"],
                ),
                (idle, guarded.address, None, 11, Some(guarded.address), looked_up.clone()),
                (idle, relocated, Some(TEST_SIGNER), 11, Some(relocated), classified.clone()),
                (idle, relocated, Some(copier), 11, Some(relocated), copy_checked.clone()),
                (idle, relocated, Some(copier), 10, None, copy_read.clone()),
                (idle, Address::ZERO, None, 11, None, looked_up.clone()),
            ] {
                let view = Arc::new(RecordingL1View {
                    nonce_state,
                    game_by_uuid,
                    game_creator,
                    proof_inputs: ProofInputs { l1_head_number: l1_head, ..Default::default() },
                    ..Default::default()
                });
                let proposer = proposer_with(view.clone()).await;

                let released = proposer.release_creation_guard_if_dropped().await.unwrap();
                let guard = proposer.creation_guard.lock().await.clone();
                assert_eq!(released, address_after.is_none());
                assert_eq!(guard.as_ref().map(|guard| guard.address), address_after);
                if let Some(guard) = guard {
                    assert_eq!(guard.sequence_number, guarded.sequence_number);
                    assert_eq!(guard.root_claim, guarded.root_claim);
                    assert_eq!(guard.extra_data, guarded.extra_data);
                }
                assert_eq!(
                    proposer.state.read().await.adopted.contains(&relocated),
                    game_creator == Some(copier) && !released
                );
                assert_eq!(view.calls(), calls);
            }
        }

        /// Pins that a guarded game in the cache or the pending set keeps the guard with no L1
        /// read.
        #[tokio::test]
        async fn tracked_game_keeps_the_guard_without_l1_reads() {
            for pending in [false, true] {
                let view = Arc::new(RecordingL1View::default());
                let proposer = proposer_with(view.clone()).await;
                let game = Game { address: guarded().address, ..game_with(1, u32::MAX, 5) };
                {
                    let mut state = proposer.state.write().await;
                    if pending {
                        state.pending_games.insert(game.index, CompactGameSummary::from(&game));
                    } else {
                        state.games.insert(game.index, game);
                    }
                }

                assert!(!proposer.release_creation_guard_if_dropped().await.unwrap());
                assert!(proposer.creation_guard.lock().await.is_some());
                assert!(view.calls().is_empty());
            }
        }

        /// Pins that a failed pool read bubbles and leaves the guard armed.
        #[tokio::test]
        async fn failed_pool_read_keeps_the_guard() {
            let view =
                Arc::new(RecordingL1View { fail_on: Some("nonce_state"), ..Default::default() });
            let proposer = proposer_with(view).await;

            assert!(proposer.release_creation_guard_if_dropped().await.is_err());
            let guard = proposer.creation_guard.lock().await.clone();
            assert_eq!(
                guard.map(|guard| (guard.address, guard.sequence_number)),
                Some((guarded().address, 5))
            );
        }
    }

    mod proposal_timing {
        use super::next_proposal_timestamp;

        #[test]
        fn lagging_head_catches_up_by_at_most_the_max_span() {
            assert_eq!(next_proposal_timestamp(100, 6, 4, 700_000), Some(124));
            assert_eq!(next_proposal_timestamp(100, 6, 4, 118), Some(118));
            assert_eq!(next_proposal_timestamp(100, 6, u64::MAX, 700_000), Some(700_000));
        }

        #[test]
        fn max_span_of_one_interval_never_jumps() {
            assert_eq!(next_proposal_timestamp(100, 6, 1, 700_000), Some(106));
        }

        #[test]
        fn steady_state_proposes_at_fixed_step() {
            // Gap below two intervals: keep the fixed grid.
            assert_eq!(next_proposal_timestamp(100, 6, 4, 107), Some(106));
            assert_eq!(next_proposal_timestamp(100, 6, 4, 111), Some(106));
        }

        #[test]
        fn exactly_two_intervals_of_lag_catches_up() {
            assert_eq!(next_proposal_timestamp(100, 6, 4, 112), Some(112));
        }

        #[test]
        fn interval_not_elapsed_skips() {
            assert_eq!(next_proposal_timestamp(100, 6, 4, 105), None);
            assert_eq!(next_proposal_timestamp(100, 6, 4, 100), None);
        }

        #[test]
        fn overflow_is_none() {
            assert_eq!(next_proposal_timestamp(u64::MAX, 1, 4, u64::MAX), None);
        }
    }

    mod collision_walk {
        use super::super::advance_collision_timestamp;

        /// `FlowGaps` #2 regression: the UUID-collision walk never advances past
        /// the safety bound.
        #[test]
        fn collision_walk_bounded() {
            assert_eq!(advance_collision_timestamp(100, 102), Some(101));
            assert_eq!(advance_collision_timestamp(101, 102), Some(102));
            assert_eq!(advance_collision_timestamp(102, 102), None);
            assert_eq!(advance_collision_timestamp(u64::MAX, u64::MAX), None);
        }
    }
    mod claim_state_machine {
        use super::super::{BondClaimAction, bond_claim_action, withdrawal_matured};
        use alloy_primitives::U256;

        const DELAY: u64 = 302_400;

        /// Full two-phase transition: unlock -> wait for delay -> payout -> done.
        #[test]
        fn claim_state_machine() {
            let credit = U256::from(1_000);
            let amount = U256::from(1_000);

            // Resolved but not finalized: nothing actionable.
            assert_eq!(
                bond_claim_action(false, false, credit, U256::ZERO, 0, DELAY, 100),
                BondClaimAction::Wait
            );
            // Finalized with credit: phase 1 unlock.
            assert_eq!(
                bond_claim_action(true, false, credit, U256::ZERO, 0, DELAY, 100),
                BondClaimAction::Unlock
            );
            // Unlocked, delay not elapsed: wait.
            assert_eq!(
                bond_claim_action(true, true, U256::ZERO, amount, 100, DELAY, 100 + DELAY - 1),
                BondClaimAction::Wait
            );
            // Delay elapsed at L1 time: phase 2 payout.
            assert_eq!(
                bond_claim_action(true, true, U256::ZERO, amount, 100, DELAY, 100 + DELAY),
                BondClaimAction::Payout
            );
            // Paid out: evict.
            assert_eq!(
                bond_claim_action(true, true, U256::ZERO, U256::ZERO, 0, DELAY, 100 + DELAY),
                BondClaimAction::Done
            );
        }

        /// A finalized game that owes nothing is closed before it can be evicted.
        #[test]
        fn open_game_without_credit_is_closed_before_eviction() {
            assert_eq!(
                bond_claim_action(false, false, U256::ZERO, U256::ZERO, 0, DELAY, 100),
                BondClaimAction::Wait
            );
            assert_eq!(
                bond_claim_action(true, false, U256::ZERO, U256::ZERO, 0, DELAY, 100),
                BondClaimAction::Close
            );
            assert_eq!(
                bond_claim_action(true, true, U256::ZERO, U256::ZERO, 0, DELAY, 100),
                BondClaimAction::Done
            );
        }

        /// The maturity check is against chain time; a zero timestamp means
        /// no withdrawal was recorded.
        #[test]
        fn withdrawal_maturity_uses_chain_time() {
            assert!(!withdrawal_matured(0, DELAY, u64::MAX));
            assert!(!withdrawal_matured(100, DELAY, 100 + DELAY - 1));
            assert!(withdrawal_matured(100, DELAY, 100 + DELAY));
            assert!(!withdrawal_matured(u64::MAX, DELAY, u64::MAX));
        }

        /// Unlock strictly precedes payout. The both-apply state is
        /// on-chain-unreachable for a consistent read (claimCredit zeroes
        /// credit atomically with the withdrawal-recording unlock); the test
        /// pins the branch order that keeps it safe anyway.
        #[test]
        fn unlock_precedes_payout_when_both_apply() {
            assert_eq!(
                bond_claim_action(
                    true,
                    true,
                    U256::from(1_000),
                    U256::from(1_000),
                    100,
                    DELAY,
                    100 + DELAY
                ),
                BondClaimAction::Unlock
            );
        }

        /// Documents the branch order for an on-chain-unreachable state: a
        /// recorded withdrawal implies a prior claimCredit, which required
        /// finality - the function still pays out rather than waiting.
        #[test]
        fn unfinalized_matured_withdrawal_pays_out() {
            assert_eq!(
                bond_claim_action(
                    false,
                    true,
                    U256::ZERO,
                    U256::from(1_000),
                    100,
                    DELAY,
                    100 + DELAY
                ),
                BondClaimAction::Payout
            );
        }
    }

    mod deadline_lag {
        use super::super::{MAX_GAME_DEADLINE_LAG, beyond_deadline_lag};

        /// The walk cutoff is one-sided and exclusive at the boundary.
        #[test]
        fn cutoff_only_fires_behind_the_anchor() {
            let anchor = 1_000_000 + MAX_GAME_DEADLINE_LAG + 1;
            assert!(beyond_deadline_lag(anchor, 1_000_000, MAX_GAME_DEADLINE_LAG));
            assert!(!beyond_deadline_lag(anchor - 1, 1_000_000, MAX_GAME_DEADLINE_LAG));
            assert!(!beyond_deadline_lag(1_000_000, 1_000_000, MAX_GAME_DEADLINE_LAG));
            assert!(!beyond_deadline_lag(
                1_000_000,
                1_000_000 + MAX_GAME_DEADLINE_LAG + 1,
                MAX_GAME_DEADLINE_LAG,
            ));
            assert!(!beyond_deadline_lag(1_000_000, u64::MAX, MAX_GAME_DEADLINE_LAG));
        }
    }

    /// Tests build without a release's injected `GIT_VERSION` and `GIT_COMMIT`,
    /// so the identity reports the unreleased fallbacks.
    #[test]
    fn identity_reports_the_build_version_and_commit() {
        let identity = super::ProposerIdentity::new();
        assert_eq!(identity.version, "0.0.0-dev");
        assert_eq!(identity.commit, "unknown");
    }
}

//! The verification loop: one global timestamp cursor over every chain.

use crate::{
    source::{FrontierBlock, SourceError, SourceProvider, Sources},
    state::{ChainResult, DeniedRecord, Verified, VerifiedResult},
    store::StoreError,
};
use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::{B256, map::HashMap};
use alloy_provider::{Provider, RootProvider};
use kona_genesis::RollupConfig;
use kona_interop::{DependencySet, EnrichedExecutingMessage, MessageGraph, MessageGraphError};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::Duration,
};
use thiserror::Error;
use tracing::{debug, info, warn};

/// How long the loop waits before looking again when a round cannot advance.
const IDLE_INTERVAL: Duration = Duration::from_millis(500);

/// Why a round did not advance the cursor.
#[derive(Debug, Error)]
pub(crate) enum Wait {
    /// A chain has not derived its block at the timestamp yet. `current_l1` is the lowest L1
    /// block the sources read up to that chain are at.
    #[error("chain {chain_id} has no local-safe block at {timestamp} yet")]
    NotLocalSafe { chain_id: u64, timestamp: u64, current_l1: BlockNumHash },
    /// A test paused verification at or before the timestamp.
    #[error("verification is paused at {timestamp}")]
    Paused { timestamp: u64 },
    /// A source has not taken the verifier's epoch on yet: it may still hold blocks it built on
    /// a decision the verifier undid, so nothing it reports is read.
    #[error("chain {chain_id}'s source derives under epoch {applied:?}, not {epoch}")]
    OtherEpoch { chain_id: u64, applied: Option<B256>, epoch: B256 },
    /// A chain's block at the timestamp does not build on its verified block before it: its source
    /// is on another chain, as for a moment during a reorg.
    #[error(
        "chain {chain_id}'s block {block:?} at {timestamp} does not build on the verified {verified:?}"
    )]
    ParentMismatch { chain_id: u64, timestamp: u64, block: BlockNumHash, verified: BlockNumHash },
    /// An L1 block a chain derived from is not canonical on the verifier's L1.
    #[error("L1 inclusion {l1:?} of chain {chain_id} is not on the canonical L1 chain")]
    L1Inconsistent { chain_id: u64, l1: BlockNumHash },
    /// A source or the L1 RPC failed.
    #[error(transparent)]
    Source(#[from] SourceError),
    /// The L1 RPC failed.
    #[error("L1 RPC: {0}")]
    L1(#[from] alloy_provider::transport::TransportError),
    /// Blocks at the timestamp have invalid executing messages, so verification denied them.
    /// Their chains replace them, and the timestamp is verified again.
    #[error("denied blocks at {timestamp}: {reasons}")]
    Denied { timestamp: u64, reasons: String },
    /// A chain's block at the timestamp is denied, and its source has not replaced it yet.
    #[error("chain {chain_id} has not replaced denied block {block:?} at {timestamp} yet")]
    AwaitingReplacement { chain_id: u64, block: BlockNumHash, timestamp: u64 },
    /// A source answered another block, or L1 inclusion, at the timestamp while its messages were
    /// checked, so the check is not trusted to deny anything.
    #[error("chain {chain_id} changed its block at {timestamp} while it was checked")]
    FrontierChanged { chain_id: u64, timestamp: u64 },
    /// The message graph could not be checked at all, which no source can fix.
    #[error("message graph at {timestamp} failed: {reason}")]
    GraphFailed { timestamp: u64, reason: String },
    /// An L1 reorg removed the L1 inclusion of committed results, so the results from `from` on
    /// were deleted and are verified again.
    #[error("L1 inclusion {l1:?} is not canonical any more; rewound the results from {from} on")]
    Rewound { from: u64, l1: BlockNumHash },
    /// A finalized result no longer holds: its L1 inclusion is not canonical, as when L1 reorged
    /// below its finalized head or the L1 RPC serves another chain, or a source's chain does not
    /// build on it. Finality cannot move back, so the verifier stops.
    #[error("the finalized result at {timestamp} no longer holds: {reason}")]
    FinalityViolation { timestamp: u64, reason: String },
    /// The store failed to record a result. The verifier stops rather than answer what it
    /// could not record.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl Wait {
    /// Whether the verifier stops rather than retry.
    const fn is_fatal(&self) -> bool {
        match self {
            Self::Store(_) | Self::FinalityViolation { .. } => true,
            Self::Source(err) => err.is_fatal(),
            _ => false,
        }
    }
}

/// The verifier.
#[derive(Debug)]
pub(crate) struct Verifier {
    sources: Arc<Sources>,
    rollup_configs: HashMap<u64, RollupConfig>,
    dependency_set: DependencySet,
    l1: RootProvider,
    state: Arc<RwLock<Verified>>,
}

impl Verifier {
    pub(crate) fn new(
        sources: Arc<Sources>,
        dependency_set: DependencySet,
        l1: RootProvider,
        state: Arc<RwLock<Verified>>,
    ) -> Self {
        let rollup_configs = sources
            .iter()
            .map(|(&chain_id, source)| (chain_id, source.rollup_config.clone()))
            .collect();
        Self { sources, rollup_configs, dependency_set, l1, state }
    }

    /// Runs the loop until the task is dropped, the store fails, or L1 violates finality.
    ///
    /// A round has no deadline of its own: each request to a source or to L1 has one, so a
    /// hanging RPC fails the round, while a round with many requests, as for a block with many
    /// executing messages, is not cut off for their number. A single request can still take
    /// longer than its deadline, as the first read of a block with very many logs can; the source
    /// node finishes that read and answers the next round's request from it.
    pub(crate) async fn run(self) -> Result<(), Wait> {
        let mut last_wait = None;
        loop {
            match self.round().await {
                Ok(()) => last_wait = None,
                Err(wait) if wait.is_fatal() => {
                    tracing::error!(reason = %wait, "Halting");
                    return Err(wait);
                }
                // Verify the rewound timestamps again right away.
                Err(wait @ Wait::Rewound { .. }) => {
                    warn!(reason = %wait, "Rewound after an L1 reorg");
                    last_wait = None;
                }
                Err(wait) => {
                    let reason = wait.to_string();
                    let changed = last_wait.as_deref() != Some(reason.as_str());
                    match &wait {
                        Wait::NotLocalSafe { .. } | Wait::Paused { .. } => {
                            debug!(%reason, "Waiting")
                        }
                        Wait::OtherEpoch { .. } if changed => {
                            info!(%reason, "Waiting for a source to derive again under the epoch")
                        }
                        Wait::Denied { .. } => {
                            warn!(%reason, "Denied blocks with invalid executing messages")
                        }
                        Wait::AwaitingReplacement { .. } if changed => {
                            info!(%reason, "Waiting for a denied block to be replaced")
                        }
                        Wait::GraphFailed { .. } if changed => {
                            tracing::error!(%reason, "Halting: the message graph cannot be checked")
                        }
                        _ if changed => warn!(%reason, "Round did not advance"),
                        _ => debug!(%reason, "Round did not advance"),
                    }
                    last_wait = Some(reason);
                    tokio::time::sleep(IDLE_INTERVAL).await;
                }
            }
        }
    }

    /// Verifies the next timestamp on every chain, committing it if every chain has its block
    /// local-safe, on the canonical L1 chain, and with valid executing messages.
    ///
    /// A block with an invalid executing message is denied instead, and the timestamp is not
    /// committed. Its chain replaces it with the deposits-only block, and a later round verifies
    /// the timestamp again with the replacement, which can in turn invalidate a block on another
    /// chain that executed a message from the denied block.
    ///
    /// The committed results are checked against L1 after the frontier is read and before it is
    /// used, so a frontier read after an L1 reorg is never committed on top of results from the
    /// old L1 chain.
    ///
    /// The round also moves the L1 block verification is at: on a commit to the lower of the
    /// result's L1 inclusion and the sources' current L1 blocks, and while a chain has not derived
    /// the timestamp to the sources' current L1 blocks, since the timestamp then needs L1 data at
    /// or above them.
    pub(crate) async fn round(&self) -> Result<(), Wait> {
        self.refresh_finalized().await?;
        let (timestamp, pause_at) = {
            let state = self.state.read().expect("state lock");
            (state.next_timestamp(), state.pause_at())
        };
        if pause_at.is_some_and(|pause_at| timestamp >= pause_at) {
            return Err(Wait::Paused { timestamp });
        }

        let frontier = self.read_frontier(timestamp).await;
        // A rewind takes priority over any wait: an L1 reorg often makes the frontier
        // unavailable by moving the sources' local-safe heads back.
        self.rewind_reorged_results().await?;
        if let Err(Wait::NotLocalSafe { current_l1, .. }) = &frontier {
            let mut state = self.state.write().expect("state lock");
            state.set_caught_up();
            state.set_current_l1(*current_l1);
        }
        let (frontier, sources_l1) = frontier?;
        for (&chain_id, at) in &frontier {
            self.check_l1_inclusion(chain_id, at.local_safe.l1_inclusion).await?;
        }
        self.check_parents(timestamp, &frontier)?;
        let invalid = self.check_messages(timestamp, &frontier).await?;
        if !invalid.is_empty() {
            self.confirm_frontier(timestamp, &frontier).await?;
            return Err(self.deny(timestamp, &frontier, invalid)?);
        }

        // A replacement holds only while the denial it replaced holds, so the result's L1
        // inclusion covers the L1 block that denial was decided on.
        let mut l1_inclusion = frontier_l1_inclusion(&frontier);
        let mut chains = BTreeMap::new();
        for (&chain_id, at) in &frontier {
            let at = &at.local_safe;
            let replaced = if self.sources[&chain_id].has_block_at(timestamp) {
                self.replaced_denial(chain_id, at.block).await?
            } else {
                None
            };
            if let Some(denial) = replaced &&
                denial.l1.number > l1_inclusion.number
            {
                l1_inclusion = denial.l1;
            }
            let chain = ChainResult {
                block: at.block,
                output: at.output,
                required_l1: at.l1_inclusion,
                replaced: replaced.map(|denial| denial.output),
            };
            chains.insert(chain_id, chain);
        }
        let result = VerifiedResult { l1_inclusion, chains };
        info!(timestamp, chains = ?result.chains, l1_inclusion = result.l1_inclusion.number, "Verified timestamp");
        let mut state = self.state.write().expect("state lock");
        state.commit(timestamp, result)?;
        let included = state.latest().expect("just committed").1.l1_inclusion;
        state.set_current_l1(lowest([included, sources_l1]));
        Ok(())
    }

    /// The denial of the block `block` of `chain_id` replaced: the denied block at its height
    /// whose denial holds on the canonical L1 chain. Its chain derived that block first and
    /// replaced it because of the denial. A denial decided on L1 blocks a reorg removed is of a
    /// block the chain no longer derives, so `block` did not replace it.
    async fn replaced_denial(
        &self,
        chain_id: u64,
        block: BlockNumHash,
    ) -> Result<Option<DeniedRecord>, Wait> {
        let denials = self.state.read().expect("state lock").denials_at(chain_id, block.number)?;
        let mut replaced: Option<DeniedRecord> = None;
        for denial in denials {
            if denial.block != block &&
                replaced.is_none_or(|replaced| replaced.l1.number < denial.l1.number) &&
                self.is_canonical(denial.l1).await?
            {
                replaced = Some(denial);
            }
        }
        Ok(replaced)
    }

    /// Every chain's local-safe block at `timestamp`, unless one has not derived it yet or its
    /// block there is denied and not replaced yet.
    ///
    /// A source's block is used only if the source derives under the verifier's epoch: before,
    /// it may still hold a block it replaced on a denial the verifier deleted. A denial holds only
    /// on the L1 chain it was decided on; one whose L1 block a reorg removed is deleted with the
    /// results after it, see [`Self::rewind_reorged_results`].
    ///
    /// Also returns the lowest L1 block the sources are at.
    async fn read_frontier(
        &self,
        timestamp: u64,
    ) -> Result<(BTreeMap<u64, FrontierBlock>, BlockNumHash), Wait> {
        let mut frontier = BTreeMap::new();
        let mut current_l1 = None;
        let epoch = self.state.read().expect("state lock").epoch();
        for (&chain_id, source) in self.sources.iter() {
            let at = source.block_at_timestamp(timestamp).await?;
            if at.applied_epoch != Some(epoch) {
                return Err(Wait::OtherEpoch { chain_id, applied: at.applied_epoch, epoch });
            }
            let lowest_l1 = lowest(current_l1.into_iter().chain([at.current_l1]));
            current_l1 = Some(lowest_l1);
            let block = at.block.ok_or(Wait::NotLocalSafe {
                chain_id,
                timestamp,
                current_l1: lowest_l1,
            })?;
            let id = block.local_safe.block;
            if self.state.read().expect("state lock").denial(chain_id, id)?.is_some() {
                return Err(Wait::AwaitingReplacement { chain_id, block: id, timestamp });
            }
            frontier.insert(chain_id, block);
        }
        Ok((frontier, current_l1.expect("at least one chain")))
    }

    /// Moves the finalized head to the latest result whose L1 inclusion is on the finalized L1
    /// chain: at or below the finalized L1 block by number, and the canonical block at its height
    /// by hash. A result whose inclusion was reorged out is not final; the reorg check rewinds
    /// it.
    async fn refresh_finalized(&self) -> Result<(), Wait> {
        let Some(block) = self.l1.get_block_by_number(BlockNumberOrTag::Finalized).await? else {
            return Ok(());
        };
        let finalized_l1 = BlockNumHash { number: block.header.number, hash: block.header.hash };
        let (candidate, known_final) = {
            let state = self.state.read().expect("state lock");
            let candidate = state.latest_included_by(finalized_l1.number)?.filter(|(ts, _)| {
                state.finalized().is_none_or(|(finalized_ts, _)| finalized_ts < ts)
            });
            (candidate, state.finalized().map(|(_, result)| result.l1_inclusion))
        };
        let Some(candidate) = candidate else { return Ok(()) };
        let l1 = candidate.1.l1_inclusion;
        let on_finalized_chain = if Some(l1) == known_final || l1.hash.is_zero() {
            true
        } else if l1.number == finalized_l1.number {
            l1.hash == finalized_l1.hash
        } else {
            // The canonical block at a height below the finalized block is finalized.
            self.is_canonical(l1).await?
        };
        if !on_finalized_chain {
            debug!(
                timestamp = candidate.0,
                ?l1,
                ?finalized_l1,
                "L1 inclusion is not on the finalized L1 chain; not finalizing it"
            );
            return Ok(());
        }
        self.state.write().expect("state lock").set_finalized(candidate);
        Ok(())
    }

    /// Rewinds the committed results and the denials that no longer hold on the canonical L1
    /// chain: from the first result whose L1 inclusion, or the first denial whose L1 block, is
    /// off it.
    ///
    /// L1 inclusions never decrease with the timestamp, and a reorg replaces the L1 chain above
    /// a fork point, so the results off the canonical L1 chain are the ones from the first whose
    /// inclusion is off it: a check of the latest result finds whether there are any, and a
    /// binary search the first. A denial off the canonical chain voids the results from its
    /// timestamp on, which build on the replacement its chain made. The results from the first
    /// timestamp either finds on are deleted with the denials decided on them, in one write that
    /// also changes the epoch if it deletes a denial, and verified again. A finalized result is
    /// never deleted: one whose inclusion is off the canonical chain stops the verifier.
    async fn rewind_reorged_results(&self) -> Result<(), Wait> {
        let (latest, floor) = {
            let state = self.state.read().expect("state lock");
            (state.latest().cloned(), state.first_unfinalized_timestamp())
        };
        let mut from = match latest {
            Some((latest_ts, latest)) if !self.is_canonical(latest.l1_inclusion).await? => {
                if latest_ts < floor {
                    return Err(finality_violation(latest_ts, latest.l1_inclusion));
                }
                Some((self.first_reorged_result(floor, latest_ts).await?, latest.l1_inclusion))
            }
            _ => None,
        };
        let denials = self.state.read().expect("state lock").denials_decided_from(floor)?;
        for denial in denials {
            if from.is_some_and(|(from, _)| denial.timestamp >= from) {
                continue;
            }
            if !self.is_canonical(denial.l1).await? {
                warn!(chain_id = denial.chain_id, block = ?denial.block, timestamp = denial.timestamp, l1 = ?denial.l1, "A denial was decided on an L1 block a reorg removed");
                from = Some((denial.timestamp, denial.l1));
            }
        }
        let Some((from, l1)) = from else { return Ok(()) };
        let mut state = self.state.write().expect("state lock");
        let epoch = state.epoch();
        let (results, denied) = state.rewind(from)?;
        warn!(from, results, denied, reorged = ?l1, epoch_changed = state.epoch() != epoch, "Rewound the results and denials off the canonical L1 chain");
        Err(Wait::Rewound { from, l1 })
    }

    /// The first result in `floor..=latest` whose L1 inclusion is off the canonical L1 chain,
    /// given the latest one is. If it is `floor`, the finalized result before it is checked too.
    async fn first_reorged_result(&self, floor: u64, latest: u64) -> Result<u64, Wait> {
        // The first result off the canonical chain is in `lo..=hi`.
        let (mut lo, mut hi) = (floor, latest);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let result = self
                .state
                .read()
                .expect("state lock")
                .result_at(mid)?
                .ok_or(StoreError::Missing(mid))?;
            if self.is_canonical(result.l1_inclusion).await? {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == floor {
            let finalized = self.state.read().expect("state lock").finalized().cloned();
            if let Some((timestamp, result)) = finalized &&
                !self.is_canonical(result.l1_inclusion).await?
            {
                return Err(finality_violation(timestamp, result.l1_inclusion));
            }
        }
        Ok(lo)
    }

    /// Whether `l1` is the canonical L1 block at its height. Genesis carries no L1 block.
    async fn is_canonical(&self, l1: BlockNumHash) -> Result<bool, Wait> {
        if l1.hash.is_zero() {
            return Ok(true);
        }
        let canonical = self.l1.get_block_by_number(l1.number.into()).await?;
        Ok(canonical.is_some_and(|block| block.header.hash == l1.hash))
    }

    /// Checks that `l1` is the canonical L1 block at its height.
    async fn check_l1_inclusion(&self, chain_id: u64, l1: BlockNumHash) -> Result<(), Wait> {
        if self.is_canonical(l1).await? {
            Ok(())
        } else {
            Err(Wait::L1Inconsistent { chain_id, l1 })
        }
    }

    /// Confirms that every source still reports the `frontier` it was checked at, under the
    /// verifier's epoch: the same block at `timestamp`, from the same L1 block, which is still
    /// canonical. A denial is irreversible for the chain that replaces the block, so a read that
    /// changed while the messages were checked makes the round retry rather than deny.
    async fn confirm_frontier(
        &self,
        timestamp: u64,
        frontier: &BTreeMap<u64, FrontierBlock>,
    ) -> Result<(), Wait> {
        let epoch = self.state.read().expect("state lock").epoch();
        for (&chain_id, at) in frontier {
            let now = self.sources[&chain_id].block_at_timestamp(timestamp).await?;
            if now.applied_epoch != Some(epoch) || now.block.as_ref() != Some(at) {
                return Err(Wait::FrontierChanged { chain_id, timestamp });
            }
            self.check_l1_inclusion(chain_id, at.local_safe.l1_inclusion).await?;
        }
        Ok(())
    }

    /// Records each chain's block at `timestamp` that has an invalid executing message, with the
    /// reason, as denied, durably before the authority answers it.
    fn deny(
        &self,
        timestamp: u64,
        frontier: &BTreeMap<u64, FrontierBlock>,
        invalid: BTreeMap<u64, String>,
    ) -> Result<Wait, StoreError> {
        let state = self.state.read().expect("state lock");
        let l1 = state.next_l1_inclusion(frontier_l1_inclusion(frontier));
        let mut reasons = Vec::with_capacity(invalid.len());
        for (chain_id, reason) in invalid {
            let at = frontier[&chain_id].local_safe;
            warn!(chain_id, timestamp, block = ?at.block, output_root = %at.output.hash(), ?l1, %reason, "Denying a block with an invalid executing message");
            state.deny(&DeniedRecord {
                chain_id,
                block: at.block,
                output: at.output,
                timestamp,
                l1,
            })?;
            reasons.push(format!("chain {chain_id} block {}: {reason}", at.block.number));
        }
        Ok(Wait::Denied { timestamp, reasons: reasons.join("; ") })
    }

    /// Checks that every chain's block at `timestamp` builds on its chain's verified block before
    /// it: a block produced at exactly `timestamp` is its child, and a block carried over from an
    /// earlier timestamp is the verified block itself.
    ///
    /// A block that does not build on the verified one waits, as during a reorg of its source,
    /// unless the verified one is final, which stops the verifier.
    fn check_parents(
        &self,
        timestamp: u64,
        frontier: &BTreeMap<u64, FrontierBlock>,
    ) -> Result<(), Wait> {
        let (previous, finalized) = {
            let state = self.state.read().expect("state lock");
            let previous = state.latest().filter(|(ts, _)| ts + 1 == timestamp).cloned();
            (previous, state.finalized().map(|(ts, _)| *ts))
        };
        let Some((_, previous)) = previous else { return Ok(()) };
        for (&chain_id, at) in frontier {
            let block = at.local_safe.block;
            let verified = previous.chains[&chain_id].block;
            let builds_on_verified = if self.sources[&chain_id].has_block_at(timestamp) {
                verified.number + 1 == block.number && verified.hash == at.parent_hash
            } else {
                verified == block
            };
            if !builds_on_verified {
                return Err(self.parent_mismatch(chain_id, timestamp, block, verified, finalized));
            }
        }
        Ok(())
    }

    /// The wait for chain `chain_id`'s `block` at `timestamp` that does not build on the
    /// `verified` block before it, or the stop if that block is in the `finalized` result.
    fn parent_mismatch(
        &self,
        chain_id: u64,
        timestamp: u64,
        block: BlockNumHash,
        verified: BlockNumHash,
        finalized: Option<u64>,
    ) -> Wait {
        if finalized == Some(timestamp - 1) {
            return Wait::FinalityViolation {
                timestamp: timestamp - 1,
                reason: format!(
                    "chain {chain_id}'s block {block:?} does not build on {verified:?}"
                ),
            };
        }
        Wait::ParentMismatch { chain_id, timestamp, block, verified }
    }

    /// Checks the executing messages of the `frontier` blocks produced at exactly `timestamp`,
    /// with the shared message rules, and returns the chains whose block is invalid, with the
    /// reason. A block carried over from an earlier timestamp was checked there.
    ///
    /// Only a message the rules reject makes a block invalid. A failed read of a block or its
    /// logs that the rules report, including a source answering another block than the one asked
    /// for, retries the round rather than deny anything, even when another chain's message is
    /// invalid. A chain with an invalid message is denied whatever the reads for its other
    /// messages did, unless a source answered faulty data: that stops the verifier before
    /// anything is denied, as none of the source's answers can be trusted.
    async fn check_messages(
        &self,
        timestamp: u64,
        frontier: &BTreeMap<u64, FrontierBlock>,
    ) -> Result<BTreeMap<u64, String>, Wait> {
        let messages: Vec<_> = frontier
            .iter()
            .filter(|&(chain_id, _)| self.sources[chain_id].has_block_at(timestamp))
            .flat_map(|(&chain_id, at)| {
                at.executing_messages.iter().map(move |message| {
                    EnrichedExecutingMessage::new(
                        message.message.clone(),
                        chain_id,
                        timestamp,
                        message.log_index,
                    )
                })
            })
            .collect();
        if messages.is_empty() {
            return Ok(BTreeMap::new());
        }
        let frontier_blocks: HashMap<u64, BlockNumHash> =
            frontier.iter().map(|(&chain_id, at)| (chain_id, at.local_safe.block)).collect();
        let provider = SourceProvider::new(&self.sources, &frontier_blocks, &self.state, &messages);
        let graph = MessageGraph::new(
            messages,
            &provider,
            &self.rollup_configs,
            &self.dependency_set,
            self.dependency_set.get_message_expiry_window(),
        );
        let resolved = graph.resolve().await;
        if let Some(err) = provider.take_faulty() {
            return Err(Wait::Source(err));
        }
        invalid_chains(timestamp, resolved)
    }
}

/// The stop for the finalized result at `timestamp`, whose L1 inclusion `l1` is off the canonical
/// L1 chain.
fn finality_violation(timestamp: u64, l1: BlockNumHash) -> Wait {
    Wait::FinalityViolation {
        timestamp,
        reason: format!("its L1 inclusion {l1:?} is not canonical"),
    }
}

/// The lowest of `blocks` by number.
pub(crate) fn lowest(blocks: impl IntoIterator<Item = BlockNumHash>) -> BlockNumHash {
    blocks.into_iter().min_by_key(|block| block.number).unwrap_or_default()
}

/// The latest L1 block any chain in `frontier` derived its block from.
fn frontier_l1_inclusion(frontier: &BTreeMap<u64, FrontierBlock>) -> BlockNumHash {
    frontier
        .values()
        .map(|at| at.local_safe.l1_inclusion)
        .max_by_key(|l1| l1.number)
        .expect("at least one chain")
}

/// The chains whose block the message rules reject in `resolved`, with the reason, or the wait
/// for a round that could not decide.
fn invalid_chains(
    timestamp: u64,
    resolved: Result<(), MessageGraphError<SourceError>>,
) -> Result<BTreeMap<u64, String>, Wait> {
    match resolved {
        Ok(()) => Ok(BTreeMap::new()),
        Err(MessageGraphError::InvalidMessages(invalid)) => {
            let mut reasons = BTreeMap::new();
            for (chain_id, err) in invalid {
                // A provider failure is reported per message like an invalid one, but it only
                // means the data was not available: retry rather than reject.
                if let MessageGraphError::InteropProviderError(err) = err {
                    return Err(Wait::Source(err));
                }
                reasons.insert(chain_id, err.to_string());
            }
            Ok(reasons)
        }
        // As the proof program does, every block in a cycle of same-timestamp messages is
        // invalid.
        Err(MessageGraphError::CyclicDependency { chain_ids }) => {
            let reason = format!("cyclic dependency among chains {chain_ids:?}");
            Ok(chain_ids.into_iter().map(|chain_id| (chain_id, reason.clone())).collect())
        }
        Err(MessageGraphError::InteropProviderError(err)) => Err(Wait::Source(err)),
        Err(err) => Err(Wait::GraphFailed { timestamp, reason: err.to_string() }),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        source::{ChainSource, LocalSafeAt, by_chain},
        state::tests::chain_result,
    };
    use alloy_consensus::Header;
    use alloy_primitives::{B256, Bytes, Log, keccak256};
    use alloy_rpc_types_eth::{Block, BlockTransactions, Header as RpcHeader};
    use async_trait::async_trait;
    use jsonrpsee::{
        RpcModule,
        core::RpcResult,
        server::{Server, ServerHandle},
        types::ErrorObject,
    };
    use kona_genesis::ChainGenesis;
    use kona_interop::{ChainDependency, ExecutingMessageBuilder, SuperchainBuilder};
    use kona_protocol::OutputRoot;
    use kona_rpc::{
        BlockAtTimestampResponse, BlockRef, DecimalChainId, ExecutingMessageAt,
        ExecutingMessagesAtResponse, InitiatingLog, LocalSafeBlock, LogsAtResponse,
        MAX_EXECUTING_MESSAGES, OutputV0Response, OutputWithRequiredL1, SuperRootApiServer,
        SuperRootAtTimestampResponse,
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    };
    use url::Url;

    pub(crate) const CHAIN_A: u64 = 901;
    pub(crate) const CHAIN_B: u64 = 902;
    pub(crate) const GENESIS_TIME: u64 = 1000;

    /// The L1 block every stubbed chain derived from.
    fn l1_block() -> Header {
        l1_header(5, 0)
    }

    /// L1 block `number` of the fork `fork`: fork 0 is the chain before any reorg.
    fn l1_header(number: u64, fork: u8) -> Header {
        let extra_data = if fork == 0 { Default::default() } else { vec![fork].into() };
        Header { number, extra_data, ..Default::default() }
    }

    pub(crate) fn l1_id(number: u64, fork: u8) -> BlockNumHash {
        BlockNumHash { number, hash: l1_header(number, fork).hash_slow() }
    }

    /// An L1 chain a test can reorg: its canonical block at a height is of fork 1 from the
    /// reorg's fork point on and of fork 0 below it.
    #[derive(Debug, Clone)]
    pub(crate) struct L1Chain(Arc<Mutex<L1ChainState>>);

    #[derive(Debug)]
    pub(crate) struct L1ChainState {
        /// The first height of fork 1, once L1 reorged.
        reorged_from: Option<u64>,
        /// The height of the finalized block.
        finalized: u64,
    }

    impl L1Chain {
        fn new(finalized: u64) -> Self {
            Self(Arc::new(Mutex::new(L1ChainState { reorged_from: None, finalized })))
        }

        pub(crate) fn reorg_from(&self, number: u64) {
            self.0.lock().unwrap().reorged_from = Some(number);
        }

        pub(crate) fn finalize(&self, number: u64) {
            self.0.lock().unwrap().finalized = number;
        }

        fn canonical(&self, number: u64) -> Header {
            let state = self.0.lock().unwrap();
            l1_header(number, u8::from(state.reorged_from.is_some_and(|from| number >= from)))
        }

        /// Serves the chain's `eth_getBlockByNumber`.
        async fn serve(&self) -> (Url, ServerHandle) {
            let chain = self.clone();
            let mut module = RpcModule::new(());
            module
                .register_method("eth_getBlockByNumber", move |params, _, _| {
                    let (tag, _full): (BlockNumberOrTag, bool) = params.parse().unwrap();
                    let number = match tag {
                        BlockNumberOrTag::Number(number) => number,
                        BlockNumberOrTag::Finalized => chain.0.lock().unwrap().finalized,
                        tag => panic!("unexpected L1 block tag {tag}"),
                    };
                    serde_json::to_value(Block::<()>::new(
                        RpcHeader::new(chain.canonical(number)),
                        BlockTransactions::Hashes(vec![]),
                    ))
                    .unwrap()
                })
                .unwrap();
            serve(module).await
        }
    }

    pub(crate) fn l1_inclusion() -> BlockNumHash {
        BlockNumHash { number: 5, hash: l1_block().hash_slow() }
    }

    /// The storage root of the message passer of every block of a stubbed L2 chain.
    const MESSAGE_PASSER_STORAGE_ROOT: B256 = B256::repeat_byte(0x3e);

    /// A block of a stubbed L2 chain at genesis, told apart by `tag`.
    fn l2_genesis_tagged(chain_id: u64, tag: &[u8]) -> Header {
        Header {
            timestamp: GENESIS_TIME,
            extra_data: [&chain_id.to_be_bytes()[..], tag].concat().into(),
            withdrawals_root: Some(MESSAGE_PASSER_STORAGE_ROOT),
            ..Default::default()
        }
    }

    /// The genesis block of a stubbed L2 chain.
    pub(crate) fn l2_genesis(chain_id: u64) -> Header {
        l2_genesis_tagged(chain_id, b"")
    }

    /// Chain B's block at genesis that has an invalid executing message, see
    /// [`invalid_executing_logs`].
    pub(crate) fn invalid_block() -> Header {
        l2_genesis_tagged(CHAIN_B, b"invalid")
    }

    /// Chain B's deposits-only replacement of [`invalid_block`].
    pub(crate) fn replacement_block() -> Header {
        l2_genesis_tagged(CHAIN_B, b"replacement")
    }

    /// A chain's local-safe block at genesis, by header, and the L1 block that made it safe.
    pub(crate) type AtGenesis = Option<(Header, BlockNumHash)>;

    pub(crate) fn at_genesis(header: &Header) -> AtGenesis {
        Some((header.clone(), l1_inclusion()))
    }

    /// The calls each chain's source node received, by chain and method.
    pub(crate) type Calls = Arc<Mutex<BTreeMap<(u64, &'static str), usize>>>;

    /// A source node answering one local-safe block, at genesis, or none. Each request for the
    /// block takes the first of its answers, until only the last one is left. A block's logs, and
    /// the executing messages they declare, are the ones `logs` holds for its hash, or none. It
    /// has the blocks it answered, by hash. A faulty source answers every lookup of logs with
    /// the error of an inconsistent execution layer.
    #[derive(Clone)]
    struct SourceNode {
        chain_id: u64,
        answers: Arc<Mutex<Vec<AtGenesis>>>,
        /// The epoch the source derives under.
        applied: Arc<Mutex<Option<B256>>>,
        logs: Arc<HashMap<B256, Vec<Log>>>,
        headers: Arc<Mutex<HashMap<B256, Header>>>,
        faulty: Arc<AtomicBool>,
        calls: Calls,
    }

    impl SourceNode {
        fn count(&self, method: &'static str) {
            *self.calls.lock().unwrap().entry((self.chain_id, method)).or_default() += 1;
        }

        fn next_answer(&self, timestamp: u64) -> AtGenesis {
            let mut answers = self.answers.lock().unwrap();
            let answer = if answers.len() > 1 { answers.remove(0) } else { answers[0].clone() };
            if let Some((header, _)) = &answer {
                self.headers.lock().unwrap().insert(header.hash_slow(), header.clone());
            }
            answer.filter(|_| timestamp == GENESIS_TIME)
        }

        fn logs(&self, hash: B256) -> &[Log] {
            self.logs.get(&hash).map_or(&[], Vec::as_slice)
        }

        fn executing_messages(&self, hash: B256) -> Vec<ExecutingMessageAt> {
            kona_interop::indexed_executing_messages(self.logs(hash))
                .map(|(log_index, message)| ExecutingMessageAt { log_index, message })
                .collect()
        }
    }

    #[async_trait]
    impl kona_rpc::InteropNodeApiServer for SourceNode {
        async fn applied_epoch(&self) -> RpcResult<Option<B256>> {
            self.count("interop_appliedEpoch");
            Ok(*self.applied.lock().unwrap())
        }

        async fn block_at_timestamp(&self, timestamp: u64) -> RpcResult<BlockAtTimestampResponse> {
            self.count("interop_blockAtTimestamp");
            let block = self.next_answer(timestamp).map(|(header, required_l1)| {
                let hash = header.hash_slow();
                let mut executing_messages = self.executing_messages(hash);
                let executing_message_count = executing_messages.len() as u64;
                executing_messages.truncate(MAX_EXECUTING_MESSAGES);
                LocalSafeBlock {
                    header,
                    message_passer_storage_root: output(hash).bridge_storage_root,
                    required_l1,
                    executing_message_count,
                    executing_messages,
                }
            });
            Ok(BlockAtTimestampResponse {
                applied_epoch: *self.applied.lock().unwrap(),
                current_l1: source_l1(),
                block,
            })
        }

        async fn executing_messages_at(
            &self,
            block_hash: B256,
            from: u64,
            max: u64,
        ) -> RpcResult<ExecutingMessagesAtResponse> {
            self.count("interop_executingMessagesAt");
            let messages = self.executing_messages(block_hash);
            Ok(ExecutingMessagesAtResponse {
                number: 0,
                hash: block_hash,
                executing_message_count: messages.len() as u64,
                executing_messages: messages
                    .into_iter()
                    .skip(from as usize)
                    .take(max as usize)
                    .collect(),
            })
        }

        async fn logs_at(&self, block: BlockRef, indexes: Vec<u32>) -> RpcResult<LogsAtResponse> {
            self.count("interop_logsAt");
            let BlockRef::Hash(hash) = block else {
                return Err(ErrorObject::owned(-32000, "only blocks by hash", None::<()>));
            };
            if self.faulty.load(AtomicOrdering::SeqCst) {
                return Err(ErrorObject::owned(
                    kona_rpc::INCONSISTENT_EXECUTION_LAYER_CODE,
                    "receipts of another block",
                    None::<()>,
                ));
            }
            let Some(header) = self.headers.lock().unwrap().get(&hash).cloned() else {
                return Err(ErrorObject::owned(-32000, "not found", None::<()>));
            };
            let logs = self.logs(hash);
            Ok(LogsAtResponse {
                header,
                log_count: logs.len() as u64,
                logs: indexes
                    .into_iter()
                    .filter_map(|log_index| {
                        let log = logs.get(usize::try_from(log_index).ok()?)?;
                        Some(InitiatingLog {
                            log_index,
                            origin: log.address,
                            payload_hash: kona_interop::payload_hash(log),
                        })
                    })
                    .collect(),
            })
        }
    }

    #[async_trait]
    impl SuperRootApiServer for SourceNode {
        async fn superroot_at_timestamp(
            &self,
            timestamp: alloy_primitives::U64,
        ) -> RpcResult<SuperRootAtTimestampResponse> {
            self.count("superroot_atTimestamp");
            let mut optimistic_at_timestamp = BTreeMap::new();
            if let Some((header, required_l1)) = self.next_answer(timestamp.to()) {
                let hash = header.hash_slow();
                optimistic_at_timestamp.insert(
                    DecimalChainId(self.chain_id),
                    OutputWithRequiredL1 {
                        output: OutputV0Response::from(&output(hash)),
                        output_root: output(hash).hash(),
                        required_l1,
                    },
                );
            }
            Ok(SuperRootAtTimestampResponse {
                current_l1: source_l1(),
                current_safe_timestamp: 0,
                current_local_safe_timestamp: GENESIS_TIME,
                current_finalized_timestamp: 0,
                optimistic_at_timestamp,
                chain_ids: vec![DecimalChainId(self.chain_id)],
                data: None,
            })
        }
    }

    /// The output the stubbed sources report for the block `hash`.
    pub(crate) fn output(hash: B256) -> OutputRoot {
        OutputRoot::from_parts(Header::default().state_root, MESSAGE_PASSER_STORAGE_ROOT, hash)
    }

    /// The L1 block every stubbed source's derivation is at.
    pub(crate) fn source_l1() -> BlockNumHash {
        l1_id(6, 0)
    }

    pub(crate) async fn serve<C: Send + Sync + 'static>(
        module: RpcModule<C>,
    ) -> (Url, ServerHandle) {
        let server = Server::builder().build("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap()).parse().unwrap();
        (url, server.start(module))
    }

    /// The logs of each chain's block built by `superchain`, in block order.
    fn block_logs(superchain: SuperchainBuilder) -> HashMap<u64, Vec<Log>> {
        let (blocks, _, _) = superchain.build();
        blocks
            .into_iter()
            .map(|(chain_id, block)| {
                let logs = block.receipts.iter().flat_map(|receipt| receipt.logs().to_vec());
                (chain_id, logs.collect())
            })
            .collect()
    }

    /// The logs of a block with one executing message, of a message from a chain outside the
    /// dependency set, which is invalid.
    fn invalid_executing_logs() -> Vec<Log> {
        let mut superchain = SuperchainBuilder::new();
        superchain.chain(CHAIN_B).add_executing_message(
            ExecutingMessageBuilder::default()
                .with_origin_chain_id(999)
                .with_origin_timestamp(GENESIS_TIME),
        );
        block_logs(superchain).remove(&CHAIN_B).unwrap()
    }

    pub(crate) fn rollup_config(chain_id: u64) -> RollupConfig {
        let mut config = RollupConfig {
            l2_chain_id: chain_id.into(),
            block_time: 2,
            genesis: ChainGenesis { l2_time: GENESIS_TIME, ..Default::default() },
            ..Default::default()
        };
        config.hardforks.lagoon_time = Some(0);
        config
    }

    /// A verifier over two chains and its stubs.
    pub(crate) struct Fixture {
        pub verifier: Verifier,
        pub state: Arc<RwLock<Verified>>,
        pub sources: Arc<Sources>,
        pub l1: L1Chain,
        /// What each chain's source answers at genesis, by chain.
        answers: BTreeMap<u64, Arc<Mutex<Vec<AtGenesis>>>>,
        /// Whether each chain's source is faulty, by chain.
        faulty: BTreeMap<u64, Arc<AtomicBool>>,
        /// The epoch every source derives under.
        applied: Arc<Mutex<Option<B256>>>,
        calls: Calls,
        _servers: Vec<ServerHandle>,
        pub store_dir: tempfile::TempDir,
    }

    impl Fixture {
        /// Makes chain `chain_id`'s source answer `answer` from now on.
        pub(crate) fn answer(&self, chain_id: u64, answer: AtGenesis) {
            *self.answers[&chain_id].lock().unwrap() = vec![answer];
        }

        /// Makes chain `chain_id`'s source faulty from now on.
        fn make_faulty(&self, chain_id: u64) {
            self.faulty[&chain_id].store(true, AtomicOrdering::SeqCst);
        }

        /// Makes every source take the verifier's current epoch on, as the nodes do after they
        /// derived again.
        pub(crate) fn apply_epoch(&self) {
            *self.applied.lock().unwrap() = Some(self.state.read().unwrap().epoch());
        }

        /// The calls the sources received since the last time, by chain and method.
        fn take_calls(&self) -> BTreeMap<(u64, &'static str), usize> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    /// A verifier over two chains whose source nodes answer `answers` at genesis, with every
    /// block on L1 and with chain B's [`invalid_block`] having an invalid executing message.
    pub(crate) async fn fixture(answers: [Vec<AtGenesis>; 2]) -> Fixture {
        fixture_activating_at(answers, GENESIS_TIME).await
    }

    /// [`fixture`] with interop activating at `activation`.
    pub(crate) async fn fixture_activating_at(
        answers: [Vec<AtGenesis>; 2],
        activation: impl Into<Option<u64>>,
    ) -> Fixture {
        let logs = HashMap::from_iter([(invalid_block().hash_slow(), invalid_executing_logs())]);
        fixture_with_logs(answers, activation, logs).await
    }

    /// [`fixture_activating_at`] with each block's logs the ones `logs` holds for its hash, or
    /// none.
    async fn fixture_with_logs(
        answers: [Vec<AtGenesis>; 2],
        activation: impl Into<Option<u64>>,
        logs: HashMap<B256, Vec<Log>>,
    ) -> Fixture {
        let logs = Arc::new(logs);
        let calls = Calls::default();
        let mut servers = Vec::new();
        let mut sources = Vec::new();
        let mut chain_answers = BTreeMap::new();
        let mut faulty = BTreeMap::new();
        let applied = Arc::new(Mutex::new(None));
        for (chain_id, answers) in [CHAIN_A, CHAIN_B].into_iter().zip(answers) {
            let answers = Arc::new(Mutex::new(answers));
            chain_answers.insert(chain_id, answers.clone());
            let chain_faulty = Arc::new(AtomicBool::new(false));
            faulty.insert(chain_id, chain_faulty.clone());
            let node = SourceNode {
                chain_id,
                answers,
                applied: applied.clone(),
                logs: logs.clone(),
                headers: Arc::default(),
                faulty: chain_faulty,
                calls: calls.clone(),
            };
            let mut module = SuperRootApiServer::into_rpc(node.clone());
            module.merge(kona_rpc::InteropNodeApiServer::into_rpc(node)).unwrap();
            let (url, handle) = serve(module).await;
            servers.push(handle);
            sources.push(ChainSource::connect(rollup_config(chain_id), &url).unwrap());
        }
        let sources = Arc::new(by_chain(sources));
        let dependency_set = DependencySet {
            dependencies: [(CHAIN_A, ChainDependency {}), (CHAIN_B, ChainDependency {})].into(),
            override_message_expiry_window: None,
        };
        let store_dir = tempfile::tempdir().unwrap();
        let state = Arc::new(RwLock::new(open_state(store_dir.path(), activation)));
        *applied.lock().unwrap() = Some(state.read().unwrap().epoch());
        let l1_chain = L1Chain::new(l1_block().number);
        let (l1, l1_handle) = l1_chain.serve().await;
        servers.push(l1_handle);
        Fixture {
            verifier: Verifier::new(
                sources.clone(),
                dependency_set,
                kona_sources::rpc::l1(l1),
                state.clone(),
            ),
            state,
            sources,
            l1: l1_chain,
            answers: chain_answers,
            faulty,
            applied,
            calls,
            _servers: servers,
            store_dir,
        }
    }

    /// The state of the two chains in the store at `dir`.
    pub(crate) fn open_state(
        dir: &std::path::Path,
        activation: impl Into<Option<u64>>,
    ) -> Verified {
        crate::state::tests::open_state(
            dir,
            activation,
            [(CHAIN_A, GENESIS_TIME), (CHAIN_B, GENESIS_TIME)].into(),
        )
    }

    pub(crate) fn chain_a_at_genesis() -> Vec<AtGenesis> {
        vec![at_genesis(&l2_genesis(CHAIN_A))]
    }

    /// A round over blocks without executing messages reads each source once, in one call.
    #[tokio::test]
    async fn a_round_without_messages_reads_each_source_once() {
        let fixture = fixture([chain_a_at_genesis(), vec![at_genesis(&l2_genesis(CHAIN_B))]]).await;

        fixture.verifier.round().await.unwrap();

        assert_eq!(
            fixture.take_calls(),
            BTreeMap::from([
                ((CHAIN_A, "interop_blockAtTimestamp"), 1),
                ((CHAIN_B, "interop_blockAtTimestamp"), 1),
            ])
        );
    }

    /// A round over blocks with executing messages looks each block the messages name up once,
    /// for every log they name in it, here chain A's logs 0 and 1 and chain B's own log 0.
    #[tokio::test]
    async fn a_round_with_messages_looks_each_named_block_up_once() {
        let data = |byte: u8| Bytes::from(vec![byte]);
        let executing = |chain: u64, log_index: u64, byte: u8| {
            ExecutingMessageBuilder::default()
                .with_message_hash(keccak256(data(byte)))
                .with_origin_chain_id(chain)
                .with_origin_log_index(log_index)
                .with_origin_timestamp(GENESIS_TIME)
        };
        let mut superchain = SuperchainBuilder::new();
        superchain.chain(CHAIN_A).add_initiating_message(data(1)).add_initiating_message(data(2));
        superchain
            .chain(CHAIN_B)
            .add_initiating_message(data(3))
            .add_executing_message(executing(CHAIN_A, 0, 1))
            .add_executing_message(executing(CHAIN_A, 1, 2))
            .add_executing_message(executing(CHAIN_B, 0, 3));
        let mut logs = block_logs(superchain);
        let (a, b) = (l2_genesis(CHAIN_A), l2_genesis_tagged(CHAIN_B, b"messages"));
        let fixture = fixture_with_logs(
            [vec![at_genesis(&a)], vec![at_genesis(&b)]],
            GENESIS_TIME,
            HashMap::from_iter([
                (a.hash_slow(), logs.remove(&CHAIN_A).unwrap()),
                (b.hash_slow(), logs.remove(&CHAIN_B).unwrap()),
            ]),
        )
        .await;

        fixture.verifier.round().await.unwrap();

        assert_eq!(fixture.state.read().unwrap().next_timestamp(), GENESIS_TIME + 1);
        assert_eq!(
            fixture.take_calls(),
            BTreeMap::from([
                ((CHAIN_A, "interop_blockAtTimestamp"), 1),
                ((CHAIN_A, "interop_logsAt"), 1),
                ((CHAIN_B, "interop_blockAtTimestamp"), 1),
                ((CHAIN_B, "interop_logsAt"), 1),
            ])
        );
    }

    /// A message naming a log at or beyond its block's log count names no log: its block is
    /// denied, as any block with an invalid message is.
    #[tokio::test]
    async fn a_message_naming_a_log_beyond_its_blocks_log_count_is_denied() {
        let data = Bytes::from(vec![1]);
        let mut superchain = SuperchainBuilder::new();
        superchain.chain(CHAIN_A).add_initiating_message(data.clone());
        superchain.chain(CHAIN_B).add_executing_message(
            ExecutingMessageBuilder::default()
                .with_message_hash(keccak256(&data))
                .with_origin_chain_id(CHAIN_A)
                .with_origin_log_index(1)
                .with_origin_timestamp(GENESIS_TIME),
        );
        let mut logs = block_logs(superchain);
        let (a, b) = (l2_genesis(CHAIN_A), l2_genesis_tagged(CHAIN_B, b"beyond"));
        let fixture = fixture_with_logs(
            [vec![at_genesis(&a)], vec![at_genesis(&b)]],
            GENESIS_TIME,
            HashMap::from_iter([
                (a.hash_slow(), logs.remove(&CHAIN_A).unwrap()),
                (b.hash_slow(), logs.remove(&CHAIN_B).unwrap()),
            ]),
        )
        .await;

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(matches!(wait, Wait::Denied { timestamp: GENESIS_TIME, .. }), "got {wait:?}");
        let denied = fixture.state.read().unwrap().denied_blocks(CHAIN_B, 0).unwrap();
        assert_eq!(
            denied.iter().map(|record| record.block.hash).collect::<Vec<_>>(),
            vec![b.hash_slow()]
        );
    }

    /// A block with more executing messages than one answer carries is verified with all of them,
    /// read in one more call: it is committed if all are valid, and denied for an invalid one on a
    /// later page.
    #[rstest::rstest]
    #[case::all_valid(false)]
    #[case::an_invalid_one_on_a_later_page(true)]
    #[tokio::test]
    async fn a_block_with_more_messages_than_a_page_is_verified_with_all_of_them(
        #[case] last_invalid: bool,
    ) {
        let data = Bytes::from(vec![1]);
        let valid = || {
            ExecutingMessageBuilder::default()
                .with_message_hash(keccak256(&data))
                .with_origin_chain_id(CHAIN_A)
                .with_origin_log_index(0)
                .with_origin_timestamp(GENESIS_TIME)
        };
        let mut superchain = SuperchainBuilder::new();
        superchain.chain(CHAIN_A).add_initiating_message(data.clone());
        let chain_b = superchain.chain(CHAIN_B);
        for _ in 0..MAX_EXECUTING_MESSAGES {
            chain_b.add_executing_message(valid());
        }
        chain_b.add_executing_message(if last_invalid {
            valid().with_origin_chain_id(999)
        } else {
            valid()
        });
        let mut logs = block_logs(superchain);
        let (a, b) = (l2_genesis(CHAIN_A), l2_genesis_tagged(CHAIN_B, b"many"));
        let fixture = fixture_with_logs(
            [vec![at_genesis(&a)], vec![at_genesis(&b)]],
            GENESIS_TIME,
            HashMap::from_iter([
                (a.hash_slow(), logs.remove(&CHAIN_A).unwrap()),
                (b.hash_slow(), logs.remove(&CHAIN_B).unwrap()),
            ]),
        )
        .await;

        let round = fixture.verifier.round().await;

        if last_invalid {
            assert!(
                matches!(round, Err(Wait::Denied { timestamp: GENESIS_TIME, .. })),
                "got {round:?}"
            );
            let denied = fixture.state.read().unwrap().denied_blocks(CHAIN_B, 0).unwrap();
            assert_eq!(
                denied.iter().map(|record| record.block.hash).collect::<Vec<_>>(),
                vec![b.hash_slow()]
            );
            return;
        }
        round.unwrap();
        assert_eq!(fixture.state.read().unwrap().next_timestamp(), GENESIS_TIME + 1);
        assert_eq!(
            fixture.take_calls(),
            BTreeMap::from([
                ((CHAIN_A, "interop_blockAtTimestamp"), 1),
                ((CHAIN_A, "interop_logsAt"), 1),
                ((CHAIN_B, "interop_blockAtTimestamp"), 1),
                ((CHAIN_B, "interop_executingMessagesAt"), 1),
            ])
        );
    }

    /// A timestamp at which every chain's block is local-safe, on L1, and without invalid
    /// messages is committed, and the authority answers its blocks.
    #[tokio::test]
    async fn round_commits_a_timestamp_every_chain_derived() {
        let (a, b) = (l2_genesis(CHAIN_A).hash_slow(), l2_genesis(CHAIN_B).hash_slow());
        let fixture = fixture([chain_a_at_genesis(), vec![at_genesis(&l2_genesis(CHAIN_B))]]).await;

        fixture.verifier.round().await.unwrap();
        // The next round finalizes the result, whose L1 inclusion is the finalized L1 block.
        fixture.verifier.refresh_finalized().await.unwrap();

        let state = fixture.state.read().unwrap();
        assert_eq!(state.next_timestamp(), GENESIS_TIME + 1);
        assert_eq!(
            state.verified_head(CHAIN_B),
            Some(kona_engine::VerifierHead::Verified {
                block: BlockNumHash { number: 0, hash: b },
                timestamp: GENESIS_TIME,
                l1: l1_inclusion(),
            })
        );
        assert_eq!(
            state.finalized_head(CHAIN_A),
            Some(kona_engine::VerifierHead::Verified {
                block: BlockNumHash { number: 0, hash: a },
                timestamp: GENESIS_TIME,
                l1: l1_inclusion(),
            })
        );
    }

    /// The cursor waits while one chain has not derived its block, or derived it from an L1 block
    /// that is not canonical.
    #[rstest::rstest]
    #[case::not_local_safe(None)]
    #[case::not_on_l1(Some((l2_genesis(CHAIN_B), BlockNumHash { number: 5, hash: B256::repeat_byte(0xee) })))]
    #[tokio::test]
    async fn round_waits_for_every_chain(#[case] chain_b: AtGenesis) {
        let not_local_safe = chain_b.is_none();
        let fixture = fixture([chain_a_at_genesis(), vec![chain_b]]).await;

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(
            matches!(
                wait,
                Wait::NotLocalSafe { chain_id: CHAIN_B, .. } |
                    Wait::L1Inconsistent { chain_id: CHAIN_B, .. }
            ),
            "got {wait:?}"
        );
        let state = fixture.state.read().unwrap();
        assert_eq!(state.next_timestamp(), GENESIS_TIME);
        assert_eq!(
            state.verified_head(CHAIN_A),
            Some(kona_engine::VerifierHead::Anchor { timestamp: GENESIS_TIME })
        );
        // Verification caught up with a source that has not derived the timestamp, not with one
        // whose block there is off L1.
        assert_eq!(state.is_caught_up(), not_local_safe);
    }

    /// A block with an invalid executing message is denied with its output root, and the cursor
    /// holds while its source still reports it. Once the source reports another block at the
    /// timestamp, that block is verified like any other and the cursor moves on.
    #[tokio::test]
    async fn round_denies_an_invalid_block_and_verifies_its_replacement() {
        let fixture = fixture([chain_a_at_genesis(), vec![at_genesis(&invalid_block())]]).await;
        let denied = BlockNumHash { number: 0, hash: invalid_block().hash_slow() };

        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Denied { timestamp: GENESIS_TIME, .. }), "got {wait:?}");
        {
            let state = fixture.state.read().unwrap();
            assert_eq!(
                state.denied_blocks(CHAIN_B, 0).unwrap(),
                vec![DeniedRecord {
                    chain_id: CHAIN_B,
                    block: denied,
                    output: output(denied.hash),
                    timestamp: GENESIS_TIME,
                    l1: l1_inclusion(),
                }]
            );
            assert!(state.denied_blocks(CHAIN_A, 0).unwrap().is_empty());
            assert_eq!(state.next_timestamp(), GENESIS_TIME);
        }

        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(
            matches!(wait, Wait::AwaitingReplacement { chain_id: CHAIN_B, block, .. } if block == denied),
            "got {wait:?}"
        );

        let replacement = BlockNumHash { number: 0, hash: replacement_block().hash_slow() };
        fixture.answer(CHAIN_B, at_genesis(&replacement_block()));
        fixture.verifier.round().await.unwrap();

        let state = fixture.state.read().unwrap();
        assert_eq!(state.next_timestamp(), GENESIS_TIME + 1);
        assert_eq!(
            state.verified_head(CHAIN_B),
            Some(kona_engine::VerifierHead::Verified {
                block: replacement,
                timestamp: GENESIS_TIME,
                l1: l1_inclusion(),
            })
        );
        assert_eq!(state.denied_blocks(CHAIN_B, 0).unwrap().len(), 1);
        let result = state.result_at(GENESIS_TIME).unwrap().unwrap();
        assert_eq!(result.chains[&CHAIN_B].replaced, Some(output(denied.hash)));
        assert_eq!(result.chains[&CHAIN_B].output, output(replacement.hash));
        assert_eq!(result.chains[&CHAIN_A].replaced, None);
    }

    /// A block at the height of a denial decided on L1 blocks a reorg removed did not replace
    /// the denied block: the chain no longer derives it.
    #[tokio::test]
    async fn a_block_after_a_reorg_of_a_denial_replaced_nothing() {
        let fixture =
            fixture([chain_a_at_genesis(), vec![Some((invalid_block(), l1_id(6, 0)))]]).await;
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Denied { .. }), "got {wait:?}");

        fixture.l1.reorg_from(6);
        fixture.answer(CHAIN_B, at_genesis(&replacement_block()));
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Rewound { .. }), "got {wait:?}");
        fixture.apply_epoch();
        fixture.verifier.round().await.unwrap();

        let result = fixture.state.read().unwrap().result_at(GENESIS_TIME).unwrap().unwrap();
        assert_eq!(result.chains[&CHAIN_B].replaced, None);
    }

    /// A paused verifier verifies nothing from the pause timestamp on, also once every chain
    /// derived it, and goes on once resumed.
    #[tokio::test]
    async fn a_paused_round_verifies_nothing_until_resumed() {
        let fixture = fixture([chain_a_at_genesis(), vec![at_genesis(&l2_genesis(CHAIN_B))]]).await;
        fixture.state.write().unwrap().set_pause_at(Some(GENESIS_TIME));

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(matches!(wait, Wait::Paused { timestamp: GENESIS_TIME }), "got {wait:?}");
        assert_eq!(fixture.state.read().unwrap().next_timestamp(), GENESIS_TIME);
        assert_eq!(fixture.state.read().unwrap().current_l1(), BlockNumHash::default());
        fixture.state.write().unwrap().set_pause_at(None);
        fixture.verifier.round().await.unwrap();
        assert_eq!(fixture.state.read().unwrap().next_timestamp(), GENESIS_TIME + 1);
    }

    /// Verification is at no L1 block until a round decides it. A commit moves it to the lower of
    /// the result's L1 inclusion and the sources' L1 blocks, a chain that has not derived the next
    /// timestamp to the sources' L1 blocks, and a rewind back to none.
    #[tokio::test]
    async fn rounds_move_the_l1_block_verification_is_at() {
        let fixture = fixture([chain_a_at_genesis(), vec![at_genesis(&l2_genesis(CHAIN_B))]]).await;
        fixture.l1.finalize(0);
        let current_l1 = || fixture.state.read().unwrap().current_l1();
        assert_eq!(current_l1(), BlockNumHash::default());

        fixture.verifier.round().await.unwrap();
        assert_eq!(current_l1(), l1_inclusion(), "the inclusion, below the sources' L1 block");

        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(
            matches!(wait, Wait::NotLocalSafe { timestamp, .. } if timestamp == GENESIS_TIME + 1),
            "got {wait:?}"
        );
        assert_eq!(current_l1(), source_l1());

        fixture.state.write().unwrap().rewind(GENESIS_TIME).unwrap();
        assert_eq!(current_l1(), BlockNumHash::default());
    }

    /// A source that answers another block at the timestamp while its messages are checked, as a
    /// reorg of the source does, denies nothing: the round is retried with what the source
    /// answers then.
    #[tokio::test]
    async fn a_frontier_that_changes_during_the_check_is_not_denied() {
        let fixture = fixture([
            chain_a_at_genesis(),
            vec![at_genesis(&invalid_block()), at_genesis(&replacement_block())],
        ])
        .await;

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(
            matches!(wait, Wait::FrontierChanged { chain_id: CHAIN_B, timestamp: GENESIS_TIME }),
            "got {wait:?}"
        );
        assert!(fixture.state.read().unwrap().denied_blocks(CHAIN_B, 0).unwrap().is_empty());
        fixture.verifier.round().await.unwrap();
        assert_eq!(fixture.state.read().unwrap().next_timestamp(), GENESIS_TIME + 1);
    }

    /// The frontier is confirmed against its sources and the canonical L1 chain before a denial:
    /// an L1 inclusion that is no longer canonical denies nothing.
    #[tokio::test]
    async fn a_frontier_off_the_canonical_l1_chain_is_not_confirmed() {
        let off_l1 = BlockNumHash { number: 5, hash: B256::repeat_byte(0xee) };
        let fixture = fixture([chain_a_at_genesis(), vec![Some((invalid_block(), off_l1))]]).await;
        let (frontier, _) = fixture.verifier.read_frontier(GENESIS_TIME).await.unwrap();

        let wait = fixture.verifier.confirm_frontier(GENESIS_TIME, &frontier).await.unwrap_err();

        assert!(matches!(wait, Wait::L1Inconsistent { chain_id: CHAIN_B, .. }), "got {wait:?}");
    }

    /// A failed read is never a reason to deny: when any message could not be checked, the
    /// round is retried even though another chain's message is invalid.
    #[test]
    fn a_failed_read_among_invalid_messages_retries_the_round() {
        let invalid = HashMap::from_iter([
            (CHAIN_A, MessageGraphError::ChainNotInDependencySet(999)),
            (
                CHAIN_B,
                MessageGraphError::InteropProviderError(SourceError::WrongBlock {
                    requested: BlockRef::Hash(B256::repeat_byte(1)),
                    actual: BlockNumHash { number: 0, hash: B256::repeat_byte(2) },
                }),
            ),
        ]);

        let decided =
            invalid_chains(GENESIS_TIME, Err(MessageGraphError::InvalidMessages(invalid)));

        assert!(
            matches!(decided, Err(Wait::Source(SourceError::WrongBlock { .. }))),
            "got {decided:?}"
        );
    }

    /// A source that answers faulty data while the messages are checked stops the verifier before
    /// anything is denied, even when the message graph reports another, invalid message of the
    /// same chain instead: here chain B's message from a chain outside the dependency set, which
    /// is checked after its message from chain A.
    #[tokio::test]
    async fn a_faulty_source_among_invalid_messages_stops_the_verifier() {
        let from = |chain: u64| {
            ExecutingMessageBuilder::default()
                .with_origin_chain_id(chain)
                .with_origin_timestamp(GENESIS_TIME)
        };
        let mut superchain = SuperchainBuilder::new();
        superchain
            .chain(CHAIN_B)
            .add_executing_message(from(CHAIN_A))
            .add_executing_message(from(999));
        let block = l2_genesis_tagged(CHAIN_B, b"faulty lookup");
        let logs = HashMap::from_iter([(
            block.hash_slow(),
            block_logs(superchain).remove(&CHAIN_B).unwrap(),
        )]);
        let fixture =
            fixture_with_logs([chain_a_at_genesis(), vec![at_genesis(&block)]], GENESIS_TIME, logs)
                .await;
        fixture.make_faulty(CHAIN_A);

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(
            matches!(wait, Wait::Source(SourceError::InconsistentExecutionLayer(_))),
            "got {wait:?}"
        );
        assert!(wait.is_fatal());
        assert_eq!(fixture.state.read().unwrap().denied_blocks(CHAIN_B, 0).unwrap(), vec![]);
    }

    /// A verifier over two chains whose state holds a result at each timestamp from genesis, of
    /// L1 inclusion `inclusions[i]` on fork 0 at `GENESIS_TIME + i`, and with a denial decided at
    /// each of `denials`. Nothing on L1 is finalized.
    async fn fixture_with_results(inclusions: &[u64], denials: &[u64]) -> Fixture {
        let fixture = fixture([chain_a_at_genesis(), vec![at_genesis(&l2_genesis(CHAIN_B))]]).await;
        fixture.l1.finalize(0);
        {
            let mut state = fixture.state.write().unwrap();
            for (i, &l1) in inclusions.iter().enumerate() {
                let block = BlockNumHash { number: i as u64, hash: B256::with_last_byte(i as u8) };
                let result = VerifiedResult {
                    l1_inclusion: l1_id(l1, 0),
                    chains: [(CHAIN_A, chain_result(block)), (CHAIN_B, chain_result(block))].into(),
                };
                state.commit(GENESIS_TIME + i as u64, result).unwrap();
            }
            for &timestamp in denials {
                state.deny(&denied_at(timestamp)).unwrap();
            }
        }
        fixture
    }

    fn denied_at(timestamp: u64) -> DeniedRecord {
        DeniedRecord {
            chain_id: CHAIN_B,
            block: BlockNumHash { number: timestamp - GENESIS_TIME, hash: B256::repeat_byte(0xdd) },
            output: output(B256::repeat_byte(0xdd)),
            timestamp,
            l1: l1_id(4, 0),
        }
    }

    fn finalized_timestamp(fixture: &Fixture) -> Option<u64> {
        fixture.state.read().unwrap().finalized().map(|(ts, _)| *ts)
    }

    /// An L1 reorg that removes the L1 inclusion of committed results rewinds them, from the
    /// first one on the reorged blocks, with the denials decided on them, and keeps the earlier
    /// ones and the finalized head.
    #[tokio::test]
    async fn a_reorged_l1_inclusion_rewinds_the_results_on_it() {
        let fixture =
            fixture_with_results(&[4, 4, 5, 6, 6, 7], &[GENESIS_TIME + 1, GENESIS_TIME + 4]).await;
        fixture.l1.finalize(4);
        fixture.verifier.refresh_finalized().await.unwrap();
        assert_eq!(finalized_timestamp(&fixture), Some(GENESIS_TIME + 1));
        fixture.verifier.rewind_reorged_results().await.unwrap();

        fixture.l1.reorg_from(6);
        let wait = fixture.verifier.rewind_reorged_results().await.unwrap_err();

        assert!(
            matches!(wait, Wait::Rewound { from, .. } if from == GENESIS_TIME + 3),
            "got {wait:?}"
        );
        {
            let state = fixture.state.read().unwrap();
            assert_eq!(state.next_timestamp(), GENESIS_TIME + 3);
            assert_eq!(state.denied_blocks(CHAIN_B, 0).unwrap(), vec![denied_at(GENESIS_TIME + 1)]);
        }
        assert_eq!(finalized_timestamp(&fixture), Some(GENESIS_TIME + 1));
        fixture.verifier.rewind_reorged_results().await.unwrap();
    }

    /// The rewind takes priority over waiting for a frontier the reorg made unavailable, and the
    /// timestamps are verified again on the new L1 chain.
    #[tokio::test]
    async fn a_round_rewinds_before_it_waits() {
        let fixture = fixture_with_results(&[6], &[]).await;
        fixture.l1.reorg_from(6);

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(matches!(wait, Wait::Rewound { from: GENESIS_TIME, .. }), "got {wait:?}");
        fixture.verifier.round().await.unwrap();
        let state = fixture.state.read().unwrap();
        assert_eq!(state.next_timestamp(), GENESIS_TIME + 1);
        assert_eq!(state.latest().unwrap().1.l1_inclusion, l1_inclusion());
    }

    /// A reorg of the finalized result's L1 inclusion stops the verifier rather than rewind
    /// finality.
    #[rstest::rstest]
    #[case::below_later_results(&[4, 5, 6])]
    #[case::of_the_latest_result(&[4, 5])]
    #[tokio::test]
    async fn a_reorg_below_the_finalized_result_halts(#[case] inclusions: &[u64]) {
        let fixture = fixture_with_results(inclusions, &[]).await;
        fixture.l1.finalize(5);
        fixture.verifier.refresh_finalized().await.unwrap();
        assert_eq!(finalized_timestamp(&fixture), Some(GENESIS_TIME + 1));
        fixture.l1.reorg_from(5);

        let wait = fixture.verifier.rewind_reorged_results().await.unwrap_err();

        assert!(
            matches!(wait, Wait::FinalityViolation { timestamp, .. } if timestamp == GENESIS_TIME + 1),
            "got {wait:?}"
        );
        assert!(wait.is_fatal());
        assert_eq!(
            fixture.state.read().unwrap().next_timestamp(),
            GENESIS_TIME + inclusions.len() as u64
        );
    }

    /// A result is finalized only if its L1 inclusion is on the finalized L1 chain: at or below
    /// the finalized L1 block by number is not enough.
    #[rstest::rstest]
    #[case::at_the_finalized_height(7)]
    #[case::below_the_finalized_height(8)]
    #[tokio::test]
    async fn finality_needs_the_l1_inclusion_on_the_finalized_chain(#[case] finalized: u64) {
        let fixture = fixture_with_results(&[5, 6, 7], &[]).await;
        fixture.l1.reorg_from(6);
        fixture.l1.finalize(finalized);

        fixture.verifier.refresh_finalized().await.unwrap();
        assert_eq!(finalized_timestamp(&fixture), None);

        // Once the reorged results are rewound, the one before them is final.
        fixture.verifier.rewind_reorged_results().await.unwrap_err();
        fixture.verifier.refresh_finalized().await.unwrap();
        assert_eq!(finalized_timestamp(&fixture), Some(GENESIS_TIME));
    }

    /// A rewind deletes a denial decided on the reorged L1 data with the results, so a source that
    /// derives the denied block again on the new L1 chain has it checked, and denied, again.
    #[tokio::test]
    async fn a_denial_a_reorg_rewound_is_decided_again() {
        let invalid = invalid_block().hash_slow();
        let fixture =
            fixture([chain_a_at_genesis(), vec![Some((invalid_block(), l1_id(6, 0)))]]).await;
        let denied = || fixture.state.read().unwrap().denied_blocks(CHAIN_B, 0).unwrap();
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Denied { .. }), "got {wait:?}");
        fixture.answer(CHAIN_B, Some((replacement_block(), l1_id(6, 0))));
        fixture.verifier.round().await.unwrap();

        // L1 reorgs out the block both the denial and the replacement were derived from, and the
        // source derives the invalid block again from an earlier one.
        fixture.l1.reorg_from(6);
        fixture.answer(CHAIN_B, at_genesis(&invalid_block()));
        let epoch = fixture.state.read().unwrap().epoch();
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Rewound { from: GENESIS_TIME, .. }), "got {wait:?}");
        assert_eq!(denied(), vec![]);
        assert_ne!(fixture.state.read().unwrap().epoch(), epoch, "the rewind deleted a denial");

        // Nothing is read from a source before it derives again under the new epoch.
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::OtherEpoch { chain_id: CHAIN_A, .. }), "got {wait:?}");
        fixture.apply_epoch();
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Denied { timestamp: GENESIS_TIME, .. }), "got {wait:?}");
        assert_eq!(
            denied().iter().map(|record| record.block.hash).collect::<Vec<_>>(),
            vec![invalid]
        );
    }

    /// A denial holds only on the L1 chain it was decided on: while its L1 block is canonical
    /// the round waits for the replacement, and once a reorg removed that block, even with every
    /// committed result still canonical, the denial is deleted with a new epoch, and once the
    /// sources derive under it the block is checked, and here denied, again, on the new L1
    /// chain.
    #[tokio::test]
    async fn a_denial_decided_on_a_reorged_l1_block_is_decided_again() {
        let invalid = invalid_block().hash_slow();
        let fixture =
            fixture([chain_a_at_genesis(), vec![Some((invalid_block(), l1_id(6, 0)))]]).await;
        let denials = || fixture.state.read().unwrap().denied_blocks(CHAIN_B, 0).unwrap();
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Denied { .. }), "got {wait:?}");
        assert_eq!(denials()[0].l1, l1_id(6, 0), "decided on the frontier's L1 inclusion");
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::AwaitingReplacement { .. }), "got {wait:?}");

        fixture.l1.reorg_from(6);
        fixture.answer(CHAIN_B, at_genesis(&invalid_block()));
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Rewound { from: GENESIS_TIME, .. }), "got {wait:?}");
        assert_eq!(denials(), vec![]);
        fixture.apply_epoch();
        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(matches!(wait, Wait::Denied { timestamp: GENESIS_TIME, .. }), "got {wait:?}");
        let records = denials();
        assert_eq!(records.len(), 1);
        assert_eq!((records[0].block.hash, records[0].l1), (invalid, l1_inclusion()));
    }

    /// A chain's block that is not its verified block before it, here one carried over a
    /// timestamp without a block of its own, waits, unless that verified block is final, which
    /// stops the verifier.
    #[tokio::test]
    async fn a_block_off_the_verified_chain_waits_unless_the_verified_one_is_final() {
        let fixture = fixture_with_results(&[5], &[]).await;
        let block = BlockNumHash { number: 0, hash: l2_genesis(CHAIN_A).hash_slow() };
        let frontier = BTreeMap::from([(
            CHAIN_A,
            FrontierBlock {
                local_safe: LocalSafeAt {
                    block,
                    l1_inclusion: l1_inclusion(),
                    output: output(block.hash),
                },
                parent_hash: B256::ZERO,
                executing_messages: vec![],
            },
        )]);

        let wait = fixture.verifier.check_parents(GENESIS_TIME + 1, &frontier).unwrap_err();
        assert!(
            matches!(wait, Wait::ParentMismatch { chain_id: CHAIN_A, .. }) && !wait.is_fatal(),
            "got {wait:?}"
        );

        fixture.l1.finalize(5);
        fixture.verifier.refresh_finalized().await.unwrap();
        let wait = fixture.verifier.check_parents(GENESIS_TIME + 1, &frontier).unwrap_err();
        assert!(
            matches!(wait, Wait::FinalityViolation { timestamp: GENESIS_TIME, .. }),
            "got {wait:?}"
        );
    }

    /// The hazard the epoch closes. The denial is decided on L1 block 6, the replacement is
    /// derived from L1 block 5. An L1 reorg removes block 6 but keeps block 5, so the replacement
    /// is still on the canonical L1 chain, but no canonical denial stands behind it any more: the
    /// chain may derive the denied block again. The result with the replacement depends on the
    /// denial, so it is not final before block 6 is, and is deleted with the denial; the verifier
    /// then verifies nothing more of the chain while its source has not derived again under the
    /// new epoch, although the source still serves the replacement.
    #[tokio::test]
    async fn a_replacement_whose_denial_was_reorged_out_is_not_verified() {
        let replacement = replacement_block().hash_slow();
        let fixture =
            fixture([chain_a_at_genesis(), vec![Some((invalid_block(), l1_id(6, 0)))]]).await;
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::Denied { .. }), "got {wait:?}");
        fixture.answer(CHAIN_B, at_genesis(&replacement_block()));
        fixture.verifier.round().await.unwrap();
        let verified_replacement = || {
            fixture
                .state
                .read()
                .unwrap()
                .result_at(GENESIS_TIME)
                .unwrap()
                .is_some_and(|result| result.chains[&CHAIN_B].block.hash == replacement)
        };
        assert!(verified_replacement());

        fixture.l1.reorg_from(6);
        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(matches!(wait, Wait::Rewound { from: GENESIS_TIME, .. }), "got {wait:?}");
        assert!(!verified_replacement(), "the result built on the replacement is deleted");
        let wait = fixture.verifier.round().await.unwrap_err();
        assert!(matches!(wait, Wait::OtherEpoch { .. }), "got {wait:?}");
        assert!(!verified_replacement(), "the replacement is not verified again");
    }

    /// A rewind that deletes no denial keeps the epoch, so the sources are read on at once.
    #[tokio::test]
    async fn a_rewind_without_a_denial_keeps_the_epoch() {
        let fixture = fixture_with_results(&[6], &[]).await;
        let epoch = fixture.state.read().unwrap().epoch();
        fixture.l1.reorg_from(6);

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(matches!(wait, Wait::Rewound { .. }), "got {wait:?}");
        assert_eq!(fixture.state.read().unwrap().epoch(), epoch);
        fixture.verifier.round().await.unwrap();
    }

    /// A source on another epoch, or none, is not read, also when everything else would commit.
    #[rstest::rstest]
    #[case::none(None)]
    #[case::another(Some(B256::repeat_byte(0xab)))]
    #[tokio::test]
    async fn a_source_on_another_epoch_is_not_read(#[case] applied: Option<B256>) {
        let fixture = fixture([chain_a_at_genesis(), vec![at_genesis(&l2_genesis(CHAIN_B))]]).await;
        *fixture.applied.lock().unwrap() = applied;

        let wait = fixture.verifier.round().await.unwrap_err();

        assert!(
            matches!(wait, Wait::OtherEpoch { chain_id: CHAIN_A, applied: a, .. } if a == applied),
            "got {wait:?}"
        );
        assert_eq!(fixture.state.read().unwrap().next_timestamp(), GENESIS_TIME);
        fixture.apply_epoch();
        fixture.verifier.round().await.unwrap();
    }
}

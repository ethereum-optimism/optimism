//! Transaction execution caching for flashblock building.
//!
//! When flashblocks arrive incrementally, each new flashblock triggers a rebuild of pending
//! state from all transactions in the sequence. Without caching, this means re-reading
//! state from disk for accounts/storage that were already loaded in previous builds.
//!
//! # Approach
//!
//! This module caches the cumulative bundle state from previous executions. When the next
//! flashblock arrives, if its transaction list is a continuation of the cached list, the
//! cached bundle can be used as a **prestate** for the State builder. This avoids redundant
//! disk reads for accounts/storage that were already modified.
//!
//! **Important**: Prefix transaction skipping is only safe when the incoming transaction list
//! fully extends the cached list. In that case, callers can execute only the uncached suffix
//! and stitch in the cached prefix receipts/metadata.
//!
//! The cache stores:
//! - Ordered list of executed transaction hashes (for prefix matching)
//! - Cumulative bundle state after all cached transactions (used as prestate)
//! - Cumulative receipts for all cached transactions (for future optimization)
//! - Block-level execution metadata for cached transactions (gas/requests)
//!
//! # Example
//!
//! ```text
//! Flashblock 0: txs [A, B]
//!   -> Execute A, B from scratch (cold state reads)
//!   -> Cache: txs=[A,B], bundle=state_after_AB
//!
//! Flashblock 1: txs [A, B, C]
//!   -> Prefix [A, B] matches cache
//!   -> Use cached bundle as prestate (warm state)
//!   -> Execute A, B, C (A, B hit prestate cache, faster)
//!   -> Cache: txs=[A,B,C], bundle=state_after_ABC
//!
//! Flashblock 2 (reorg): txs [A, D, E]
//!   -> Prefix [A] matches, but tx[1]=D != B
//!   -> Cached prestate may be partially useful, but diverges
//!   -> Execute A, D, E
//! ```

use alloy_eips::eip7685::Requests;
use alloy_primitives::B256;
use op_alloy_consensus::SDMGasEntry;
use reth_primitives_traits::NodePrimitives;
use reth_revm::db::BundleState;
use tracing::trace;

/// Cached block-level execution metadata for the stored transaction prefix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CachedExecutionMeta {
    /// EIP-7685 requests emitted while executing the cached prefix.
    pub requests: Requests,
    /// Total gas used by the cached prefix.
    pub gas_used: u64,
    /// Total blob/DA gas used by the cached prefix.
    pub blob_gas_used: u64,
    /// Post-exec refund entries applied while executing the cached prefix: empty when it ran
    /// without a 0x7D. Refunds settle into the prefix's receipts and balances, so the prefix is
    /// only reusable by a build whose entries for the same indexes are identical.
    pub post_exec_entries: Vec<SDMGasEntry>,
}

/// Resumable cached state plus execution metadata for the cached prefix.
pub(crate) type ResumableStateWithExecutionMeta<'a, N> =
    (&'a BundleState, &'a [<N as NodePrimitives>::Receipt], &'a Requests, u64, u64, usize);

/// Cache of transaction execution results for a single block.
///
/// Stores cumulative execution state that can be used as a prestate to avoid
/// redundant disk reads when re-executing transactions. The cached bundle provides
/// warm state for accounts/storage already loaded, improving execution performance.
///
/// **Note**: This cache does NOT skip transaction execution - all transactions must
/// still be executed to populate the block body. The cache only optimizes state reads.
///
/// The cache is invalidated when:
/// - A new block starts (different block number)
/// - Parent hash changes for parent-scoped lookups
/// - A reorg is detected (transaction list diverges from cached prefix)
#[derive(Debug)]
pub(crate) struct TransactionCache<N: NodePrimitives> {
    /// Block number this cache is valid for.
    block_number: u64,
    /// Parent hash this cache is valid for.
    cached_parent_hash: Option<B256>,
    /// Ordered list of transaction hashes that have been executed.
    executed_tx_hashes: Vec<B256>,
    /// Cumulative bundle state after executing all cached transactions.
    cumulative_bundle: BundleState,
    /// Receipts for all cached transactions, in execution order.
    receipts: Vec<N::Receipt>,
    /// Cached block-level execution metadata.
    execution_meta: CachedExecutionMeta,
}

impl<N: NodePrimitives> Default for TransactionCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<N: NodePrimitives> TransactionCache<N> {
    /// Creates a new empty transaction cache.
    pub(crate) fn new() -> Self {
        Self {
            block_number: 0,
            cached_parent_hash: None,
            executed_tx_hashes: Vec::new(),
            cumulative_bundle: BundleState::default(),
            receipts: Vec::new(),
            execution_meta: CachedExecutionMeta::default(),
        }
    }

    /// Checks if this cache is valid for the given block number and parent hash.
    pub(crate) fn is_valid_for_block_parent(&self, block_number: u64, parent_hash: B256) -> bool {
        self.block_number == block_number && self.cached_parent_hash == Some(parent_hash)
    }

    /// Returns true if the cache is empty.
    pub(crate) const fn is_empty(&self) -> bool {
        self.executed_tx_hashes.is_empty()
    }

    /// Computes the length of the matching prefix between cached transactions
    /// and the provided transaction hashes.
    ///
    /// Returns the number of transactions that can be skipped because they
    /// match the cached execution results.
    pub(crate) fn matching_prefix_len(&self, tx_hashes: &[B256]) -> usize {
        self.executed_tx_hashes
            .iter()
            .zip(tx_hashes.iter())
            .take_while(|(cached, incoming)| cached == incoming)
            .count()
    }

    /// Returns cached state and execution metadata for resuming execution if the incoming
    /// transactions have a matching prefix with the cache and the parent hash matches.
    ///
    /// `post_exec_entries` are the refund entries the incoming build applies (empty without a
    /// 0x7D). Its entries for the cached prefix's indexes must equal the ones the prefix ran with:
    /// the sequencer restates the 0x7D every subblock and nothing in the protocol stops it from
    /// revising a refund for an already-streamed transaction.
    ///
    /// Returns `Some((bundle, receipts, requests, gas_used, blob_gas_used, skip_count))` if
    /// there's a non-empty matching prefix, the full cache matches the incoming prefix, the
    /// refund entries for that prefix match, and the `(block_number, parent_hash)` tuple matches
    /// the cached scope.
    pub(crate) fn get_resumable_state_with_execution_meta_for_parent(
        &self,
        block_number: u64,
        parent_hash: B256,
        tx_hashes: &[B256],
        post_exec_entries: &[SDMGasEntry],
    ) -> Option<ResumableStateWithExecutionMeta<'_, N>> {
        if !self.is_valid_for_block_parent(block_number, parent_hash) || self.is_empty() {
            return None;
        }

        let prefix_len = self.matching_prefix_len(tx_hashes);
        if prefix_len == 0 {
            return None;
        }

        let prefix_entries =
            post_exec_entries.iter().take_while(|entry| entry.index < prefix_len as u64);
        if !prefix_entries.clone().eq(self.execution_meta.post_exec_entries.iter()) {
            trace!(
                target: "flashblocks",
                block_number,
                prefix_len,
                cached_entries = self.execution_meta.post_exec_entries.len(),
                incoming_prefix_entries = prefix_entries.count(),
                "Cached prefix ran with different post-exec refunds, re-executing from scratch"
            );
            return None;
        }

        (prefix_len == self.executed_tx_hashes.len()).then_some((
            &self.cumulative_bundle,
            self.receipts.as_slice(),
            &self.execution_meta.requests,
            self.execution_meta.gas_used,
            self.execution_meta.blob_gas_used,
            prefix_len,
        ))
    }

    /// Updates the cache with new execution results and block-level metadata, scoped to the
    /// provided parent hash.
    pub(crate) fn update_with_execution_meta_for_parent(
        &mut self,
        block_number: u64,
        parent_hash: B256,
        tx_hashes: Vec<B256>,
        bundle: BundleState,
        receipts: Vec<N::Receipt>,
        execution_meta: CachedExecutionMeta,
    ) {
        self.block_number = block_number;
        self.cached_parent_hash = Some(parent_hash);
        self.executed_tx_hashes = tx_hashes;
        self.cumulative_bundle = bundle;
        self.receipts = receipts;
        self.execution_meta = execution_meta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use op_alloy_consensus::OpReceipt;
    use reth_optimism_primitives::OpPrimitives;

    type TestCache = TransactionCache<OpPrimitives>;

    const BLOCK: u64 = 100;
    const PARENT: B256 = B256::repeat_byte(0x11);

    /// Caches `tx_hashes` for `(BLOCK, PARENT)` without execution metadata.
    fn update(cache: &mut TestCache, tx_hashes: Vec<B256>, receipts: Vec<OpReceipt>) {
        cache.update_with_execution_meta_for_parent(
            BLOCK,
            PARENT,
            tx_hashes,
            BundleState::default(),
            receipts,
            CachedExecutionMeta::default(),
        );
    }

    /// Looks up resumable state for `(block_number, PARENT)` without post-exec entries.
    fn resumable<'a>(
        cache: &'a TestCache,
        block_number: u64,
        tx_hashes: &[B256],
    ) -> Option<ResumableStateWithExecutionMeta<'a, OpPrimitives>> {
        cache.get_resumable_state_with_execution_meta_for_parent(
            block_number,
            PARENT,
            tx_hashes,
            &[],
        )
    }

    /// Returns the skip count of a resumable lookup for `(block_number, PARENT)`.
    fn skip(cache: &TestCache, block_number: u64, tx_hashes: &[B256]) -> Option<usize> {
        resumable(cache, block_number, tx_hashes).map(|(.., skip_count)| skip_count)
    }

    #[test]
    fn test_cache_scope_validation() {
        let mut cache = TestCache::new();
        assert!(!cache.is_valid_for_block_parent(BLOCK, PARENT));

        update(&mut cache, vec![B256::repeat_byte(0xAA)], vec![]);
        assert!(cache.is_valid_for_block_parent(BLOCK, PARENT));
        assert!(!cache.is_valid_for_block_parent(BLOCK + 1, PARENT));
        assert!(!cache.is_valid_for_block_parent(BLOCK, B256::repeat_byte(0x22)));
    }

    #[test]
    fn test_matching_prefix_len() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let tx_c = B256::repeat_byte(0xCC);
        let tx_d = B256::repeat_byte(0xDD);

        // Update cache with [A, B]
        update(&mut cache, vec![tx_a, tx_b], vec![]);

        // Full match
        assert_eq!(cache.matching_prefix_len(&[tx_a, tx_b]), 2);

        // Continuation
        assert_eq!(cache.matching_prefix_len(&[tx_a, tx_b, tx_c]), 2);

        // Partial match (reorg at position 1)
        assert_eq!(cache.matching_prefix_len(&[tx_a, tx_d, tx_c]), 1);

        // No match (reorg at position 0)
        assert_eq!(cache.matching_prefix_len(&[tx_d, tx_b, tx_c]), 0);

        // Empty incoming
        assert_eq!(cache.matching_prefix_len(&[]), 0);
    }

    #[test]
    fn test_get_resumable_state() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let tx_c = B256::repeat_byte(0xCC);

        // Empty cache returns None
        assert_eq!(skip(&cache, BLOCK, &[tx_a, tx_b]), None);

        // Update cache with [A, B]
        update(&mut cache, vec![tx_a, tx_b], vec![]);

        // Wrong block number returns None
        assert_eq!(skip(&cache, BLOCK + 1, &[tx_a, tx_b]), None);

        // Exact match returns state
        assert_eq!(skip(&cache, BLOCK, &[tx_a, tx_b]), Some(2));

        // Continuation returns state (can skip cached txs)
        assert_eq!(skip(&cache, BLOCK, &[tx_a, tx_b, tx_c]), Some(2));

        // Partial match (reorg) returns None - can't use partial cache
        assert_eq!(skip(&cache, BLOCK, &[tx_a, tx_c]), None);
    }

    // ==================== E2E Cache Reuse Scenario Tests ====================

    /// Tests the complete E2E cache scenario: fb0 [A,B] → fb1 [A,B,C]
    /// Verifies that cached bundle can be used as prestate for the continuation.
    #[test]
    fn test_e2e_cache_reuse_continuation_scenario() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let tx_c = B256::repeat_byte(0xCC);

        // Simulate fb0: execute [A, B] from scratch
        let fb0_txs = vec![tx_a, tx_b];
        assert!(resumable(&cache, BLOCK, &fb0_txs).is_none());

        // After fb0 execution, update cache
        update(&mut cache, fb0_txs, vec![]);
        assert_eq!(cache.executed_tx_hashes.len(), 2);

        // Simulate fb1: [A, B, C] - should resume from cached state
        let fb1_txs = vec![tx_a, tx_b, tx_c];
        let (bundle, receipts, .., skip) =
            resumable(&cache, BLOCK, &fb1_txs).expect("fb1 resumes from the cache");

        // skip=2 indicates 2 txs are covered by cached state
        assert_eq!(skip, 2);
        // Bundle is used as prestate to warm the State builder
        assert!(bundle.state.is_empty()); // Default bundle is empty in test
        assert!(receipts.is_empty()); // No receipts in this test

        // After fb1 execution, update cache with full list
        update(&mut cache, fb1_txs, vec![]);
        assert_eq!(cache.executed_tx_hashes.len(), 3);
    }

    /// Tests reorg scenario: fb0 [A, B] → fb1 [A, D, E]
    /// Verifies that divergent tx list invalidates cache.
    #[test]
    fn test_e2e_cache_reorg_scenario() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let tx_d = B256::repeat_byte(0xDD);
        let tx_e = B256::repeat_byte(0xEE);

        // fb0: execute [A, B]
        update(&mut cache, vec![tx_a, tx_b], vec![]);

        // fb1 (reorg): [A, D, E] - tx[1] diverges, cannot resume
        assert!(resumable(&cache, BLOCK, &[tx_a, tx_d, tx_e]).is_none());
    }

    /// Tests multi-flashblock progression within same block:
    /// fb0 [A] → fb1 [A,B] → fb2 [A,B,C]
    ///
    /// Each flashblock can use the previous bundle as prestate for warm state reads.
    #[test]
    fn test_e2e_multi_flashblock_progression() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let tx_c = B256::repeat_byte(0xCC);

        // fb0: [A]
        update(&mut cache, vec![tx_a], vec![]);

        // fb1: [A, B] - cached state covers [A]
        let fb1_txs = vec![tx_a, tx_b];
        assert_eq!(skip(&cache, BLOCK, &fb1_txs), Some(1));
        update(&mut cache, fb1_txs, vec![]);

        // fb2: [A, B, C] - cached state covers [A, B]
        let fb2_txs = vec![tx_a, tx_b, tx_c];
        assert_eq!(skip(&cache, BLOCK, &fb2_txs), Some(2));
        update(&mut cache, fb2_txs, vec![]);
        assert_eq!(cache.executed_tx_hashes.len(), 3);
    }

    /// Tests that cache is invalidated on block number change.
    #[test]
    fn test_e2e_block_transition_invalidates_cache() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);

        // Block 100: cache [A, B]
        update(&mut cache, vec![tx_a, tx_b], vec![]);

        // Block 101: same txs shouldn't resume (different block)
        assert!(resumable(&cache, BLOCK + 1, &[tx_a, tx_b]).is_none());
    }

    /// Tests cache behavior with empty transaction list.
    #[test]
    fn test_cache_empty_transactions() {
        let mut cache = TestCache::new();

        // Empty flashblock (only system tx, no user txs)
        update(&mut cache, vec![], vec![]);
        assert!(cache.is_empty());

        // Can't resume from empty cache
        assert!(resumable(&cache, BLOCK, &[B256::repeat_byte(0xAA)]).is_none());
    }

    /// Tests that receipts are properly cached and returned.
    #[test]
    fn test_cache_preserves_receipts() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);

        // Create mock receipts
        let receipt_a = OpReceipt::Legacy(alloy_consensus::Receipt {
            status: alloy_consensus::Eip658Value::Eip658(true),
            cumulative_gas_used: 21000,
            logs: vec![],
        });
        let receipt_b = OpReceipt::Legacy(alloy_consensus::Receipt {
            status: alloy_consensus::Eip658Value::Eip658(true),
            cumulative_gas_used: 42000,
            logs: vec![],
        });

        update(&mut cache, vec![tx_a, tx_b], vec![receipt_a, receipt_b]);

        // On resumable state, receipts are returned
        let tx_c = B256::repeat_byte(0xCC);
        let (_, receipts, ..) =
            resumable(&cache, BLOCK, &[tx_a, tx_b, tx_c]).expect("resumes from the cache");
        assert_eq!(receipts.len(), 2);
    }

    #[test]
    fn test_cache_preserves_execution_meta() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let tx_c = B256::repeat_byte(0xCC);

        let mut requests = Requests::default();
        requests.push_request_with_type(0x01, [0xAA, 0xBB]);

        cache.update_with_execution_meta_for_parent(
            BLOCK,
            PARENT,
            vec![tx_a, tx_b],
            BundleState::default(),
            vec![],
            CachedExecutionMeta {
                requests: requests.clone(),
                gas_used: 42_000,
                blob_gas_used: 123,
                ..Default::default()
            },
        );

        let (_, _, cached_requests, gas_used, blob_gas_used, skip_count) =
            resumable(&cache, BLOCK, &[tx_a, tx_b, tx_c]).expect("resumes from the cache");
        assert_eq!(skip_count, 2);
        assert_eq!(gas_used, 42_000);
        assert_eq!(blob_gas_used, 123);
        assert_eq!(cached_requests, &requests);
    }

    #[test]
    fn test_cache_parent_scoping() {
        let mut cache = TestCache::new();

        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let tx_c = B256::repeat_byte(0xCC);
        let parent_a = B256::repeat_byte(0x11);
        let parent_b = B256::repeat_byte(0x22);

        cache.update_with_execution_meta_for_parent(
            100,
            parent_a,
            vec![tx_a, tx_b],
            BundleState::default(),
            vec![],
            CachedExecutionMeta {
                requests: Requests::default(),
                gas_used: 42_000,
                blob_gas_used: 0,
                ..Default::default()
            },
        );

        // Matching block + parent should hit.
        let hit = cache.get_resumable_state_with_execution_meta_for_parent(
            100,
            parent_a,
            &[tx_a, tx_b, tx_c],
            &[],
        );
        assert!(hit.is_some());

        // Same block but different parent should miss.
        let miss = cache.get_resumable_state_with_execution_meta_for_parent(
            100,
            parent_b,
            &[tx_a, tx_b, tx_c],
            &[],
        );
        assert!(miss.is_none());
    }

    const fn entry(index: u64, gas_refund: u64) -> SDMGasEntry {
        SDMGasEntry { index, gas_refund }
    }

    /// Refunds settle into the cached prefix's receipts and balances, so a build may resume from it
    /// only when its refund entries for the prefix's indexes are exactly the ones the prefix ran
    /// with. Entries for transactions after the prefix don't matter. The cache holds one
    /// transaction, so the prefix is index 0.
    #[test_case::test_case(vec![entry(0, 1_000)], vec![entry(0, 1_000), entry(1, 500)], Some(1); "unchanged")]
    #[test_case::test_case(vec![entry(0, 1_000)], vec![entry(0, 1_000)], Some(1); "suffix has no refund")]
    #[test_case::test_case(vec![entry(0, 1_000)], vec![entry(0, 999), entry(1, 500)], None; "revised")]
    #[test_case::test_case(vec![entry(0, 1_000)], vec![entry(1, 500)], None; "withdrawn")]
    #[test_case::test_case(vec![entry(0, 1_000)], vec![], None; "no post-exec tx")]
    #[test_case::test_case(vec![], vec![entry(1, 500)], Some(1); "first refund in suffix")]
    #[test_case::test_case(vec![], vec![entry(0, 1_000)], None; "first refund in prefix")]
    fn test_cache_resumes_only_with_matching_prefix_refund_entries(
        cached: Vec<SDMGasEntry>,
        incoming: Vec<SDMGasEntry>,
        expected_skip: Option<usize>,
    ) {
        let mut cache = TestCache::new();
        let tx_a = B256::repeat_byte(0xAA);
        let tx_b = B256::repeat_byte(0xBB);
        let parent = B256::repeat_byte(0x11);

        cache.update_with_execution_meta_for_parent(
            100,
            parent,
            vec![tx_a],
            BundleState::default(),
            vec![],
            CachedExecutionMeta { post_exec_entries: cached, ..Default::default() },
        );
        let skip = cache
            .get_resumable_state_with_execution_meta_for_parent(
                100,
                parent,
                &[tx_a, tx_b],
                &incoming,
            )
            .map(|(.., skip_count)| skip_count);
        assert_eq!(skip, expected_skip);
    }
}

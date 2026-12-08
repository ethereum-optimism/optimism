use crate::{
    PendingFlashBlock,
    pending_state::PendingBlockState,
    tx_cache::{CachedExecutionMeta, TransactionCache},
};
use alloy_eips::{BlockNumberOrTag, eip2718::WithEncoded};
use alloy_primitives::B256;
use evm2::{
    block::{BundleSource, BundleState},
    evm::{CacheDB, Db},
};
use op_alloy_consensus::parse_post_exec_payload_from_transactions;
use op_alloy_rpc_types_engine::OpFlashblockPayloadBase;
use reth_chain_state::ExecutedBlock;
use reth_errors::RethError;
use reth_evm::{
    cached::CachedReads,
    database::StateProviderDatabase,
    execute::{BlockAssembler, BlockAssemblerInput, BlockBuilder, BlockExecutor},
};
use reth_execution_types::{BlockExecutionOutput, BlockExecutionResult};
use reth_optimism_evm::{ConfigurePostExecEvm, PostExecMode, is_sdm_active_at_timestamp};
use reth_optimism_primitives::{OpReceipt, OpTransactionSigned};
use reth_primitives_traits::{
    AlloyBlockHeader, BlockTy, HeaderTy, NodePrimitives, ReceiptTy, Recovered, RecoveredBlock,
    SealedHeader, transaction::TxHashRef,
};
use reth_rpc_eth_types::{EthApiError, PendingBlock};
use reth_storage_api::{
    BlockReaderIdExt, HashedPostStateProvider, StateProvider, StateProviderFactory,
    StateRootProvider, noop::NoopProvider,
};
use reth_trie_common::SortedTrieData;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::trace;

/// The `FlashBlockBuilder` builds [`PendingBlock`] out of a sequence of transactions.
#[derive(Debug)]
pub(crate) struct FlashBlockBuilder<EvmConfig, Provider> {
    evm_config: EvmConfig,
    provider: Provider,
}

impl<EvmConfig, Provider> FlashBlockBuilder<EvmConfig, Provider> {
    pub(crate) const fn new(evm_config: EvmConfig, provider: Provider) -> Self {
        Self { evm_config, provider }
    }

    pub(crate) const fn provider(&self) -> &Provider {
        &self.provider
    }
}

pub(crate) struct BuildArgs<I, N: NodePrimitives> {
    pub(crate) base: OpFlashblockPayloadBase,
    pub(crate) transactions: I,
    pub(crate) cached_state: Option<(B256, CachedReads)>,
    pub(crate) last_flashblock_index: u64,
    pub(crate) last_flashblock_hash: B256,
    pub(crate) compute_state_root: bool,
    /// Optional pending parent state for speculative building.
    /// When set, allows building on top of a pending block that hasn't been
    /// canonicalized yet.
    pub(crate) pending_parent: Option<PendingBlockState<N>>,
}

/// Result of a flashblock build operation.
#[derive(Debug)]
pub(crate) struct BuildResult<N: NodePrimitives> {
    /// The built pending flashblock.
    pub(crate) pending_flashblock: PendingFlashBlock<N>,
    /// Cached reads from this build.
    pub(crate) cached_reads: CachedReads,
    /// Pending state that can be used for building subsequent blocks.
    pub(crate) pending_state: PendingBlockState<N>,
}

/// Cached prefix execution data used to resume canonical builds.
#[derive(Debug, Clone)]
struct CachedPrefixExecutionResult<R> {
    /// Number of leading transactions covered by cached execution.
    cached_tx_count: usize,
    /// Cumulative bundle state after executing the cached prefix.
    bundle: BundleState,
    /// Cached receipts for the prefix.
    receipts: Vec<R>,
    /// Total gas used by the cached prefix.
    gas_used: u64,
    /// Total blob/DA gas used by the cached prefix.
    blob_gas_used: u64,
}

/// Receipt requirements for cache-resume flow.
pub trait FlashblockCachedReceipt: Clone {
    /// Adds `gas_offset` to each receipt's `cumulative_gas_used`.
    fn add_cumulative_gas_offset(receipts: &mut [Self], gas_offset: u64);
}

impl FlashblockCachedReceipt for OpReceipt {
    fn add_cumulative_gas_offset(receipts: &mut [Self], gas_offset: u64) {
        if gas_offset == 0 {
            return;
        }

        for receipt in receipts {
            let inner = receipt.as_receipt_mut();
            inner.cumulative_gas_used = inner.cumulative_gas_used.saturating_add(gas_offset);
        }
    }
}

impl<N, EvmConfig, Provider> FlashBlockBuilder<EvmConfig, Provider>
where
    N: NodePrimitives<SignedTx = OpTransactionSigned, Receipt = OpReceipt>,
    N::Receipt: FlashblockCachedReceipt,
    EvmConfig: ConfigurePostExecEvm<Primitives = N, NextBlockEnvCtx: From<OpFlashblockPayloadBase> + Unpin>,
    Provider: StateProviderFactory
        + BlockReaderIdExt<
            Header = HeaderTy<N>,
            Block = BlockTy<N>,
            Transaction = N::SignedTx,
            Receipt = ReceiptTy<N>,
        > + Unpin,
{
    /// Returns the [`PendingFlashBlock`] made purely out of transactions and
    /// [`OpFlashblockPayloadBase`] in `args`.
    ///
    /// This method supports two building modes:
    /// 1. **Canonical mode**: Parent matches local tip - uses state from storage
    /// 2. **Speculative mode**: Parent is a pending block - uses pending state
    ///
    /// When a `tx_cache` is provided and we're in canonical mode, the builder will
    /// attempt to resume from cached state if the transaction list is a continuation
    /// of what was previously executed.
    ///
    /// Returns `None` if:
    /// - In canonical mode: flashblock doesn't attach to the latest header
    /// - In speculative mode: no pending parent state provided
    pub(crate) fn execute<I: IntoIterator<Item = WithEncoded<Recovered<N::SignedTx>>>>(
        &self,
        mut args: BuildArgs<I, N>,
        tx_cache: Option<&mut TransactionCache<N>>,
    ) -> eyre::Result<Option<BuildResult<N>>> {
        trace!(target: "flashblocks", "Attempting new pending block from flashblocks");

        let latest = self
            .provider
            .latest_header()?
            .ok_or(EthApiError::HeaderNotFound(BlockNumberOrTag::Latest.into()))?;
        let latest_hash = latest.hash();

        // Determine build mode: canonical (parent is local tip) or speculative (parent is pending)
        let is_canonical = args.base.parent_hash == latest_hash;
        let has_pending_parent = args.pending_parent.is_some();

        if !is_canonical && !has_pending_parent {
            trace!(
                target: "flashblocks",
                flashblock_parent = ?args.base.parent_hash,
                local_latest = ?latest.num_hash(),
                "Skipping non-consecutive flashblock (no pending parent available)"
            );
            return Ok(None);
        }

        // Collect transactions and extract hashes for cache lookup
        let transactions: Vec<_> = args.transactions.into_iter().collect();
        let tx_hashes: Vec<B256> = transactions.iter().map(|tx| *tx.tx_hash()).collect();
        let sdm_active = is_sdm_active_at_timestamp(
            self.evm_config.block_executor_factory().spec().as_ref(),
            args.base.timestamp,
        );
        let post_exec_mode =
            streamed_post_exec_mode(&transactions, args.base.block_number, sdm_active)?;
        // A streamed 0x7D is the list's last transaction and is restated by every subblock, so it
        // is executed fresh on each build and never cached: only the user-tx prefix before it is.
        // The refunds it grants that prefix settle into the prefix's receipts and balances, so a
        // cached prefix is reused only when this build's entries for it are unchanged.
        let (cacheable_tx_count, post_exec_entries) = match &post_exec_mode {
            PostExecMode::Verify(payload) => {
                (tx_hashes.len() - 1, payload.gas_refund_entries.clone())
            }
            _ => (tx_hashes.len(), Vec::new()),
        };

        // Get state provider and parent header context.
        // For speculative builds, use the canonical anchor hash (not the pending parent hash)
        // for storage reads, but execute with the pending parent's sealed header context.
        let (state_provider, canonical_anchor, parent_header) = if is_canonical {
            (self.provider.history_by_block_hash(latest.hash())?, latest.hash(), &latest)
        } else {
            // For speculative building, we need to use the canonical anchor
            // and apply the pending state's bundle on top of it
            let pending = args.pending_parent.as_ref().unwrap();
            let Some(parent_header) = pending.sealed_header.as_ref() else {
                trace!(
                    target: "flashblocks",
                    pending_block_number = pending.block_number,
                    pending_block_hash = ?pending.block_hash,
                    "Skipping speculative build: pending parent header is unavailable"
                );
                return Ok(None);
            };
            if !is_consistent_speculative_parent_hashes(
                args.base.parent_hash,
                pending.block_hash,
                parent_header.hash(),
            ) {
                trace!(
                    target: "flashblocks",
                    incoming_parent_hash = ?args.base.parent_hash,
                    pending_block_hash = ?pending.block_hash,
                    pending_sealed_hash = ?parent_header.hash(),
                    pending_block_number = pending.block_number,
                    "Skipping speculative build: inconsistent pending parent hashes"
                );
                return Ok(None);
            }
            trace!(
                target: "flashblocks",
                pending_block_number = pending.block_number,
                pending_block_hash = ?pending.block_hash,
                canonical_anchor = ?pending.canonical_anchor_hash,
                "Building speculatively on pending state"
            );
            (
                self.provider.history_by_block_hash(pending.canonical_anchor_hash)?,
                pending.canonical_anchor_hash,
                parent_header,
            )
        };

        // Set up cached reads
        let cache_key = if is_canonical { latest_hash } else { args.base.parent_hash };
        let mut request_cache = args
            .cached_state
            .take()
            .filter(|(hash, _)| hash == &cache_key)
            .map(|(_, state)| state)
            .unwrap_or_else(|| {
                // For speculative builds, use cached reads from pending parent
                args.pending_parent.as_ref().map(|p| p.cached_reads.clone()).unwrap_or_default()
            });

        let cached_db = request_cache
            .as_db_mut(StateProviderDatabase::new((&state_provider).into_evm_state_provider()));

        // Check for resumable canonical execution state.
        let canonical_parent_hash = args.base.parent_hash;
        let cached_prefix = if is_canonical {
            tx_cache.as_ref().and_then(|cache| {
                cache
                    .get_resumable_state_with_execution_meta_for_parent(
                        args.base.block_number,
                        canonical_parent_hash,
                        &tx_hashes[..cacheable_tx_count],
                        &post_exec_entries,
                    )
                    .map(
                        |(
                            bundle,
                            receipts,
                            _requests,
                            gas_used,
                            blob_gas_used,
                            cached_tx_count,
                        )| {
                            trace!(
                                target: "flashblocks",
                                cached_tx_count,
                                total_txs = tx_hashes.len(),
                                "Cache hit (executing only uncached suffix)"
                            );
                            CachedPrefixExecutionResult {
                                cached_tx_count,
                                bundle: bundle.clone(),
                                receipts: receipts.to_vec(),
                                gas_used,
                                blob_gas_used,
                            }
                        },
                    )
            })
        } else {
            None
        };

        // The state to execute on: speculative builds continue from the pending parent's
        // cumulative state, canonical cache hits from the cached prefix's state.
        let prestate = args
            .pending_parent
            .as_ref()
            .map(|pending| &pending.execution_outcome.state)
            .or_else(|| cached_prefix.as_ref().map(|cached_prefix| &cached_prefix.bundle))
            .cloned();
        let mut db = CacheDB::new(Db::new(cached_db));
        if let Some(prestate) = &prestate {
            db.commit_source(&BundleSource(prestate));
        }

        let attrs = args.base.clone().into();
        let evm_env =
            self.evm_config.next_evm_env(parent_header, &attrs).map_err(RethError::other)?;
        let execution_ctx = self
            .evm_config
            .context_for_next_block(parent_header, attrs)
            .map_err(RethError::other)?;
        let mut executor = self
            .evm_config
            .post_exec_builder_for_next_block(
                &mut db,
                parent_header,
                args.base.clone().into(),
                post_exec_mode,
            )
            .map_err(RethError::other)?
            .into_executor();

        // A cached prefix already applied the pre-execution changes (blockhash and beacon root
        // updates, create2deployer) to its state, so the suffix only resumes after it, numbered
        // from the end of the prefix so that a `Verify` payload's refund entries land on the
        // right block indexes; the prefix's own entries already settled into its state.
        let cached_tx_count = cached_prefix.as_ref().map_or(0, |prefix| prefix.cached_tx_count);
        if cached_prefix.is_some() {
            executor.resume_at_tx_index(cached_tx_count as u64)?;
        } else {
            executor.apply_pre_execution_changes()?;
        }
        for tx in transactions.iter().skip(cached_tx_count).cloned() {
            let _gas_used = executor.execute_transaction(tx)?;
        }
        let output = executor.finish()?;

        let execution_result = match cached_prefix {
            Some(cached_prefix) => {
                Self::merge_cached_and_suffix_results(cached_prefix, output.result)
            }
            None => output.result,
        };
        let bundle = match prestate {
            Some(mut prestate) => {
                prestate.extend(output.state);
                prestate
            }
            None => output.state,
        };

        let (hashed_state, state_root) = if args.compute_state_root {
            trace!(target: "flashblocks", "Computing block state root");
            let hashed_state =
                state_provider.hashed_post_state(&bundle).map_err(RethError::other)?;
            let (state_root, _) = state_provider
                .state_root_with_updates(hashed_state.clone())
                .map_err(RethError::other)?;
            (hashed_state, state_root)
        } else {
            let noop_provider = NoopProvider::default();
            let hashed_state =
                noop_provider.hashed_post_state(&bundle).map_err(RethError::other)?;
            let (state_root, _) = noop_provider
                .state_root_with_updates(hashed_state.clone())
                .map_err(RethError::other)?;
            (hashed_state, state_root)
        };

        let (block_transactions, senders): (Vec<_>, Vec<_>) =
            transactions.iter().map(|tx| tx.1.clone().into_parts()).unzip();
        let block = self
            .evm_config
            .block_assembler()
            .assemble_block(BlockAssemblerInput::new(
                evm_env,
                execution_ctx,
                parent_header,
                block_transactions,
                &execution_result,
                &bundle,
                &state_provider,
                state_root,
                None,
            ))
            .map_err(RethError::other)?;
        let block = RecoveredBlock::new_unhashed(block, senders);

        // Update transaction cache if provided (only in canonical mode). A trailing 0x7D is left
        // out: it executes as a zero-gas no-op, so dropping its hash and receipt leaves the bundle
        // and gas totals describing exactly the user-tx prefix.
        if let Some(cache) = tx_cache &&
            is_canonical
        {
            let mut tx_hashes = tx_hashes;
            tx_hashes.truncate(cacheable_tx_count);
            let mut receipts = execution_result.receipts.clone();
            receipts.truncate(cacheable_tx_count);
            cache.update_with_execution_meta_for_parent(
                args.base.block_number,
                canonical_parent_hash,
                tx_hashes,
                bundle.clone(),
                receipts,
                CachedExecutionMeta {
                    requests: execution_result.requests.clone(),
                    gas_used: execution_result.gas_used,
                    blob_gas_used: execution_result.blob_gas_used,
                    post_exec_entries,
                },
            );
        }

        let execution_outcome = BlockExecutionOutput { state: bundle, result: execution_result };
        let execution_outcome = Arc::new(execution_outcome);

        // Create pending state for subsequent builds.
        // Use the locally built block hash for both parent matching and speculative
        // execution context to avoid split-hash ambiguity.
        let local_block_hash = block.hash();
        if local_block_hash != args.last_flashblock_hash {
            trace!(
                target: "flashblocks",
                local_block_hash = ?local_block_hash,
                sequencer_block_hash = ?args.last_flashblock_hash,
                block_number = block.number(),
                "Local block hash differs from sequencer-provided hash; speculative chaining will follow local hash"
            );
        }
        let sealed_header = SealedHeader::new(block.header().clone(), local_block_hash);
        let pending_state = PendingBlockState::new(
            local_block_hash,
            block.number(),
            args.base.parent_hash,
            canonical_anchor,
            execution_outcome.clone(),
            request_cache.clone(),
        )
        .with_sealed_header(sealed_header);

        let pending_block = PendingBlock::with_executed_block(
            Instant::now() + Duration::from_secs(1),
            ExecutedBlock::new(
                block.into(),
                execution_outcome,
                SortedTrieData::new(Arc::new(hashed_state.into_sorted()), Arc::default()),
            ),
        );
        let pending_flashblock = PendingFlashBlock::new(
            pending_block,
            canonical_anchor,
            args.last_flashblock_index,
            args.last_flashblock_hash,
            args.compute_state_root,
        );

        Ok(Some(BuildResult { pending_flashblock, cached_reads: request_cache, pending_state }))
    }

    fn merge_cached_and_suffix_results(
        cached_prefix: CachedPrefixExecutionResult<N::Receipt>,
        mut suffix_result: BlockExecutionResult<N::Receipt>,
    ) -> BlockExecutionResult<N::Receipt> {
        N::Receipt::add_cumulative_gas_offset(&mut suffix_result.receipts, cached_prefix.gas_used);

        let mut receipts = cached_prefix.receipts;
        receipts.extend(suffix_result.receipts);

        // Use only suffix requests: the suffix executor's finish() produces
        // post-execution requests from the complete block state (cached prestate +
        // suffix changes). The cached prefix requests came from an intermediate
        // state and must not be merged.
        let requests = suffix_result.requests;

        BlockExecutionResult {
            receipts,
            requests,
            gas_used: cached_prefix.gas_used.saturating_add(suffix_result.gas_used),
            blob_gas_used: cached_prefix.blob_gas_used.saturating_add(suffix_result.blob_gas_used),
        }
    }
}

/// Returns the post-exec mode for a streamed build of block `block_number`.
///
/// A streamed sequence carries the in-progress block's 0x7D in its latest `diff.post_exec_tx`,
/// which the sequence manager appends after the sequence's transactions. Verifying against it
/// applies the sequencer's refunds, so the pending block matches what the sealed block will be.
/// The transactions are held to the post-exec rules of a sealed block, the fork gate included,
/// because a sequence that breaks them can only seal into a block that nodes reject.
fn streamed_post_exec_mode(
    transactions: &[WithEncoded<Recovered<OpTransactionSigned>>],
    block_number: u64,
    sdm_active: bool,
) -> eyre::Result<PostExecMode> {
    let parsed = parse_post_exec_payload_from_transactions(
        transactions.iter().map(|tx| tx.value().inner()),
        block_number,
        sdm_active,
    )?;
    Ok(parsed.map_or(PostExecMode::Disabled, |parsed| PostExecMode::Verify(parsed.payload)))
}

#[inline]
fn is_consistent_speculative_parent_hashes(
    incoming_parent_hash: B256,
    pending_block_hash: B256,
    pending_sealed_hash: B256,
) -> bool {
    incoming_parent_hash == pending_block_hash && pending_block_hash == pending_sealed_hash
}

impl<EvmConfig: Clone, Provider: Clone> Clone for FlashBlockBuilder<EvmConfig, Provider> {
    fn clone(&self) -> Self {
        Self { evm_config: self.evm_config.clone(), provider: self.provider.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BuildArgs, BuildResult, FlashBlockBuilder, PostExecMode,
        is_consistent_speculative_parent_hashes, streamed_post_exec_mode,
    };
    use crate::tx_cache::{CachedExecutionMeta, TransactionCache};
    use alloy_consensus::{Sealable, SignableTransaction, TxEip1559};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_network::TxSignerSync;
    use alloy_primitives::{Address, B256, StorageKey, StorageValue, TxKind, U256};
    use alloy_signer_local::PrivateKeySigner;
    use op_alloy_consensus::{SDMGasEntry, build_post_exec_tx};
    use op_alloy_rpc_types_engine::OpFlashblockPayloadBase;
    use op_evm2::constants::L1_BLOCK_CONTRACT;
    use reth_optimism_chainspec::{OP_MAINNET, OpChainSpec, OpChainSpecBuilder};
    use reth_optimism_evm::OpEvmConfig;
    use reth_optimism_primitives::{OpPrimitives, OpTransactionSigned};
    use reth_primitives_traits::{AlloyBlockHeader, Recovered, SignerRecoverable};
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_storage_api::BlockReaderIdExt;
    use std::{str::FromStr, sync::Arc};

    fn signed_transfer_tx(
        signer: &PrivateKeySigner,
        nonce: u64,
        recipient: Address,
    ) -> OpTransactionSigned {
        let mut tx = TxEip1559 {
            chain_id: 10, // OP Mainnet chain id
            nonce,
            gas_limit: 100_000,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 2_000_000_000,
            to: TxKind::Call(recipient),
            value: U256::from(1),
            ..Default::default()
        };
        let signature = signer.sign_transaction_sync(&mut tx).expect("signing tx succeeds");
        tx.into_signed(signature).into()
    }

    fn into_encoded_recovered(
        tx: OpTransactionSigned,
        signer: Address,
    ) -> alloy_eips::eip2718::WithEncoded<Recovered<OpTransactionSigned>> {
        let encoded = tx.encoded_2718();
        Recovered::new_unchecked(tx, signer).into_encoded_with(encoded)
    }

    #[test]
    fn speculative_parent_hashes_must_all_match() {
        let h = B256::repeat_byte(0x11);
        assert!(is_consistent_speculative_parent_hashes(h, h, h));
    }

    #[test]
    fn speculative_parent_hashes_reject_any_mismatch() {
        let incoming = B256::repeat_byte(0x11);
        let pending = B256::repeat_byte(0x22);
        let sealed = B256::repeat_byte(0x33);

        assert!(!is_consistent_speculative_parent_hashes(incoming, pending, sealed));
        assert!(!is_consistent_speculative_parent_hashes(incoming, incoming, sealed));
        assert!(!is_consistent_speculative_parent_hashes(incoming, pending, pending));
    }

    /// OP Mainnet with every fork active from genesis, so that post-exec transactions are valid.
    fn lagoon_mainnet() -> Arc<OpChainSpec> {
        Arc::new(OpChainSpecBuilder::optimism_mainnet().lagoon_activated().build())
    }

    #[test]
    fn streamed_post_exec_mode_follows_the_rules_of_a_sealed_block() {
        let signer = PrivateKeySigner::random();
        let transfer = into_encoded_recovered(
            signed_transfer_tx(&signer, 0, Address::repeat_byte(0x22)),
            signer.address(),
        );
        let entries = vec![SDMGasEntry { index: 0, gas_refund: 1_000 }];
        let refunds_block = |block_number| post_exec_tx(block_number, entries.clone());

        assert!(matches!(
            streamed_post_exec_mode(std::slice::from_ref(&transfer), 7, true).unwrap(),
            PostExecMode::Disabled
        ));
        let PostExecMode::Verify(payload) =
            streamed_post_exec_mode(&[transfer.clone(), refunds_block(7)], 7, true).unwrap()
        else {
            panic!("a valid streamed 0x7D is verified");
        };
        assert_eq!(payload.gas_refund_entries, entries);

        for (case, transactions, sdm_active) in [
            ("before activation", vec![transfer.clone(), refunds_block(7)], false),
            ("for another block", vec![transfer.clone(), refunds_block(8)], true),
            ("not last", vec![refunds_block(7), transfer.clone()], true),
            ("twice", vec![transfer, refunds_block(7), refunds_block(7)], true),
            ("with more entries than transactions before it", vec![refunds_block(7)], true),
        ] {
            assert!(
                streamed_post_exec_mode(&transactions, 7, sdm_active).is_err(),
                "a 0x7D {case} is rejected"
            );
        }
    }

    /// Returns a provider at genesis that funds `signer`, plus the base of the block on top of it.
    fn funded_provider(
        chain_spec: Arc<OpChainSpec>,
        signer: Address,
        recipient: Address,
    ) -> (MockEthProvider<OpPrimitives, Arc<OpChainSpec>>, OpFlashblockPayloadBase) {
        let provider =
            MockEthProvider::<OpPrimitives>::new().with_chain_spec(chain_spec).with_genesis_block();

        provider.add_account(signer, ExtendedAccount::new(0, U256::from(1_000_000_000_000_000u64)));
        provider.add_account(recipient, ExtendedAccount::new(0, U256::ZERO));
        provider.add_account(
            L1_BLOCK_CONTRACT,
            ExtendedAccount::new(1, U256::ZERO).extend_storage([
                (StorageKey::with_last_byte(1), StorageValue::from(1_000_000_000u64)),
                (StorageKey::with_last_byte(5), StorageValue::from(188u64)),
                (StorageKey::with_last_byte(6), StorageValue::from(684_000u64)),
                (
                    StorageKey::with_last_byte(3),
                    StorageValue::from_str(
                        "0x0000000000000000000000000000000000001db0000d27300000000000000005",
                    )
                    .expect("valid L1 fee scalar storage value"),
                ),
            ]),
        );

        let latest = provider
            .latest_header()
            .expect("provider latest header query succeeds")
            .expect("genesis header exists");

        let base = OpFlashblockPayloadBase {
            parent_hash: latest.hash(),
            parent_beacon_block_root: B256::ZERO,
            fee_recipient: Address::ZERO,
            prev_randao: B256::repeat_byte(0x55),
            block_number: latest.number() + 1,
            gas_limit: 30_000_000,
            timestamp: latest.timestamp() + 2,
            extra_data: Default::default(),
            base_fee_per_gas: U256::from(1_000_000_000u64),
        };
        (provider, base)
    }

    #[test]
    fn canonical_build_reuses_cached_prefix_execution() {
        let recipient = Address::repeat_byte(0x22);
        let signer = PrivateKeySigner::random();
        let tx_a = signed_transfer_tx(&signer, 0, recipient);
        let tx_b = signed_transfer_tx(&signer, 1, recipient);
        let tx_c = signed_transfer_tx(&signer, 2, recipient);
        let signer = tx_a.recover_signer().expect("tx signer recovery succeeds");
        let (provider, base) = funded_provider(OP_MAINNET.clone(), signer, recipient);
        let base_parent_hash = base.parent_hash;

        let tx_a_hash = B256::from(*tx_a.tx_hash());
        let tx_b_hash = B256::from(*tx_b.tx_hash());
        let tx_c_hash = B256::from(*tx_c.tx_hash());

        let tx_a = into_encoded_recovered(tx_a, signer);
        let tx_b = into_encoded_recovered(tx_b, signer);
        let tx_c = into_encoded_recovered(tx_c, signer);

        let evm_config = OpEvmConfig::optimism(OP_MAINNET.clone());
        let builder = FlashBlockBuilder::new(evm_config, provider);
        let mut tx_cache = TransactionCache::<OpPrimitives>::new();

        let first = builder
            .execute(
                BuildArgs {
                    base: base.clone(),
                    transactions: vec![tx_a.clone(), tx_b.clone()],
                    cached_state: None,
                    last_flashblock_index: 0,
                    last_flashblock_hash: B256::repeat_byte(0xA0),
                    compute_state_root: false,
                    pending_parent: None,
                },
                Some(&mut tx_cache),
            )
            .expect("first build succeeds")
            .expect("first build is canonical");

        assert_eq!(first.pending_state.execution_outcome.result.receipts.len(), 2);

        let cached_hashes = vec![tx_a_hash, tx_b_hash];
        let (bundle, receipts, requests, gas_used, blob_gas_used, skip) = tx_cache
            .get_resumable_state_with_execution_meta_for_parent(
                base.block_number,
                base_parent_hash,
                &cached_hashes,
                &[],
            )
            .expect("cache should contain first build execution state");
        assert_eq!(skip, 2);

        let mut tampered_receipts = receipts.to_vec();
        tampered_receipts[0].as_receipt_mut().cumulative_gas_used =
            tampered_receipts[0].as_receipt().cumulative_gas_used.saturating_add(17);
        let expected_tampered_gas = tampered_receipts[0].as_receipt().cumulative_gas_used;

        tx_cache.update_with_execution_meta_for_parent(
            base.block_number,
            base_parent_hash,
            cached_hashes,
            bundle.clone(),
            tampered_receipts,
            CachedExecutionMeta {
                requests: requests.clone(),
                gas_used,
                blob_gas_used,
                ..Default::default()
            },
        );

        let second_hashes = vec![tx_a_hash, tx_b_hash, tx_c_hash];
        let (_, _, _, _, _, skip) = tx_cache
            .get_resumable_state_with_execution_meta_for_parent(
                base.block_number,
                base_parent_hash,
                &second_hashes,
                &[],
            )
            .expect("second tx list should extend cached prefix");
        assert_eq!(skip, 2);

        let second = builder
            .execute(
                BuildArgs {
                    base,
                    transactions: vec![tx_a, tx_b, tx_c],
                    cached_state: None,
                    last_flashblock_index: 1,
                    last_flashblock_hash: B256::repeat_byte(0xA1),
                    compute_state_root: false,
                    pending_parent: None,
                },
                Some(&mut tx_cache),
            )
            .expect("second build succeeds")
            .expect("second build is canonical");

        let receipts = &second.pending_state.execution_outcome.result.receipts;
        assert_eq!(receipts.len(), 3);
        assert_eq!(receipts[0].as_receipt().cumulative_gas_used, expected_tampered_gas);
        assert!(
            receipts[2].as_receipt().cumulative_gas_used >
                receipts[1].as_receipt().cumulative_gas_used
        );
    }

    /// A 0x7D streamed in the latest diff must be executed in `Verify` mode: its refund lowers the
    /// refunded transaction's gas, is credited back to the sender, and the 0x7D lands as the
    /// pending block's last transaction, as it will in the sealed block.
    #[test]
    fn build_applies_streamed_post_exec_refund() {
        const REFUND: u64 = 1_000;

        let recipient = Address::repeat_byte(0x22);
        let signer = PrivateKeySigner::random();
        let transfer = signed_transfer_tx(&signer, 0, recipient);
        let signer = transfer.recover_signer().expect("tx signer recovery succeeds");
        let (provider, base) = funded_provider(lagoon_mainnet(), signer, recipient);
        let transfer = into_encoded_recovered(transfer, signer);
        let post_exec = into_encoded_recovered(
            OpTransactionSigned::PostExec(
                build_post_exec_tx(
                    base.block_number,
                    vec![SDMGasEntry { index: 0, gas_refund: REFUND }],
                )
                .seal_slow(),
            ),
            Address::ZERO,
        );

        let builder = FlashBlockBuilder::new(OpEvmConfig::optimism(lagoon_mainnet()), provider);
        let build = |transactions| {
            builder
                .execute(
                    BuildArgs {
                        base: base.clone(),
                        transactions,
                        cached_state: None,
                        last_flashblock_index: 0,
                        last_flashblock_hash: B256::ZERO,
                        compute_state_root: false,
                        pending_parent: None,
                    },
                    Some(&mut TransactionCache::<OpPrimitives>::new()),
                )
                .expect("build succeeds")
                .expect("build is canonical")
        };
        let unrefunded = build(vec![transfer.clone()]);
        let refunded = build(vec![transfer, post_exec]);

        let result = |build: &BuildResult<OpPrimitives>| {
            build.pending_state.execution_outcome.result.clone()
        };
        assert_eq!(result(&refunded).gas_used, result(&unrefunded).gas_used - REFUND);
        let receipts = result(&refunded).receipts;
        assert_eq!(receipts.len(), 2, "the 0x7D gets a receipt like any block transaction");
        assert_eq!(
            receipts[0].as_receipt().cumulative_gas_used,
            result(&unrefunded).receipts[0].as_receipt().cumulative_gas_used - REFUND
        );

        let block = refunded.pending_flashblock.block();
        assert!(block.body().transactions().last().is_some_and(|tx| tx.is_post_exec()));

        let balance = |build: &BuildResult<OpPrimitives>| {
            build
                .pending_state
                .execution_outcome
                .state
                .account(&signer)
                .and_then(|account| account.info.as_ref())
                .expect("sender is touched")
                .balance
        };
        let base_fee = block.header().base_fee_per_gas().expect("post-London block") as u128;
        let gas_price = (base_fee + 1_000_000_000).min(2_000_000_000);
        assert_eq!(
            balance(&refunded) - balance(&unrefunded),
            U256::from(REFUND as u128 * gas_price)
        );
    }

    fn post_exec_tx(
        block_number: u64,
        entries: Vec<SDMGasEntry>,
    ) -> alloy_eips::eip2718::WithEncoded<Recovered<OpTransactionSigned>> {
        into_encoded_recovered(
            OpTransactionSigned::PostExec(build_post_exec_tx(block_number, entries).seal_slow()),
            Address::ZERO,
        )
    }

    /// Two refunded transfers from one sender, plus the base of the block they go in.
    struct RefundFixture {
        builder: FlashBlockBuilder<OpEvmConfig, MockEthProvider<OpPrimitives, Arc<OpChainSpec>>>,
        base: OpFlashblockPayloadBase,
        signer: Address,
        tx_a: alloy_eips::eip2718::WithEncoded<Recovered<OpTransactionSigned>>,
        tx_b: alloy_eips::eip2718::WithEncoded<Recovered<OpTransactionSigned>>,
    }

    impl RefundFixture {
        fn new() -> Self {
            let recipient = Address::repeat_byte(0x22);
            let key = PrivateKeySigner::random();
            let tx_a = signed_transfer_tx(&key, 0, recipient);
            let tx_b = signed_transfer_tx(&key, 1, recipient);
            let signer = tx_a.recover_signer().expect("tx signer recovery succeeds");
            let (provider, base) = funded_provider(lagoon_mainnet(), signer, recipient);
            Self {
                builder: FlashBlockBuilder::new(OpEvmConfig::optimism(lagoon_mainnet()), provider),
                base,
                signer,
                tx_a: into_encoded_recovered(tx_a, signer),
                tx_b: into_encoded_recovered(tx_b, signer),
            }
        }

        fn build(
            &self,
            transactions: Vec<alloy_eips::eip2718::WithEncoded<Recovered<OpTransactionSigned>>>,
            tx_cache: &mut TransactionCache<OpPrimitives>,
        ) -> BuildResult<OpPrimitives> {
            self.builder
                .execute(
                    BuildArgs {
                        base: self.base.clone(),
                        transactions,
                        cached_state: None,
                        last_flashblock_index: 0,
                        last_flashblock_hash: B256::ZERO,
                        compute_state_root: false,
                        pending_parent: None,
                    },
                    Some(tx_cache),
                )
                .expect("build succeeds")
                .expect("build is canonical")
        }

        /// Builds `transactions` from scratch, with an empty cache.
        fn fresh(
            &self,
            transactions: Vec<alloy_eips::eip2718::WithEncoded<Recovered<OpTransactionSigned>>>,
        ) -> BuildResult<OpPrimitives> {
            self.build(transactions, &mut TransactionCache::new())
        }

        fn sender_balance(&self, build: &BuildResult<OpPrimitives>) -> U256 {
            build
                .pending_state
                .execution_outcome
                .state
                .account(&self.signer)
                .and_then(|account| account.info.as_ref())
                .expect("sender is touched")
                .balance
        }

        /// Asserts `build` matches a from-scratch build of the same transactions.
        fn assert_matches_fresh(
            &self,
            build: &BuildResult<OpPrimitives>,
            transactions: Vec<alloy_eips::eip2718::WithEncoded<Recovered<OpTransactionSigned>>>,
        ) {
            let fresh = self.fresh(transactions);
            let result =
                |b: &BuildResult<OpPrimitives>| b.pending_state.execution_outcome.result.clone();
            assert_eq!(result(build).gas_used, result(&fresh).gas_used);
            assert_eq!(result(build).receipts, result(&fresh).receipts);
            assert_eq!(self.sender_balance(build), self.sender_balance(&fresh));
        }
    }

    /// A build whose subblock carries a 0x7D caches its user-tx prefix, without the provisional
    /// 0x7D, so the next subblock's build can resume from it and still match a full re-execution.
    #[test]
    fn verify_build_caches_prefix_and_next_build_resumes_from_it() {
        const REFUND: u64 = 1_000;
        let f = RefundFixture::new();
        let block = f.base.block_number;
        let mut tx_cache = TransactionCache::<OpPrimitives>::new();

        f.build(
            vec![
                f.tx_a.clone(),
                post_exec_tx(block, vec![SDMGasEntry { index: 0, gas_refund: REFUND }]),
            ],
            &mut tx_cache,
        );
        // A lookup with exactly `[tx_a]` resumes only if that is the whole cached list.
        let skip = tx_cache
            .get_resumable_state_with_execution_meta_for_parent(
                block,
                f.base.parent_hash,
                &[B256::from(*f.tx_a.1.tx_hash())],
                &[SDMGasEntry { index: 0, gas_refund: REFUND }],
            )
            .map(|(.., skip_count)| skip_count);
        assert_eq!(skip, Some(1), "the user-tx prefix is cached and the provisional 0x7D is not");

        let second_txs = vec![
            f.tx_a.clone(),
            f.tx_b.clone(),
            post_exec_tx(
                block,
                vec![
                    SDMGasEntry { index: 0, gas_refund: REFUND },
                    SDMGasEntry { index: 1, gas_refund: REFUND },
                ],
            ),
        ];
        let second = f.build(second_txs.clone(), &mut tx_cache);
        f.assert_matches_fresh(&second, second_txs);
    }

    /// Nudges the cached prefix's first receipt so a later build reveals whether it resumed from
    /// the cache (the nudged value carries through) or re-executed from scratch (it doesn't).
    /// Returns the nudged cumulative gas.
    fn tamper_cached_first_receipt(
        tx_cache: &mut TransactionCache<OpPrimitives>,
        base: &OpFlashblockPayloadBase,
        hashes: &[B256],
        entries: &[SDMGasEntry],
    ) -> u64 {
        let (bundle, receipts, requests, gas_used, blob_gas_used, _) = tx_cache
            .get_resumable_state_with_execution_meta_for_parent(
                base.block_number,
                base.parent_hash,
                hashes,
                entries,
            )
            .expect("cache holds the first build");
        let mut receipts = receipts.to_vec();
        receipts[0].as_receipt_mut().cumulative_gas_used += 17;
        let tampered = receipts[0].as_receipt().cumulative_gas_used;
        let (bundle, requests) = (bundle.clone(), requests.clone());
        tx_cache.update_with_execution_meta_for_parent(
            base.block_number,
            base.parent_hash,
            hashes.to_vec(),
            bundle,
            receipts,
            CachedExecutionMeta {
                requests,
                gas_used,
                blob_gas_used,
                post_exec_entries: entries.to_vec(),
            },
        );
        tampered
    }

    /// The next subblock's build resumes from the cached prefix when the 0x7D's entry for the
    /// prefix is unchanged, executing only the new transaction and the restated 0x7D.
    #[test]
    fn verify_build_resumes_when_prefix_refund_unchanged() {
        const REFUND: u64 = 1_000;
        let f = RefundFixture::new();
        let block = f.base.block_number;
        let prefix_entries = [SDMGasEntry { index: 0, gas_refund: REFUND }];
        let mut tx_cache = TransactionCache::<OpPrimitives>::new();

        f.build(vec![f.tx_a.clone(), post_exec_tx(block, prefix_entries.to_vec())], &mut tx_cache);
        let tampered = tamper_cached_first_receipt(
            &mut tx_cache,
            &f.base,
            &[B256::from(*f.tx_a.1.tx_hash())],
            &prefix_entries,
        );

        let second = f.build(
            vec![
                f.tx_a.clone(),
                f.tx_b.clone(),
                post_exec_tx(
                    block,
                    vec![prefix_entries[0].clone(), SDMGasEntry { index: 1, gas_refund: REFUND }],
                ),
            ],
            &mut tx_cache,
        );
        let receipts = &second.pending_state.execution_outcome.result.receipts;
        assert_eq!(receipts.len(), 3);
        assert_eq!(
            receipts[0].as_receipt().cumulative_gas_used,
            tampered,
            "the prefix came from the cache"
        );
    }

    /// A cached prefix ran with its refunds settled into its state, so a build whose entries for
    /// that prefix differ must re-execute from scratch: a revised refund for an already-streamed
    /// transaction, or a newest subblock without a 0x7D (no refunds so far).
    #[test_case::test_case(Some(vec![(0, 2_000), (1, 1_000)]); "prefix refund revised")]
    #[test_case::test_case(None; "newest subblock without post-exec tx")]
    fn refunded_prefix_is_not_reused_when_its_entries_change(
        second_entries: Option<Vec<(u64, u64)>>,
    ) {
        let f = RefundFixture::new();
        let block = f.base.block_number;
        let first_entries = [SDMGasEntry { index: 0, gas_refund: 1_000 }];
        let mut tx_cache = TransactionCache::<OpPrimitives>::new();

        f.build(vec![f.tx_a.clone(), post_exec_tx(block, first_entries.to_vec())], &mut tx_cache);
        let tampered = tamper_cached_first_receipt(
            &mut tx_cache,
            &f.base,
            &[B256::from(*f.tx_a.1.tx_hash())],
            &first_entries,
        );

        let mut second_txs = vec![f.tx_a.clone(), f.tx_b.clone()];
        if let Some(entries) = second_entries {
            let entries = entries
                .into_iter()
                .map(|(index, gas_refund)| SDMGasEntry { index, gas_refund })
                .collect();
            second_txs.push(post_exec_tx(block, entries));
        }
        let second = f.build(second_txs.clone(), &mut tx_cache);
        assert_ne!(
            second.pending_state.execution_outcome.result.receipts[0]
                .as_receipt()
                .cumulative_gas_used,
            tampered,
            "the stale prefix was not reused"
        );
        f.assert_matches_fresh(&second, second_txs);
    }

    /// The common transition on a real stream: subblock 0 carries only deposits, which are never
    /// refunded, so it has no 0x7D and its prefix is cached with no entries. The block's first
    /// 0x7D then arrives with entries for the new transactions only, and that build resumes from
    /// the refund-free prefix.
    #[test]
    fn first_post_exec_build_resumes_from_refund_free_prefix() {
        let f = RefundFixture::new();
        let block = f.base.block_number;
        let mut tx_cache = TransactionCache::<OpPrimitives>::new();

        f.build(vec![f.tx_a.clone()], &mut tx_cache);
        let tampered = tamper_cached_first_receipt(
            &mut tx_cache,
            &f.base,
            &[B256::from(*f.tx_a.1.tx_hash())],
            &[],
        );

        let second = f.build(
            vec![
                f.tx_a.clone(),
                f.tx_b.clone(),
                post_exec_tx(block, vec![SDMGasEntry { index: 1, gas_refund: 1_000 }]),
            ],
            &mut tx_cache,
        );
        assert_eq!(
            second.pending_state.execution_outcome.result.receipts[0]
                .as_receipt()
                .cumulative_gas_used,
            tampered,
            "the refund-free prefix came from the cache"
        );
    }

    /// Resuming the first 0x7D build from a refund-free prefix gives the same block as building
    /// it from scratch, including the new transaction's refund.
    #[test]
    fn first_post_exec_build_from_refund_free_prefix_matches_fresh() {
        let f = RefundFixture::new();
        let block = f.base.block_number;
        let mut tx_cache = TransactionCache::<OpPrimitives>::new();

        f.build(vec![f.tx_a.clone()], &mut tx_cache);
        let second_txs = vec![
            f.tx_a.clone(),
            f.tx_b.clone(),
            post_exec_tx(block, vec![SDMGasEntry { index: 1, gas_refund: 1_000 }]),
        ];
        let second = f.build(second_txs.clone(), &mut tx_cache);
        f.assert_matches_fresh(&second, second_txs);
    }
}

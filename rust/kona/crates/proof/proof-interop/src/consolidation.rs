//! Interop dependency resolution and consolidation logic.

use crate::{BootInfo, OptimisticBlock, OracleInteropProvider, PreState, TransitionState};
use alloc::{collections::BTreeSet, vec::Vec};
use alloy_consensus::{Header, Sealed};
use alloy_evm::{EvmFactory, FromRecoveredTx, FromTxWithEncoded, block::BlockExecutorFactory};
use alloy_op_evm::{
    OpBlockExecutionCtx, OpBlockExecutorFactory,
    block::{OpAlloyReceiptBuilder, OpTxEnv},
};
use alloy_primitives::{B256, Sealable};
use alloy_rpc_types_engine::PayloadAttributes;
use core::fmt::Debug;
use kona_executor::{Eip1559ValidationError, ExecutorError, StatelessL2Builder};
use kona_genesis::RollupConfig;
use kona_interop::{MessageGraph, MessageGraphError};
use kona_mpt::OrderedListWalker;
use kona_preimage::CommsClient;
use kona_proof::{errors::OracleProviderError, l2::OracleL2ChainProvider};
use kona_registry::{HashMap, ROLLUP_CONFIGS};
use op_alloy_consensus::{OpReceiptEnvelope, OpTxEnvelope, OpTxType};
use op_alloy_rpc_types_engine::OpPayloadAttributes;
use op_revm::OpSpecId;
use revm::context::BlockEnv;
use thiserror::Error;
use tracing::{error, info};

/// The [`SuperchainConsolidator`] holds a [`MessageGraph`] and is responsible for recursively
/// consolidating the blocks within the graph, per [message validity rules].
///
/// [message validity rules]: https://specs.optimism.io/interop/messaging.html#invalid-messages
#[derive(Debug)]
pub struct SuperchainConsolidator<'a, C, Evm>
where
    C: CommsClient,
{
    /// The [`BootInfo`] of the program.
    boot_info: &'a mut BootInfo,
    /// The [`OracleInteropProvider`] used for the message graph.
    interop_provider: OracleInteropProvider<C>,
    /// The [`OracleL2ChainProvider`]s used for re-execution of invalid blocks, keyed by chain ID.
    l2_providers: HashMap<u64, OracleL2ChainProvider<C>>,
    /// The inner [`EvmFactory`] to create EVM instances for re-execution of bad blocks.
    evm_factory: Evm,
    /// Chain IDs that have already been replaced with deposit-only blocks. These are skipped
    /// during validation since deposit-only blocks cannot contain executing messages.
    replaced_chains: BTreeSet<u64>,
}

impl<'a, C, Evm> SuperchainConsolidator<'a, C, Evm>
where
    C: CommsClient + Debug + Send + Sync,
    Evm: EvmFactory<Spec = OpSpecId, BlockEnv = BlockEnv> + Send + Sync + Debug + Clone + 'static,
    <Evm as EvmFactory>::Tx:
        FromTxWithEncoded<OpTxEnvelope> + FromRecoveredTx<OpTxEnvelope> + OpTxEnv,
    OpBlockExecutorFactory<OpAlloyReceiptBuilder, RollupConfig, Evm>: for<'b> BlockExecutorFactory<
            EvmFactory = Evm,
            ExecutionCtx<'b> = OpBlockExecutionCtx,
            Transaction = OpTxEnvelope,
            Receipt = OpReceiptEnvelope,
        >,
{
    /// Creates a new [`SuperchainConsolidator`] with the given providers and [Header]s.
    ///
    /// [Header]: alloy_consensus::Header
    pub const fn new(
        boot_info: &'a mut BootInfo,
        interop_provider: OracleInteropProvider<C>,
        l2_providers: HashMap<u64, OracleL2ChainProvider<C>>,
        evm_factory: Evm,
    ) -> Self {
        Self {
            boot_info,
            interop_provider,
            l2_providers,
            evm_factory,
            replaced_chains: BTreeSet::new(),
        }
    }

    /// Recursively consolidates the dependencies of the blocks within the [`MessageGraph`].
    ///
    /// This method will recurse until all invalid cross-chain dependencies have been resolved,
    /// re-executing deposit-only blocks for chains with invalid dependencies as needed.
    pub async fn consolidate(&mut self) -> Result<(), ConsolidationError> {
        info!(target: "superchain_consolidator", "Consolidating superchain");

        loop {
            match self.consolidate_once().await {
                Ok(()) => {
                    info!(target: "superchain_consolidator", "Superchain consolidation complete");
                    return Ok(());
                }
                Err(ConsolidationError::MessageGraph(
                    MessageGraphError::InvalidMessages(_) |
                    MessageGraphError::CyclicDependency { .. },
                )) => {
                    // If invalid messages or cyclic dependencies are found, continue the loop.
                    // The affected chains have been replaced with deposit-only blocks by
                    // consolidate_once, so the next iteration will exclude them.
                }
                Err(e) => {
                    error!(target: "superchain_consolidator", "Error consolidating superchain: {:?}", e);
                    return Err(e);
                }
            }
        }
    }

    /// Performs a single iteration of the consolidation process.
    ///
    /// Step-wise:
    /// 1. Derive a new [`MessageGraph`] from the current set of local safe [Header]s.
    /// 2. Resolve the [`MessageGraph`].
    /// 3. If any invalid messages are found, re-execute the bad block(s) only deposit transactions,
    ///    and bubble up the error.
    ///
    /// [Header]: alloy_consensus::Header
    async fn consolidate_once(&mut self) -> Result<(), ConsolidationError> {
        // Filter out chains that have already been replaced with deposit-only blocks.
        // Deposit-only blocks cannot contain executing messages, so they are already
        // cross-safe and do not need to be re-validated.
        let heads_to_check: HashMap<u64, Sealed<Header>> = self
            .interop_provider
            .local_safe_heads()
            .iter()
            .filter(|(chain_id, _)| !self.replaced_chains.contains(chain_id))
            .map(|(k, v)| (*k, v.clone()))
            .collect();

        // Derive the message graph from the non-replaced blocks.
        let graph = {
            let blocks = self.interop_provider.blocks_with_receipts(&heads_to_check).await?;
            MessageGraph::derive(
                &blocks,
                &self.interop_provider,
                &self.boot_info.rollup_configs,
                &self.boot_info.dependency_set,
                self.boot_info.dependency_set.get_message_expiry_window(),
            )
        };

        // Attempt to resolve the message graph. If there were any invalid messages or cyclic
        // dependencies found, re-execute the affected chains with deposit-only transactions.
        match graph.resolve().await {
            Err(MessageGraphError::InvalidMessages(invalid_chains)) => {
                self.re_execute_deposit_only(&invalid_chains.keys().copied().collect::<Vec<_>>())
                    .await?;
                return Err(MessageGraphError::InvalidMessages(invalid_chains).into());
            }
            Err(MessageGraphError::CyclicDependency { chain_ids }) => {
                self.re_execute_deposit_only(&chain_ids).await?;
                return Err(MessageGraphError::CyclicDependency { chain_ids }.into());
            }
            Err(e) => return Err(e.into()),
            Ok(()) => {}
        }

        Ok(())
    }

    /// Re-executes the original blocks, keyed by their chain IDs, with only their deposit
    /// transactions.
    async fn re_execute_deposit_only(
        &mut self,
        chain_ids: &[u64],
    ) -> Result<(), ConsolidationError> {
        for chain_id in chain_ids {
            // Find the optimistic block header for the chain ID.
            let header = self
                .interop_provider
                .local_safe_heads()
                .get(chain_id)
                .ok_or(MessageGraphError::EmptyDependencySet)?
                .clone();

            // Look up the parent header for the block.
            let parent_header =
                self.interop_provider.header_by_hash(*chain_id, header.parent_hash).await?;

            // Send a hint for the block's transactions so the host pre-fetches the trie nodes.
            self.interop_provider.hint_transactions(*chain_id, header.hash()).await?;

            // Traverse the transactions trie of the block to re-execute.
            let trie_walker = OrderedListWalker::try_new_hydrated(
                header.transactions_root,
                &self.interop_provider,
            )
            .map_err(OracleProviderError::TrieWalker)?;
            let transactions = trie_walker.into_iter().map(|(_, rlp)| rlp).collect::<Vec<_>>();

            // Fetch the rollup config + provider for the current chain ID.
            let rollup_config = ROLLUP_CONFIGS
                .get(chain_id)
                .or_else(|| self.boot_info.rollup_configs.get(chain_id))
                .ok_or(ConsolidationError::MissingRollupConfig(*chain_id))?;
            let l2_provider = self
                .l2_providers
                .get(chain_id)
                .ok_or(ConsolidationError::MissingLocalProvider(*chain_id))?;

            let PreState::TransitionState(ref mut transition_state) =
                self.boot_info.agreed_pre_state
            else {
                return Err(ConsolidationError::InvalidPreStateVariant);
            };
            let original_optimistic_block =
                pending_block_for_chain(transition_state, *chain_id, header.hash())?;

            // Filter out all transactions that are not deposits.
            let transactions = transactions
                .into_iter()
                .filter(|t| !t.is_empty() && t[0] == OpTxType::Deposit)
                .collect::<Vec<_>>();

            // Re-craft the execution payload, trimming off all non-deposit transactions.
            let deposit_only_payload = OpPayloadAttributes {
                payload_attributes: PayloadAttributes {
                    timestamp: header.timestamp,
                    prev_randao: header.mix_hash,
                    suggested_fee_recipient: header.beneficiary,
                    withdrawals: Default::default(),
                    parent_beacon_block_root: header.parent_beacon_block_root,
                    slot_number: Default::default(),
                    target_gas_limit: None,
                },
                transactions: Some(transactions),
                no_tx_pool: Some(true),
                gas_limit: Some(header.gas_limit),
                eip_1559_params: rollup_config
                    .is_holocene_active(header.timestamp)
                    .then(|| {
                        // SAFETY: After the Holocene hardfork, blocks must have the EIP-1559
                        // parameters of the chain placed within the
                        // header's `extra_data` field. This slice index +
                        // conversion cannot fail unless the protocol rules
                        // have been violated.
                        header.extra_data.get(1..9).and_then(|s| s.try_into().ok()).ok_or(
                            ExecutorError::InvalidExtraData(Eip1559ValidationError::Decode(
                                op_alloy_consensus::EIP1559ParamError::NoEIP1559Params,
                            )),
                        )
                    })
                    .transpose()?,
                min_base_fee: rollup_config
                    .is_jovian_active(header.timestamp)
                    .then(|| {
                        header
                            .extra_data
                            .get(9..17)
                            .and_then(|s| <[u8; 8]>::try_from(s).ok())
                            .map(u64::from_be_bytes)
                            .ok_or(ExecutorError::InvalidExtraData(Eip1559ValidationError::Decode(
                                op_alloy_consensus::EIP1559ParamError::MinBaseFeeNotSet,
                            )))
                    })
                    .transpose()?,
            };

            // Create a new stateless L2 block executor for the current chain.
            let mut executor = StatelessL2Builder::new(
                rollup_config,
                self.evm_factory.clone(),
                OpAlloyReceiptBuilder::default(),
                l2_provider.clone(),
                l2_provider.clone(),
                parent_header.seal_slow(),
            );

            // Execute the block and take the new header. At this point, the block is guaranteed to
            // be canonical.
            let new_header = executor.build_block(deposit_only_payload)?.header;
            let new_output_root = executor.compute_output_root()?;

            // Replace the original optimistic block with the deposit only block.
            *original_optimistic_block = OptimisticBlock::new(new_header.hash(), new_output_root);

            // Replace the original header with the new header and mark the chain as replaced.
            self.interop_provider.replace_local_safe_head(*chain_id, new_header);
            self.replaced_chains.insert(*chain_id);
        }

        Ok(())
    }
}

/// Returns the pending block positionally associated with `chain_id`, after verifying that it
/// matches the chain-keyed local-safe header.
fn pending_block_for_chain(
    transition_state: &mut TransitionState,
    chain_id: u64,
    expected_block_hash: B256,
) -> Result<&mut OptimisticBlock, ConsolidationError> {
    let pending_block = transition_state
        .pre_state
        .output_roots
        .iter()
        .zip(transition_state.pending_progress.iter_mut())
        .find_map(|(pre_state_output, pending_block)| {
            (pre_state_output.chain_id == chain_id).then_some(pending_block)
        })
        .ok_or(ConsolidationError::MissingPendingBlock(chain_id))?;

    if pending_block.block_hash != expected_block_hash {
        return Err(ConsolidationError::PendingBlockHashMismatch {
            chain_id,
            expected: expected_block_hash,
            actual: pending_block.block_hash,
        });
    }

    Ok(pending_block)
}

/// An error type for the [`SuperchainConsolidator`] struct.
#[derive(Debug, Error)]
pub enum ConsolidationError {
    /// An invalid pre-state variant was passed to the consolidator.
    #[error("Invalid PreState variant")]
    InvalidPreStateVariant,
    /// Missing a rollup configuration.
    #[error("Missing rollup configuration for chain ID {0}")]
    MissingRollupConfig(u64),
    /// Missing a local L2 chain provider.
    #[error("Missing local L2 chain provider for chain ID {0}")]
    MissingLocalProvider(u64),
    /// Missing pending progress for a chain.
    #[error("Missing pending progress for chain ID {0}")]
    MissingPendingBlock(u64),
    /// The positionally associated pending block does not match the chain-keyed local-safe header.
    #[error(
        "Pending block hash {actual} for chain ID {chain_id} does not match local-safe block {expected}"
    )]
    PendingBlockHashMismatch {
        /// Chain ID of the pending block.
        chain_id: u64,
        /// Block hash from the chain-keyed local-safe header.
        expected: B256,
        /// Block hash from the positionally associated pending progress.
        actual: B256,
    },
    /// An error occurred during consolidation.
    #[error(transparent)]
    MessageGraph(#[from] MessageGraphError<OracleProviderError>),
    /// An error occurred during execution.
    #[error(transparent)]
    Executor(#[from] ExecutorError),
    /// An error occurred during RLP decoding.
    #[error(transparent)]
    OracleProvider(#[from] OracleProviderError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        TRANSITION_STATE_MAX_STEPS,
        test_util::{
            MockCommsClient, boot_info, insert_ordered_trie, insert_test_header,
            insert_test_receipts,
        },
    };
    use alloc::sync::Arc;
    use alloy_consensus::{SignableTransaction, TrieAccount, TxEip1559};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_op_evm::{OpEvmFactory, OpTx};
    use alloy_primitives::{Address, B64, B256, Bytes, Signature, TxKind, b64, keccak256};
    use kona_genesis::{ChainDependency, Predeploys};
    use kona_interop::{
        ChainBuilder, DependencySet, ExecutingMessageBuilder, OutputRootWithChain, SuperRoot,
    };
    use kona_mpt::{Nibbles, TrieNode};
    use kona_preimage::PreimageKey;
    use op_alloy_consensus::{TxDeposit, encode_jovian_extra_data};

    #[test]
    fn pending_block_selection_uses_chain_position_when_hashes_match() {
        let shared_block_hash = B256::from([0x11; 32]);
        let first_output_root = B256::from([0x21; 32]);
        let second_output_root = B256::from([0x22; 32]);
        let replacement_output_root = B256::from([0x33; 32]);
        let mut transition_state = TransitionState::new(
            SuperRoot::new(
                100,
                alloc::vec![
                    OutputRootWithChain::new(10, B256::from([0x01; 32])),
                    OutputRootWithChain::new(20, B256::from([0x02; 32])),
                ],
            ),
            alloc::vec![
                OptimisticBlock::new(shared_block_hash, first_output_root),
                OptimisticBlock::new(shared_block_hash, second_output_root),
            ],
            TRANSITION_STATE_MAX_STEPS,
        );

        let selected =
            pending_block_for_chain(&mut transition_state, 20, shared_block_hash).unwrap();
        selected.output_root = replacement_output_root;

        assert_eq!(transition_state.pending_progress[0].output_root, first_output_root);
        assert_eq!(transition_state.pending_progress[1].output_root, replacement_output_root);
    }

    #[test]
    fn pending_block_selection_rejects_header_hash_mismatch() {
        let pending_block_hash = B256::from([0x11; 32]);
        let local_safe_block_hash = B256::from([0x22; 32]);
        let mut transition_state = TransitionState::new(
            SuperRoot::new(100, alloc::vec![OutputRootWithChain::new(10, B256::from([0x01; 32]))]),
            alloc::vec![OptimisticBlock::new(pending_block_hash, B256::from([0x02; 32]))],
            TRANSITION_STATE_MAX_STEPS,
        );

        let err =
            pending_block_for_chain(&mut transition_state, 10, local_safe_block_hash).unwrap_err();

        assert!(matches!(
            err,
            ConsolidationError::PendingBlockHashMismatch {
                chain_id: 10,
                expected,
                actual,
            } if expected == local_safe_block_hash && actual == pending_block_hash
        ));
    }

    #[test]
    fn pending_block_selection_rejects_missing_chain() {
        let block_hash = B256::from([0x11; 32]);
        let mut transition_state = TransitionState::new(
            SuperRoot::new(100, alloc::vec![OutputRootWithChain::new(10, B256::from([0x01; 32]))]),
            alloc::vec![OptimisticBlock::new(block_hash, B256::from([0x02; 32]))],
            TRANSITION_STATE_MAX_STEPS,
        );

        let err = pending_block_for_chain(&mut transition_state, 20, block_hash).unwrap_err();

        assert!(matches!(err, ConsolidationError::MissingPendingBlock(20)));
    }

    #[test]
    fn pending_block_selection_rejects_truncated_pending_progress() {
        let block_hash = B256::from([0x11; 32]);
        let mut transition_state = TransitionState::new(
            SuperRoot::new(
                100,
                alloc::vec![
                    OutputRootWithChain::new(10, B256::from([0x01; 32])),
                    OutputRootWithChain::new(20, B256::from([0x02; 32])),
                ],
            ),
            alloc::vec![OptimisticBlock::new(block_hash, B256::from([0x03; 32]))],
            TRANSITION_STATE_MAX_STEPS,
        );

        let err = pending_block_for_chain(&mut transition_state, 20, block_hash).unwrap_err();

        assert!(matches!(err, ConsolidationError::MissingPendingBlock(20)));
    }

    /// A chain with an invalid executing message takes a deposit-only block, and so does a chain
    /// that executes a message from the replaced block. The oracle holds the receipts of the
    /// deposit-only block but not its header, so `consolidate` returns `Ok` only if later rounds
    /// skip the replaced chains.
    #[tokio::test(flavor = "multi_thread")]
    async fn consolidate_replaces_invalid_blocks_with_deposit_only_blocks() {
        // Absent from the superchain registry, which re-execution reads before the boot info.
        const INITIATING_CHAIN: u64 = 0xdead_0001;
        const EXECUTING_CHAIN: u64 = 0xdead_0002;
        const DEPENDENT_CHAIN: u64 = 0xdead_0003;
        const CHAINS: [u64; 3] = [INITIATING_CHAIN, EXECUTING_CHAIN, DEPENDENT_CHAIN];
        const BLOCK_TIME: u64 = 2;
        const HEAD_NUMBER: u64 = 2;
        const HEAD_TIMESTAMP: u64 = HEAD_NUMBER * BLOCK_TIME;
        const GAS_LIMIT: u64 = 30_000_000;
        // Denominator 8, elasticity 2: not the chain default, which zero parameters fall back to.
        const EIP_1559_PARAMS: B64 = b64!("0000000800000002");
        const MIN_BASE_FEE: u64 = 7;
        let beneficiary = Address::repeat_byte(0xfe);
        let prev_randao = B256::repeat_byte(0x44);
        let parent_beacon_block_root = B256::repeat_byte(0x55);

        let mut rollup_config = RollupConfig { block_time: BLOCK_TIME, ..Default::default() };
        rollup_config.hardforks.lagoon_time = Some(0);
        let base_fee_defaults = rollup_config.chain_op_config.post_canyon_params();
        let extra_data =
            encode_jovian_extra_data(EIP_1559_PARAMS, base_fee_defaults, MIN_BASE_FEE).unwrap();
        let mut client = MockCommsClient::default();
        let message = |chain_id, payload: &[u8]| {
            ExecutingMessageBuilder::default()
                .with_message_hash(keccak256(payload))
                .with_origin_chain_id(chain_id)
                .with_origin_block_number(HEAD_NUMBER)
                .with_origin_timestamp(HEAD_TIMESTAMP)
        };

        let mut initiating = ChainBuilder::default();
        initiating.add_initiating_message(b"initiating".to_vec().into());
        let receipts_root = insert_test_receipts(&mut client, &initiating.receipts);
        let initiating_head = insert_test_header(
            &mut client,
            Header {
                number: HEAD_NUMBER,
                timestamp: HEAD_TIMESTAMP,
                receipts_root,
                ..Default::default()
            },
        );

        // The withdrawals root and the output root read the storage root of the message passer.
        let state = TrieNode::Leaf {
            prefix: Nibbles::unpack(keccak256(Predeploys::L2_TO_L1_MESSAGE_PASSER)),
            value: alloy_rlp::encode(TrieAccount::default()).into(),
        };
        let state_root = state.blind();
        client
            .preimages
            .insert(PreimageKey::new_keccak256(*state_root).into(), alloy_rlp::encode(&state));
        let parent = insert_test_header(
            &mut client,
            Header {
                number: HEAD_NUMBER - 1,
                timestamp: HEAD_TIMESTAMP - BLOCK_TIME,
                state_root,
                extra_data: extra_data.clone(),
                ..Default::default()
            },
        );

        let deposit: Bytes = TxDeposit {
            to: TxKind::Call(Address::repeat_byte(0xbb)),
            gas_limit: 21_000,
            ..Default::default()
        }
        .encoded_2718()
        .into();
        let user_transaction: Bytes =
            OpTxEnvelope::Eip1559(TxEip1559::default().into_signed(Signature::test_signature()))
                .encoded_2718()
                .into();
        let transactions_root = insert_ordered_trie(
            &mut client,
            &[deposit.clone(), user_transaction],
            |transaction, out| out.put_slice(transaction),
        );
        let mut executing = ChainBuilder::default();
        executing
            .add_initiating_message(b"executing".to_vec().into())
            .add_executing_message(message(INITIATING_CHAIN, b"not initiating"));
        let receipts_root = insert_test_receipts(&mut client, &executing.receipts);
        let executing_head = insert_test_header(
            &mut client,
            Header {
                parent_hash: parent.hash(),
                number: HEAD_NUMBER,
                timestamp: HEAD_TIMESTAMP,
                beneficiary,
                mix_hash: prev_randao,
                gas_limit: GAS_LIMIT,
                transactions_root,
                receipts_root,
                extra_data,
                // Consolidation reads none of the next four fields. The header RLP places
                // optional fields by position, so they must be present before the beacon root.
                base_fee_per_gas: Some(0),
                withdrawals_root: Some(B256::ZERO),
                blob_gas_used: Some(0),
                excess_blob_gas: Some(0),
                parent_beacon_block_root: Some(parent_beacon_block_root),
                ..Default::default()
            },
        );

        // The same block as the executing head except for its receipts, so its deposit-only block
        // is the same. Its message is valid until the executing head is replaced.
        let mut dependent = ChainBuilder::default();
        dependent.add_executing_message(message(EXECUTING_CHAIN, b"executing"));
        let receipts_root = insert_test_receipts(&mut client, &dependent.receipts);
        let dependent_head = insert_test_header(
            &mut client,
            Header { receipts_root, ..executing_head.inner().clone() },
        );

        let initiating_block =
            OptimisticBlock::new(initiating_head.hash(), B256::repeat_byte(0x01));
        let super_root = SuperRoot::new(
            HEAD_TIMESTAMP - 1,
            CHAINS.map(|chain_id| OutputRootWithChain::new(chain_id, B256::ZERO)).into(),
        );
        let mut boot = BootInfo {
            agreed_pre_state: PreState::TransitionState(TransitionState::new(
                super_root.clone(),
                alloc::vec![
                    initiating_block.clone(),
                    OptimisticBlock::new(executing_head.hash(), B256::repeat_byte(0x02)),
                    OptimisticBlock::new(dependent_head.hash(), B256::repeat_byte(0x03)),
                ],
                TRANSITION_STATE_MAX_STEPS,
            )),
            dependency_set: DependencySet {
                dependencies: CHAINS.map(|chain_id| (chain_id, ChainDependency {})).into(),
                override_message_expiry_window: None,
            },
            ..boot_info(
                CHAINS.map(|chain_id| (chain_id, rollup_config.clone())).into_iter().collect(),
            )
        };

        // Re-execution reads this copy of the oracle. The message graph reads `client`, which
        // also takes the receipts of the deposit-only block.
        let l2_provider = OracleL2ChainProvider::new(
            parent.hash(),
            Arc::new(rollup_config.clone()),
            Arc::new(client.clone()),
        );

        let mut executor = StatelessL2Builder::new(
            &rollup_config,
            OpEvmFactory::<OpTx>::default(),
            OpAlloyReceiptBuilder::default(),
            l2_provider.clone(),
            l2_provider.clone(),
            parent,
        );
        let deposit_only = executor
            .build_block(OpPayloadAttributes {
                payload_attributes: PayloadAttributes {
                    timestamp: HEAD_TIMESTAMP,
                    prev_randao,
                    suggested_fee_recipient: beneficiary,
                    parent_beacon_block_root: Some(parent_beacon_block_root),
                    ..Default::default()
                },
                transactions: Some(alloc::vec![deposit]),
                gas_limit: Some(GAS_LIMIT),
                eip_1559_params: Some(EIP_1559_PARAMS),
                min_base_fee: Some(MIN_BASE_FEE),
                ..Default::default()
            })
            .unwrap();
        let deposit_only_block = OptimisticBlock::new(
            deposit_only.header.hash(),
            executor.compute_output_root().unwrap(),
        );
        // The message of the dependent chain is checked against the receipts of this block.
        insert_test_receipts(&mut client, &deposit_only.execution_result.receipts);

        let heads = [
            (INITIATING_CHAIN, initiating_head),
            (EXECUTING_CHAIN, executing_head),
            (DEPENDENT_CHAIN, dependent_head),
        ]
        .into_iter()
        .collect();
        let interop_provider = OracleInteropProvider::new(Arc::new(client), boot.clone(), heads);
        SuperchainConsolidator::new(
            &mut boot,
            interop_provider,
            [EXECUTING_CHAIN, DEPENDENT_CHAIN]
                .map(|chain_id| (chain_id, l2_provider.clone()))
                .into_iter()
                .collect(),
            OpEvmFactory::<OpTx>::default(),
        )
        .consolidate()
        .await
        .unwrap();

        assert_eq!(
            boot.agreed_pre_state,
            PreState::TransitionState(TransitionState::new(
                super_root,
                alloc::vec![initiating_block, deposit_only_block.clone(), deposit_only_block],
                TRANSITION_STATE_MAX_STEPS,
            ))
        );
    }
}

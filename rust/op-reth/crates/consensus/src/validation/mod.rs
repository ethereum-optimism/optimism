//! Verification of blocks w.r.t. Optimism hardforks.

pub mod canyon;
pub mod isthmus;

// Re-export the decode_holocene_base_fee function for compatibility
use reth_execution_types::BlockExecutionResult;
pub use reth_optimism_chainspec::decode_holocene_base_fee;

use crate::proof::calculate_receipt_root_optimism;
use alloc::vec::Vec;
use alloy_consensus::{BlockHeader, EMPTY_OMMER_ROOT_HASH, TxReceipt};
use alloy_eips::Encodable2718;
use alloy_primitives::{B256, Bloom, Bytes};
use alloy_trie::EMPTY_ROOT_HASH;
use reth_chainspec::EthereumHardforks;
use reth_consensus::ConsensusError;
use reth_ethereum_consensus::compare_receipts_root_and_logs_bloom;
use reth_optimism_chainspec::OpChainSpec;
use reth_optimism_forks::OpHardforks;
use reth_optimism_primitives::OpReceipt;
use reth_primitives_traits::{BlockBody, GotExpected, receipt::gas_spent_by_transactions};

/// UPSTREAM-MIRROR(copy): reth@op-v2.8.1-1
/// `reth_consensus_common::validation::validate_body_against_header`
///
/// Copies the generic body/header checks and replaces withdrawals-root handling after Isthmus.
/// Ensures the block response data matches the header.
///
/// This ensures the body response items match the header's hashes:
///   - ommer hash
///   - transaction root
///   - withdrawals root: the body's withdrawals root must only match the header's before isthmus
pub fn validate_body_against_header_op<B, H>(
    chain_spec: &OpChainSpec,
    body: &B,
    header: &H,
) -> Result<(), ConsensusError>
where
    B: BlockBody,
    H: reth_primitives_traits::BlockHeader,
{
    let ommers_hash = body.calculate_ommers_root();
    if Some(header.ommers_hash()) != ommers_hash {
        return Err(ConsensusError::BodyOmmersHashDiff(
            GotExpected {
                got: ommers_hash.unwrap_or(EMPTY_OMMER_ROOT_HASH),
                expected: header.ommers_hash(),
            }
            .into(),
        ));
    }

    let tx_root = body.calculate_tx_root();
    if header.transactions_root() != tx_root {
        return Err(ConsensusError::BodyTransactionRootDiff(
            GotExpected { got: tx_root, expected: header.transactions_root() }.into(),
        ));
    }

    match (header.withdrawals_root(), body.calculate_withdrawals_root()) {
        (Some(header_withdrawals_root), Some(withdrawals_root)) => {
            // after isthmus, the withdrawals root field is repurposed and no longer mirrors the
            // withdrawals root computed from the body
            if chain_spec.is_isthmus_active_at_timestamp(header.timestamp()) {
                // After isthmus we only ensure that the body has empty withdrawals
                if withdrawals_root != EMPTY_ROOT_HASH {
                    return Err(ConsensusError::BodyWithdrawalsRootDiff(
                        GotExpected { got: withdrawals_root, expected: EMPTY_ROOT_HASH }.into(),
                    ));
                }
            } else {
                // before isthmus we ensure that the header root matches the body
                if withdrawals_root != header_withdrawals_root {
                    return Err(ConsensusError::BodyWithdrawalsRootDiff(
                        GotExpected { got: withdrawals_root, expected: header_withdrawals_root }
                            .into(),
                    ));
                }
            }
        }
        (None, None) => {
            // this is ok because we assume the fork is not active in this case
        }
        _ => return Err(ConsensusError::WithdrawalsRootUnexpected),
    }

    Ok(())
}

/// UPSTREAM-MIRROR(copy): reth@op-v2.8.1-1
/// `reth_ethereum_consensus::validation::validate_block_post_execution`
///
/// Copies upstream post-execution validation with OP receipt roots and Jovian DA accounting.
/// Validate a block with regard to execution results:
///
/// - Compares the receipts root in the block header to the block body
/// - Compares the gas used in the block header to the actual gas usage after execution
///
/// If `receipt_root_bloom` is provided, the pre-computed receipt root and logs bloom are used
/// instead of computing them from the receipts, except between Regolith and Canyon, where the
/// receipt root omits the deposit nonce and a pre-computed root is wrong.
pub fn validate_block_post_execution(
    header: impl BlockHeader,
    chain_spec: &OpChainSpec,
    result: &BlockExecutionResult<OpReceipt>,
    receipt_root_bloom: Option<(B256, Bloom)>,
) -> Result<(), ConsensusError> {
    // Validate that the blob gas used is present and correctly computed if Jovian is active.
    if chain_spec.is_jovian_active_at_timestamp(header.timestamp()) {
        let computed_blob_gas_used = result.blob_gas_used;
        let header_blob_gas_used =
            header.blob_gas_used().ok_or(ConsensusError::BlobGasUsedMissing)?;

        if computed_blob_gas_used != header_blob_gas_used {
            return Err(ConsensusError::BlobGasUsedDiff(GotExpected {
                got: computed_blob_gas_used,
                expected: header_blob_gas_used,
            }));
        }
    }

    let receipts = &result.receipts;

    // Before Byzantium, receipts contained state root that would mean that expensive
    // operation as hashing that is required for state root got calculated in every
    // transaction This was replaced with is_success flag.
    // See more about EIP here: https://eips.ethereum.org/EIPS/eip-658
    if chain_spec.is_byzantium_active_at_block(header.number()) {
        // Between Regolith and Canyon the receipt root omits the deposit nonce of deposit
        // receipts (see `calculate_receipt_root_optimism`). A pre-computed root comes from
        // reth's engine tree, which encodes each receipt as it is, so in that window it does
        // not match the header of a valid block and must be computed here instead.
        let strips_deposit_nonce = chain_spec.is_regolith_active_at_timestamp(header.timestamp()) &&
            !chain_spec.is_canyon_active_at_timestamp(header.timestamp());
        let receipt_root_bloom = receipt_root_bloom.filter(|_| !strips_deposit_nonce);

        let result = if let Some((receipts_root, logs_bloom)) = receipt_root_bloom {
            compare_receipts_root_and_logs_bloom(
                receipts_root,
                logs_bloom,
                header.receipts_root(),
                header.logs_bloom(),
            )
        } else {
            verify_receipts_optimism(
                header.receipts_root(),
                header.logs_bloom(),
                receipts,
                chain_spec,
                header.timestamp(),
            )
        };

        if let Err(error) = result {
            let receipts = receipts
                .iter()
                .map(|r| Bytes::from(r.with_bloom_ref().encoded_2718()))
                .collect::<Vec<_>>();
            tracing::debug!(%error, ?receipts, "receipts verification failed");
            return Err(error);
        }
    }

    // Check if gas used matches the value set in header.
    let cumulative_gas_used =
        receipts.last().map(|receipt| receipt.cumulative_gas_used()).unwrap_or(0);
    if header.gas_used() != cumulative_gas_used {
        return Err(ConsensusError::BlockGasUsed {
            gas: GotExpected { got: cumulative_gas_used, expected: header.gas_used() },
            gas_spent_by_tx: gas_spent_by_transactions(receipts),
        });
    }

    Ok(())
}

/// UPSTREAM-MIRROR(copy): reth@op-v2.8.1-1 `reth_ethereum_consensus::validation::verify_receipts`
///
/// Copies the upstream helper, substituting OP receipt-root calculation.
/// Verify the calculated receipts root against the expected receipts root.
fn verify_receipts_optimism(
    expected_receipts_root: B256,
    expected_logs_bloom: Bloom,
    receipts: &[OpReceipt],
    chain_spec: &OpChainSpec,
    timestamp: u64,
) -> Result<(), ConsensusError> {
    // Calculate receipts root.
    let receipts_with_bloom = receipts.iter().map(TxReceipt::with_bloom_ref).collect::<Vec<_>>();
    let receipts_root =
        calculate_receipt_root_optimism(&receipts_with_bloom, chain_spec, timestamp);

    // Calculate header logs bloom.
    let logs_bloom = receipts_with_bloom.iter().fold(Bloom::ZERO, |bloom, r| bloom | r.bloom_ref());

    compare_receipts_root_and_logs_bloom(
        receipts_root,
        logs_bloom,
        expected_receipts_root,
        expected_logs_bloom,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Header, Receipt};
    use alloy_eips::eip7685::Requests;
    use alloy_primitives::{Bytes, U256, b256, hex};
    use op_alloy_consensus::{OpDepositReceipt, OpTxEnvelope, encode_jovian_extra_data};
    use reth_chainspec::{BaseFeeParams, ChainSpec, EthChainSpec, ForkCondition, Hardfork};
    use reth_optimism_chainspec::{OP_SEPOLIA, OpChainSpec, OpChainSpecBuilder};
    use reth_optimism_forks::OpHardfork;
    use reth_optimism_primitives::{DepositReceipt, OpReceipt};
    use reth_trie_common::ordered_root::OrderedTrieRootEncodedBuilder;
    use std::sync::Arc;

    const HOLOCENE_TIMESTAMP: u64 = 1700000000;
    const ISTHMUS_TIMESTAMP: u64 = 1750000000;
    const JOVIAN_TIMESTAMP: u64 = 1800000000;
    const BLOCK_TIME_SECONDS: u64 = 2;

    fn holocene_chainspec() -> Arc<OpChainSpec> {
        let mut hardforks = OP_SEPOLIA.inner.hardforks.clone();
        hardforks
            .insert(OpHardfork::Holocene.boxed(), ForkCondition::Timestamp(HOLOCENE_TIMESTAMP));
        Arc::new(OpChainSpec {
            inner: ChainSpec {
                chain: OP_SEPOLIA.inner.chain,
                genesis: OP_SEPOLIA.inner.genesis.clone(),
                genesis_header: OP_SEPOLIA.inner.genesis_header.clone(),
                paris_block_and_final_difficulty: Some((0, U256::from(0))),
                hardforks,
                base_fee_params: OP_SEPOLIA.inner.base_fee_params.clone(),
                prune_delete_limit: 10000,
                ..Default::default()
            },
        })
    }

    fn isthmus_chainspec() -> OpChainSpec {
        let mut chainspec = OP_SEPOLIA.as_ref().clone();
        chainspec
            .inner
            .hardforks
            .insert(OpHardfork::Isthmus.boxed(), ForkCondition::Timestamp(ISTHMUS_TIMESTAMP));
        chainspec
    }

    fn jovian_chainspec() -> OpChainSpec {
        let mut chainspec = OP_SEPOLIA.as_ref().clone();
        chainspec
            .inner
            .hardforks
            .insert(OpHardfork::Jovian.boxed(), ForkCondition::Timestamp(JOVIAN_TIMESTAMP));
        chainspec
    }

    #[test]
    fn test_get_base_fee_pre_holocene() {
        let op_chain_spec = OP_SEPOLIA.clone();
        let parent = Header {
            base_fee_per_gas: Some(1),
            gas_used: 15763614,
            gas_limit: 144000000,
            ..Default::default()
        };
        let base_fee =
            reth_optimism_chainspec::OpChainSpec::next_block_base_fee(&op_chain_spec, &parent, 0);
        assert_eq!(
            base_fee.unwrap(),
            op_chain_spec.next_block_base_fee(&parent, 0).unwrap_or_default()
        );
    }

    #[test]
    fn test_get_base_fee_holocene_extra_data_not_set() {
        let op_chain_spec = holocene_chainspec();
        let parent = Header {
            base_fee_per_gas: Some(1),
            gas_used: 15763614,
            gas_limit: 144000000,
            timestamp: HOLOCENE_TIMESTAMP + 3,
            extra_data: Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 0, 0]),
            ..Default::default()
        };
        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &op_chain_spec,
            &parent,
            HOLOCENE_TIMESTAMP + 5,
        );
        // An all-zero Holocene extraData encodes a zero denominator/elasticity, which is invalid
        // per the Holocene header rules, so no base fee can be derived.
        assert_eq!(base_fee, None);
    }

    #[test]
    fn test_get_base_fee_holocene_extra_data_set() {
        let parent = Header {
            base_fee_per_gas: Some(1),
            gas_used: 15763614,
            gas_limit: 144000000,
            extra_data: Bytes::from_static(&[0, 0, 0, 0, 8, 0, 0, 0, 8]),
            timestamp: HOLOCENE_TIMESTAMP + 3,
            ..Default::default()
        };

        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &holocene_chainspec(),
            &parent,
            HOLOCENE_TIMESTAMP + 5,
        );
        assert_eq!(
            base_fee.unwrap(),
            parent
                .next_block_base_fee(BaseFeeParams::new(0x00000008, 0x00000008))
                .unwrap_or_default()
        );
    }

    // <https://sepolia.basescan.org/block/19773628>
    #[test]
    fn test_get_base_fee_holocene_extra_data_set_op_sepolia() {
        let parent = Header {
            base_fee_per_gas: Some(507),
            gas_used: 4847634,
            gas_limit: 60000000,
            extra_data: hex!("00000000fa0000000a").into(),
            timestamp: 1735315544,
            ..Default::default()
        };

        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &*OP_SEPOLIA,
            &parent,
            1735315546,
        )
        .unwrap();
        assert_eq!(base_fee, 507);
    }

    #[test]
    fn test_get_base_fee_holocene_extra_data_set_and_min_base_fee_set() {
        const MIN_BASE_FEE: u64 = 10;

        let mut extra_data = Vec::new();
        // eip1559 params
        extra_data.append(&mut hex!("00000000fa0000000a").to_vec());
        // min base fee
        extra_data.append(&mut MIN_BASE_FEE.to_be_bytes().to_vec());
        let extra_data = Bytes::from(extra_data);

        let parent = Header {
            base_fee_per_gas: Some(507),
            gas_used: 4847634,
            gas_limit: 60000000,
            extra_data,
            timestamp: 1735315544,
            ..Default::default()
        };

        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &*OP_SEPOLIA,
            &parent,
            1735315546,
        );
        assert_eq!(base_fee, None);
    }

    /// The version byte for Jovian is 1.
    const JOVIAN_EXTRA_DATA_VERSION_BYTE: u8 = 1;

    #[test]
    fn test_get_base_fee_jovian_extra_data_and_min_base_fee_not_set() {
        let op_chain_spec = jovian_chainspec();

        let mut extra_data = Vec::new();
        extra_data.push(JOVIAN_EXTRA_DATA_VERSION_BYTE);
        // eip1559 params
        extra_data.append(&mut [0_u8; 8].to_vec());
        let extra_data = Bytes::from(extra_data);

        let parent = Header {
            base_fee_per_gas: Some(1),
            gas_used: 15763614,
            gas_limit: 144000000,
            timestamp: JOVIAN_TIMESTAMP,
            extra_data,
            ..Default::default()
        };
        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &op_chain_spec,
            &parent,
            JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS,
        );
        assert_eq!(base_fee, None);
    }

    /// After Jovian, the next block base fee cannot be less than the minimum base fee.
    #[test]
    fn test_get_base_fee_jovian_default_extra_data_and_min_base_fee() {
        const CURR_BASE_FEE: u64 = 1;
        const MIN_BASE_FEE: u64 = 10;

        // A real header never carries raw (0, 0) eip1559 params: zero payload-attribute params are
        // encoded as the chain's default params. Build the parent's extraData the same way.
        let extra_data = encode_jovian_extra_data(
            [0u8; 8].into(),
            jovian_chainspec().base_fee_params_at_timestamp(JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS),
            MIN_BASE_FEE,
        )
        .unwrap();

        let op_chain_spec = jovian_chainspec();
        let parent = Header {
            base_fee_per_gas: Some(CURR_BASE_FEE),
            gas_used: 15763614,
            gas_limit: 144000000,
            timestamp: JOVIAN_TIMESTAMP,
            extra_data,
            ..Default::default()
        };
        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &op_chain_spec,
            &parent,
            JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS,
        );
        assert_eq!(base_fee, Some(MIN_BASE_FEE));
    }

    /// After Jovian, the next block base fee cannot be less than the minimum base fee.
    #[test]
    fn test_jovian_min_base_fee_cannot_decrease() {
        const MIN_BASE_FEE: u64 = 10;

        // A real header never carries raw (0, 0) eip1559 params: zero payload-attribute params are
        // encoded as the chain's default params. Build the parent's extraData the same way.
        let extra_data = encode_jovian_extra_data(
            [0u8; 8].into(),
            jovian_chainspec().base_fee_params_at_timestamp(JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS),
            MIN_BASE_FEE,
        )
        .unwrap();

        let op_chain_spec = jovian_chainspec();

        // If we're currently at the minimum base fee, the next block base fee cannot decrease.
        let parent = Header {
            base_fee_per_gas: Some(MIN_BASE_FEE),
            gas_used: 10,
            gas_limit: 144000000,
            timestamp: JOVIAN_TIMESTAMP,
            extra_data: extra_data.clone(),
            ..Default::default()
        };
        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &op_chain_spec,
            &parent,
            JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS,
        );
        assert_eq!(base_fee, Some(MIN_BASE_FEE));

        // The next block can increase the base fee
        let parent = Header {
            base_fee_per_gas: Some(MIN_BASE_FEE),
            gas_used: 144000000,
            gas_limit: 144000000,
            timestamp: JOVIAN_TIMESTAMP,
            extra_data,
            ..Default::default()
        };
        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &op_chain_spec,
            &parent,
            JOVIAN_TIMESTAMP + 2 * BLOCK_TIME_SECONDS,
        );
        assert_eq!(base_fee, Some(MIN_BASE_FEE + 1));
    }

    #[test]
    fn test_jovian_base_fee_can_decrease_if_above_min_base_fee() {
        const MIN_BASE_FEE: u64 = 10;

        // A real header never carries raw (0, 0) eip1559 params: zero payload-attribute params are
        // encoded as the chain's default params. Build the parent's extraData the same way.
        let extra_data = encode_jovian_extra_data(
            [0u8; 8].into(),
            jovian_chainspec().base_fee_params_at_timestamp(JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS),
            MIN_BASE_FEE,
        )
        .unwrap();

        let op_chain_spec = jovian_chainspec();

        let parent = Header {
            base_fee_per_gas: Some(100 * MIN_BASE_FEE),
            gas_used: 10,
            gas_limit: 144000000,
            timestamp: JOVIAN_TIMESTAMP,
            extra_data,
            ..Default::default()
        };
        let base_fee = reth_optimism_chainspec::OpChainSpec::next_block_base_fee(
            &op_chain_spec,
            &parent,
            JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS,
        )
        .unwrap();
        assert_eq!(
            base_fee,
            op_chain_spec
                .inner
                .next_block_base_fee(&parent, JOVIAN_TIMESTAMP + BLOCK_TIME_SECONDS)
                .unwrap()
        );
    }

    #[test]
    fn body_against_header_isthmus() {
        let chainspec = isthmus_chainspec();
        let header = Header {
            base_fee_per_gas: Some(507),
            gas_used: 4847634,
            gas_limit: 60000000,
            extra_data: hex!("00000000fa0000000a").into(),
            timestamp: 1800000000,
            withdrawals_root: Some(b256!(
                "0x611e1d75cbb77fa782d79485a8384e853bc92e56883c313a51e3f9feef9a9a71"
            )),
            ..Default::default()
        };
        let mut body = alloy_consensus::BlockBody::<OpTxEnvelope> {
            transactions: vec![],
            ommers: vec![],
            withdrawals: Some(Default::default()),
        };
        validate_body_against_header_op(&chainspec, &body, &header).unwrap();

        body.withdrawals.take();
        validate_body_against_header_op(&chainspec, &body, &header).unwrap_err();
    }

    #[test]
    fn test_jovian_blob_gas_used_validation() {
        const BLOB_GAS_USED: u64 = 1000;
        const GAS_USED: u64 = 5000;

        let chainspec = jovian_chainspec();
        let header = Header {
            timestamp: JOVIAN_TIMESTAMP,
            blob_gas_used: Some(BLOB_GAS_USED),
            ..Default::default()
        };

        let result = BlockExecutionResult::<OpReceipt> {
            blob_gas_used: BLOB_GAS_USED,
            receipts: vec![],
            requests: Requests::default(),
            gas_used: GAS_USED,
        };
        validate_block_post_execution(&header, &chainspec, &result, None).unwrap();
    }

    #[test]
    fn test_jovian_blob_gas_used_validation_mismatched() {
        const BLOB_GAS_USED: u64 = 1000;
        const GAS_USED: u64 = 5000;

        let chainspec = jovian_chainspec();
        let header = Header {
            timestamp: JOVIAN_TIMESTAMP,
            blob_gas_used: Some(BLOB_GAS_USED + 1),
            ..Default::default()
        };

        let result = BlockExecutionResult::<OpReceipt> {
            blob_gas_used: BLOB_GAS_USED,
            receipts: vec![],
            requests: Requests::default(),
            gas_used: GAS_USED,
        };
        assert!(matches!(
            validate_block_post_execution(&header, &chainspec, &result, None).unwrap_err(),
            ConsensusError::BlobGasUsedDiff(diff)
                if diff.got == BLOB_GAS_USED && diff.expected == BLOB_GAS_USED + 1
        ));
    }

    const DEPOSIT_GAS_USED: u64 = 46913;

    /// The receipts of a block with one deposit. Execution sets the deposit nonce from Regolith
    /// on and the deposit receipt version from Canyon on.
    fn deposit_receipts(
        deposit_nonce: Option<u64>,
        deposit_receipt_version: Option<u64>,
    ) -> Vec<OpReceipt> {
        vec![OpReceipt::Deposit(OpDepositReceipt {
            inner: Receipt {
                status: true.into(),
                cumulative_gas_used: DEPOSIT_GAS_USED,
                logs: vec![],
            },
            deposit_nonce,
            deposit_receipt_version,
        })]
    }

    /// The receipts root and logs bloom that reth's engine tree computes while it executes a
    /// block (`ReceiptRootTaskHandle::run`): it encodes each receipt as it is, so the deposit
    /// nonce is included.
    fn engine_tree_receipt_root_bloom(receipts: &[OpReceipt]) -> (B256, Bloom) {
        let mut builder = OrderedTrieRootEncodedBuilder::new();
        let mut logs_bloom = Bloom::ZERO;
        for receipt in receipts {
            let receipt = receipt.with_bloom_ref();
            logs_bloom |= *receipt.bloom_ref();
            builder.push_next(&receipt.encoded_2718());
        }
        (builder.finalize(), logs_bloom)
    }

    fn deposit_block_result(receipts: Vec<OpReceipt>) -> BlockExecutionResult<OpReceipt> {
        BlockExecutionResult {
            receipts,
            requests: Requests::default(),
            gas_used: DEPOSIT_GAS_USED,
            blob_gas_used: 0,
        }
    }

    fn chainspec(builder: OpChainSpecBuilder) -> OpChainSpec {
        builder.chain(OP_SEPOLIA.chain).genesis(OP_SEPOLIA.genesis.clone()).build()
    }

    /// Asserts that validation compares the precomputed root with the header instead of a root
    /// computed from the receipts.
    fn assert_precomputed_root_used(chainspec: &OpChainSpec, receipts: Vec<OpReceipt>) {
        let (receipts_root, logs_bloom) = engine_tree_receipt_root_bloom(&receipts);
        let result = deposit_block_result(receipts);
        let header =
            Header { receipts_root, logs_bloom, gas_used: DEPOSIT_GAS_USED, ..Default::default() };
        validate_block_post_execution(
            &header,
            chainspec,
            &result,
            Some((receipts_root, logs_bloom)),
        )
        .unwrap();

        // A precomputed root that does not match the header fails validation, although the
        // receipts do match.
        let wrong_root = B256::repeat_byte(1);
        assert!(matches!(
            validate_block_post_execution(
                &header,
                chainspec,
                &result,
                Some((wrong_root, logs_bloom)),
            )
            .unwrap_err(),
            ConsensusError::BodyReceiptRootDiff(diff)
                if diff.got == wrong_root && diff.expected == receipts_root
        ));
    }

    /// Between Regolith and Canyon the receipts root of the header omits the deposit nonce, so
    /// the root that the engine tree precomputes is wrong and must not be used: a valid block is
    /// accepted, and a block whose header has the precomputed root is rejected.
    #[test]
    fn regolith_receipts_root_ignores_precomputed_root() {
        let chainspec = chainspec(OpChainSpecBuilder::default().regolith_activated());

        let receipts = deposit_receipts(Some(4012991), None);
        let precomputed = engine_tree_receipt_root_bloom(&receipts);

        // The root as op-geth computed it in this window: over receipts without deposit nonce.
        let mut stripped = receipts.clone();
        stripped[0].as_deposit_receipt_mut().unwrap().deposit_nonce = None;
        let (receipts_root, logs_bloom) = engine_tree_receipt_root_bloom(&stripped);
        assert_ne!(receipts_root, precomputed.0);

        let result = deposit_block_result(receipts);
        let header =
            Header { receipts_root, logs_bloom, gas_used: DEPOSIT_GAS_USED, ..Default::default() };
        validate_block_post_execution(&header, &chainspec, &result, Some(precomputed)).unwrap();

        let header = Header { receipts_root: precomputed.0, ..header };
        assert!(matches!(
            validate_block_post_execution(&header, &chainspec, &result, Some(precomputed))
                .unwrap_err(),
            ConsensusError::BodyReceiptRootDiff(diff)
                if diff.got == receipts_root && diff.expected == precomputed.0
        ));
    }

    /// Before Regolith a deposit receipt has no deposit nonce, so the root that the engine tree
    /// precomputes is right and is used.
    #[test]
    fn bedrock_receipts_root_uses_precomputed_root() {
        let chainspec = chainspec(OpChainSpecBuilder::default().bedrock_activated());
        assert_precomputed_root_used(&chainspec, deposit_receipts(None, None));
    }

    /// From Canyon on the deposit nonce is part of the receipts root, so the root that the engine
    /// tree precomputes is right and is used.
    #[test]
    fn canyon_receipts_root_uses_precomputed_root() {
        let chainspec = chainspec(OpChainSpecBuilder::default().canyon_activated());
        assert_precomputed_root_used(&chainspec, deposit_receipts(Some(4012991), Some(1)));
    }
}

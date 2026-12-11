//! The spec mapping and the fee functions agree with `op-revm`.
mod common;

use alloy_primitives::U256;
use common::revm_spec;
use op_evm2::{
    L1BlockInfo, OpSpecId,
    constants::L1_BLOCK_CONTRACT,
    transaction::{encoded_tx_da_footprint, estimate_tx_compressed_size},
};
use proptest::prelude::*;
use revm::{
    database::{CacheDB, EmptyDB},
    interpreter::Gas,
};
use std::convert::Infallible;

#[test]
fn every_spec_maps_to_the_ethereum_spec_of_op_revm() {
    for spec in OpSpecId::ALL {
        let revm = revm_spec(spec);
        let revm_eth_spec: &'static str = revm.into_eth_spec().into();
        // The two engines spell the names of the Ethereum forks in different cases.
        let eth_spec = spec.into_eth_spec().name();
        assert!(
            eth_spec.eq_ignore_ascii_case(revm_eth_spec),
            "{spec:?}: {eth_spec} {revm_eth_spec}"
        );

        for other in OpSpecId::ALL {
            assert_eq!(
                spec.is_enabled_in(other),
                revm.is_enabled_in(revm_spec(other)),
                "{spec:?} {other:?}"
            );
        }
    }
}

/// A storage slot value: zero, small, a packed word of small fields, or any word.
fn slot() -> impl Strategy<Value = U256> {
    prop_oneof![
        1 => Just(U256::ZERO),
        2 => any::<u32>().prop_map(U256::from),
        3 => any::<[u32; 8]>().prop_map(|fields| {
            fields.iter().fold(U256::ZERO, |word, field| (word << 32) | U256::from(*field % 5000))
        }),
        2 => any::<[u8; 32]>().prop_map(U256::from_be_bytes),
    ]
}

/// A transaction encoding: empty, random, or compressible, with any type byte.
fn encoding() -> impl Strategy<Value = Vec<u8>> {
    let body = prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..2000),
        (proptest::collection::vec(any::<u8>(), 1..40), 1..200usize)
            .prop_map(|(chunk, repeats)| chunk.repeat(repeats)),
        (0..4000usize).prop_map(|zeros| vec![0; zeros]),
    ];
    let ty = prop_oneof![Just(0x7E), Just(0x7D), Just(0x02), any::<u8>()];
    prop_oneof![
        1 => Just(Vec::new()),
        1 => body.clone(),
        6 => (ty, body).prop_map(|(ty, body)| [&[ty][..], &body].concat()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 4096, failure_persistence: None, ..Default::default() })]

    #[test]
    fn l1_block_info_and_fees_agree_with_op_revm(
        slots in proptest::collection::vec(slot(), 10),
        input in encoding(),
        spec in proptest::sample::select(OpSpecId::ALL.to_vec()),
        gas_limit in any::<u64>(),
        gas_used in any::<u64>(),
        block in any::<u64>(),
        da_footprint_gas_scalar in prop_oneof![any::<u16>().prop_map(u64::from), any::<u64>()],
    ) {
        let gas_used = gas_used % gas_limit.saturating_add(1).max(1);
        let block = U256::from(block);
        let mut db = CacheDB::<EmptyDB>::default();
        for (index, value) in slots.iter().enumerate() {
            db.insert_account_storage(L1_BLOCK_CONTRACT, U256::from(index), *value).unwrap();
        }
        let storage = |slot: U256| Ok::<_, Infallible>(slots[slot.to::<usize>()]);

        let info = L1BlockInfo::try_fetch(storage, block, spec).unwrap();
        let mut revm = op_revm::L1BlockInfo::try_fetch(&mut db, block, revm_spec(spec)).unwrap();
        prop_assert_eq!(info.l2_block, revm.l2_block);
        prop_assert_eq!(info.l1_base_fee, revm.l1_base_fee);
        prop_assert_eq!(info.l1_fee_overhead, revm.l1_fee_overhead);
        prop_assert_eq!(info.l1_base_fee_scalar, revm.l1_base_fee_scalar);
        prop_assert_eq!(info.l1_blob_base_fee, revm.l1_blob_base_fee);
        prop_assert_eq!(info.l1_blob_base_fee_scalar, revm.l1_blob_base_fee_scalar);
        prop_assert_eq!(info.operator_fee_scalar, revm.operator_fee_scalar);
        prop_assert_eq!(info.operator_fee_constant, revm.operator_fee_constant);
        prop_assert_eq!(info.da_footprint_gas_scalar, revm.da_footprint_gas_scalar);
        prop_assert_eq!(info.empty_ecotone_scalars, revm.empty_ecotone_scalars);
        prop_assert_eq!(
            L1BlockInfo::fetch_da_footprint_gas_scalar(storage).unwrap(),
            op_revm::L1BlockInfo::fetch_da_footprint_gas_scalar(&mut db).unwrap()
        );

        let revm_spec = revm_spec(spec);
        prop_assert_eq!(info.data_gas(&input, spec), revm.data_gas(&input, revm_spec));
        prop_assert_eq!(
            info.calculate_tx_l1_cost(&input, spec),
            revm.calculate_tx_l1_cost(&input, revm_spec)
        );
        revm.clear_tx_l1_cost();
        let limit = U256::from(gas_limit);
        prop_assert_eq!(
            info.operator_fee_charge(&input, limit, spec),
            revm.operator_fee_charge(&input, limit, revm_spec)
        );

        let mut gas = Gas::new(gas_limit);
        prop_assert!(gas.record_regular_cost(gas_used));
        prop_assert_eq!(
            info.operator_fee_refund(gas_limit, gas_used, spec),
            revm.operator_fee_refund(&gas, revm_spec)
        );

        prop_assert_eq!(
            estimate_tx_compressed_size(&input),
            op_revm::transaction::estimate_tx_compressed_size(&input)
        );
        prop_assert_eq!(
            encoded_tx_da_footprint(&input, da_footprint_gas_scalar),
            op_revm::transaction::encoded_tx_da_footprint(&input, da_footprint_gas_scalar)
        );
    }
}

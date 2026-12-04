//! Contains the EVM environment of an OP Stack block.
use crate::{AsOpTx, OpEvm, OpEvmTypes, OpSpecId, OpVersion, op_evm};
use alloy_consensus::BlockHeader;
use alloy_op_hardforks::OpHardforks;
use alloy_primitives::{Address, B256, U256};
use evm2::{
    SpecId,
    env::BlockEnv,
    evm::{DynDatabase, precompile::PrecompileProvider},
};

/// Returns the [`OpSpecId`] of the newest fork that is active at `timestamp`.
///
/// Forks activate by timestamp only after Bedrock, so this is not for a block before it.
pub fn spec_by_timestamp_after_bedrock(chain_spec: impl OpHardforks, timestamp: u64) -> OpSpecId {
    macro_rules! check_forks {
        ($($check:ident => $spec:ident),+ $(,)?) => {
            $(
                if chain_spec.$check(timestamp) {
                    return OpSpecId::$spec;
                }
            )+
        };
    }

    // Newest first.
    check_forks! {
        is_lagoon_active_at_timestamp => LAGOON,
        is_karst_active_at_timestamp => KARST,
        is_jovian_active_at_timestamp => JOVIAN,
        is_isthmus_active_at_timestamp => ISTHMUS,
        is_holocene_active_at_timestamp => HOLOCENE,
        is_granite_active_at_timestamp => GRANITE,
        is_fjord_active_at_timestamp => FJORD,
        is_ecotone_active_at_timestamp => ECOTONE,
        is_canyon_active_at_timestamp => CANYON,
        is_regolith_active_at_timestamp => REGOLITH,
    }
    OpSpecId::BEDROCK
}

/// The execution parameters and block environment that an OP EVM executes one block with.
#[derive(Clone, Copy, Debug)]
pub struct OpEvmEnv {
    /// The execution parameters of the spec of the block on the chain.
    pub version: OpVersion,
    /// The block environment.
    pub block: BlockEnv<OpEvmTypes>,
}

impl OpEvmEnv {
    /// Returns the EVM environment of the block with `header` on the chain `chain_id`, with the
    /// spec that `chain_spec` activates at the block's timestamp. A header without a base fee or
    /// a mix hash has a zero one.
    pub fn for_block(
        header: impl BlockHeader,
        chain_spec: impl OpHardforks,
        chain_id: u64,
    ) -> Self {
        let block = BlockEnv::<OpEvmTypes> {
            number: U256::from(header.number()),
            beneficiary: header.beneficiary(),
            timestamp: U256::from(header.timestamp()),
            gas_limit: U256::from(header.gas_limit()),
            basefee: U256::from(header.base_fee_per_gas().unwrap_or_default()),
            prevrandao: header.mix_hash().unwrap_or_default().into(),
            ..Default::default()
        };
        Self::new(block, chain_spec, chain_id)
    }

    /// Returns the EVM environment of the block to build on `parent` with `attributes` and the
    /// base fee `base_fee_per_gas`. See [`Self::for_block`].
    pub fn for_next_block(
        parent: impl BlockHeader,
        attributes: NextBlockEnvAttributes,
        base_fee_per_gas: u64,
        chain_spec: impl OpHardforks,
        chain_id: u64,
    ) -> Self {
        let block = BlockEnv::<OpEvmTypes> {
            number: U256::from(parent.number() + 1),
            beneficiary: attributes.suggested_fee_recipient,
            timestamp: U256::from(attributes.timestamp),
            gas_limit: U256::from(attributes.gas_limit),
            basefee: U256::from(base_fee_per_gas),
            prevrandao: attributes.prev_randao.into(),
            ..Default::default()
        };
        Self::new(block, chain_spec, chain_id)
    }

    /// Returns the EVM environment of the block of `payload`. A base fee above `u64::MAX` is
    /// `u64::MAX`. See [`Self::for_block`].
    #[cfg(feature = "engine")]
    pub fn for_payload(
        payload: &op_alloy_rpc_types_engine::OpExecutionPayload,
        chain_spec: impl OpHardforks,
        chain_id: u64,
    ) -> Self {
        let v1 = payload.as_v1();
        let block = BlockEnv::<OpEvmTypes> {
            number: U256::from(v1.block_number),
            beneficiary: v1.fee_recipient,
            timestamp: U256::from(v1.timestamp),
            gas_limit: U256::from(v1.gas_limit),
            basefee: U256::from(v1.base_fee_per_gas.saturating_to::<u64>()),
            prevrandao: v1.prev_randao.into(),
            ..Default::default()
        };
        Self::new(block, chain_spec, chain_id)
    }

    /// Returns the environment of `block` with the spec that `chain_spec` activates at its
    /// timestamp, and the fields that every OP block has in common.
    fn new(block: BlockEnv<OpEvmTypes>, chain_spec: impl OpHardforks, chain_id: u64) -> Self {
        let spec = spec_by_timestamp_after_bedrock(chain_spec, block.timestamp.saturating_to());
        // OP Stack blocks carry no blobs, so `BLOBBASEFEE` is 1 from Ecotone on, whatever the blob
        // fields of the header hold.
        let blob_basefee = u64::from(spec.into_eth_spec().enables(SpecId::CANCUN));
        Self {
            version: OpVersion::new(spec, chain_id),
            block: BlockEnv::<OpEvmTypes> {
                // Every OP spec is past the Merge.
                difficulty: U256::ZERO,
                blob_basefee: U256::from(blob_basefee),
                ..block
            },
        }
    }

    /// Returns the spec of the block.
    pub const fn spec(&self) -> OpSpecId {
        self.version.spec()
    }

    /// Creates an OP EVM for this environment on `database`. See [`op_evm`].
    pub fn into_evm<'a, X: AsOpTx, P: PrecompileProvider<OpEvmTypes<X>> + 'a>(
        self,
        database: impl DynDatabase + 'a,
        precompiles: impl FnOnce(OpSpecId) -> P,
    ) -> OpEvm<'a, X> {
        op_evm(self.version, self.block, database, precompiles)
    }
}

/// The attributes of a block to build that its EVM environment needs besides its parent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NextBlockEnvAttributes {
    /// The timestamp of the block.
    pub timestamp: u64,
    /// The fee recipient of the block.
    pub suggested_fee_recipient: Address,
    /// The randomness value of the block.
    pub prev_randao: B256,
    /// The gas limit of the block.
    pub gas_limit: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{precompiles::op_precompiles, spec::tests::FORK_CHRONOLOGY, test_utils::hardforks};
    use alloy_consensus::Header;
    use alloy_eips::eip7825::MAX_TX_GAS_LIMIT_OSAKA;
    use alloy_op_hardforks::{ForkCondition, OpChainHardforks, OpHardfork};
    use evm2::evm::InMemoryDB;
    use rstest::rstest;

    #[rstest]
    #[case(OpHardfork::Bedrock, OpSpecId::BEDROCK)]
    #[case(OpHardfork::Regolith, OpSpecId::REGOLITH)]
    #[case(OpHardfork::Canyon, OpSpecId::CANYON)]
    #[case(OpHardfork::Ecotone, OpSpecId::ECOTONE)]
    #[case(OpHardfork::Fjord, OpSpecId::FJORD)]
    #[case(OpHardfork::Granite, OpSpecId::GRANITE)]
    #[case(OpHardfork::Holocene, OpSpecId::HOLOCENE)]
    #[case(OpHardfork::Isthmus, OpSpecId::ISTHMUS)]
    #[case(OpHardfork::Jovian, OpSpecId::JOVIAN)]
    #[case(OpHardfork::Karst, OpSpecId::KARST)]
    #[case(OpHardfork::Lagoon, OpSpecId::LAGOON)]
    fn spec_is_the_active_fork(#[case] fork: OpHardfork, #[case] spec: OpSpecId) {
        assert_eq!(spec_by_timestamp_after_bedrock(hardforks(fork, &[]), 0), spec);
    }

    /// A chain with the forks of the chronology up to `last`, the fork at `idx` at the timestamp
    /// `activation(idx)` and Bedrock at block zero.
    fn chronology_hardforks(last: usize, activation: impl Fn(usize) -> u64) -> OpChainHardforks {
        OpChainHardforks::new(FORK_CHRONOLOGY.iter().take(last + 1).enumerate().map(
            |(idx, (fork, _))| {
                let condition = if *fork == OpHardfork::Bedrock {
                    ForkCondition::Block(0)
                } else {
                    ForkCondition::Timestamp(activation(idx))
                };
                (*fork, condition)
            },
        ))
    }

    /// Each fork check maps to its own spec: with only one fork active, the spec is that fork's.
    #[test]
    fn spec_of_a_lone_active_fork() {
        for (fork, expected) in FORK_CHRONOLOGY {
            let chain_spec = OpChainHardforks::new(FORK_CHRONOLOGY.map(|(other, _)| {
                let condition = match other {
                    _ if other != fork => ForkCondition::Never,
                    OpHardfork::Bedrock => ForkCondition::Block(0),
                    _ => ForkCondition::Timestamp(0),
                };
                (other, condition)
            }));

            assert_eq!(spec_by_timestamp_after_bedrock(&chain_spec, 0), expected, "{fork:?}");
        }
    }

    /// With every fork scheduled, a block has the spec of the newest fork already active, never
    /// one that is still to come.
    #[test]
    fn spec_skips_scheduled_future_forks() {
        let chain_spec = chronology_hardforks(FORK_CHRONOLOGY.len() - 1, |idx| 100 * idx as u64);
        for (idx, window) in FORK_CHRONOLOGY.windows(2).enumerate() {
            let [(_, previous), (fork, expected)] = window else { unreachable!() };
            let activation = 100 * (idx as u64 + 1);
            let at = |timestamp| spec_by_timestamp_after_bedrock(&chain_spec, timestamp);

            assert_eq!(at(activation), *expected, "{fork:?} at its activation");
            assert_eq!(at(activation - 1), *previous, "{fork:?} one second early");
        }
    }

    /// The EIP-7825 transaction gas limit cap applies from the forks on Osaka.
    #[test]
    fn transaction_gas_limit_cap_applies_from_osaka() {
        for (idx, (fork, spec)) in FORK_CHRONOLOGY.into_iter().enumerate() {
            let chain_spec = chronology_hardforks(idx, |_| 1);
            let header = Header { timestamp: 1, gas_limit: 60_000_000, ..Default::default() };

            let env = OpEvmEnv::for_block(&header, &chain_spec, 10);

            let expected = if spec.into_eth_spec().enables(SpecId::OSAKA) {
                MAX_TX_GAS_LIMIT_OSAKA
            } else {
                u64::MAX
            };
            assert_eq!(env.spec(), spec, "{fork:?}");
            assert_eq!(env.version.version().tx_gas_limit_cap, expected, "{fork:?}");
        }
    }

    /// A scheduled fork changes the spec at its timestamp, and the newest active fork wins.
    #[test]
    fn spec_follows_the_schedule() {
        let chain_spec = hardforks(OpHardfork::Isthmus, &[(OpHardfork::Jovian, 1_000)]);

        assert_eq!(spec_by_timestamp_after_bedrock(&chain_spec, 999), OpSpecId::ISTHMUS);
        assert_eq!(spec_by_timestamp_after_bedrock(&chain_spec, 1_000), OpSpecId::JOVIAN);
    }

    /// `BLOBBASEFEE` is 1 from Ecotone on. From Jovian the header's `blob_gas_used` carries the
    /// block's DA footprint, which must not reach the blob environment.
    #[rstest]
    #[case(OpHardfork::Bedrock, 0)]
    #[case(OpHardfork::Canyon, 0)]
    #[case(OpHardfork::Ecotone, 1)]
    #[case(OpHardfork::Isthmus, 1)]
    #[case(OpHardfork::Jovian, 1)]
    #[case(OpHardfork::Karst, 1)]
    #[case(OpHardfork::Lagoon, 1)]
    fn blob_base_fee_is_pinned(#[case] fork: OpHardfork, #[case] blob_basefee: u64) {
        let header = Header {
            number: 100,
            timestamp: 1_000_000,
            gas_limit: 60_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            blob_gas_used: Some(30_406_400),
            excess_blob_gas: Some(u64::MAX),
            ..Default::default()
        };

        let env = OpEvmEnv::for_block(&header, hardforks(fork, &[]), 10);

        assert_eq!(env.block.blob_basefee, U256::from(blob_basefee));
    }

    #[test]
    fn block_fields_reach_the_environment() {
        let header = Header {
            beneficiary: Address::repeat_byte(0x22),
            number: 42,
            timestamp: 1_234,
            mix_hash: B256::repeat_byte(0x11),
            difficulty: U256::from(123),
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };

        let env = OpEvmEnv::for_block(&header, hardforks(OpHardfork::Ecotone, &[]), 10);

        assert_eq!(env.spec(), OpSpecId::ECOTONE);
        assert_eq!(env.version.version().chain_id, 10);
        assert_eq!(
            env.block,
            BlockEnv::<OpEvmTypes> {
                number: U256::from(42),
                beneficiary: Address::repeat_byte(0x22),
                timestamp: U256::from(1_234),
                gas_limit: U256::from(30_000_000),
                basefee: U256::from(1_000_000_000),
                difficulty: U256::ZERO,
                prevrandao: B256::repeat_byte(0x11).into(),
                blob_basefee: U256::from(1),
                ..Default::default()
            }
        );
    }

    /// The environment of a block to build takes the number from the parent and the rest from
    /// the attributes, and pins the blob base fee like the environment of a block.
    #[rstest]
    #[case(OpHardfork::Canyon, 0)]
    #[case(OpHardfork::Ecotone, 1)]
    #[case(OpHardfork::Isthmus, 1)]
    #[case(OpHardfork::Jovian, 1)]
    #[case(OpHardfork::Karst, 1)]
    #[case(OpHardfork::Lagoon, 1)]
    fn next_block_environment(#[case] fork: OpHardfork, #[case] blob_basefee: u64) {
        let parent = Header {
            number: 100,
            timestamp: 1_000_000,
            gas_limit: 60_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            blob_gas_used: Some(30_406_400),
            excess_blob_gas: Some(u64::MAX),
            ..Default::default()
        };
        let attributes = NextBlockEnvAttributes {
            timestamp: 1_000_002,
            suggested_fee_recipient: Address::repeat_byte(0x22),
            prev_randao: B256::repeat_byte(0x11),
            gas_limit: 30_000_000,
        };

        let env = OpEvmEnv::for_next_block(&parent, attributes, 7, hardforks(fork, &[]), 10);

        assert_eq!(
            env.block,
            BlockEnv::<OpEvmTypes> {
                number: U256::from(101),
                beneficiary: Address::repeat_byte(0x22),
                timestamp: U256::from(1_000_002),
                gas_limit: U256::from(30_000_000),
                basefee: U256::from(7),
                difficulty: U256::ZERO,
                prevrandao: B256::repeat_byte(0x11).into(),
                blob_basefee: U256::from(blob_basefee),
                ..Default::default()
            }
        );
    }

    #[test]
    fn evm_runs_with_the_environment() {
        let header = Header { number: 7, timestamp: 9, ..Default::default() };
        let env = OpEvmEnv::for_block(&header, hardforks(OpHardfork::Isthmus, &[]), 10);

        let evm = env.into_evm(InMemoryDB::default(), op_precompiles);

        assert_eq!(evm.config_spec_id(), OpSpecId::ISTHMUS);
        assert_eq!(evm.version().chain_id, 10);
        assert_eq!(evm.block().number, U256::from(7));
    }
}

/// The environment of a payload against the environment of the block it converts to.
#[cfg(all(test, feature = "engine"))]
mod payload_tests {
    use super::*;
    use crate::test_utils::hardforks;
    use alloy_consensus::{Block, BlockBody, Header};
    use alloy_op_hardforks::OpHardfork;
    use op_alloy_consensus::OpTxEnvelope;
    use op_alloy_rpc_types_engine::OpExecutionPayload;

    fn payload(header: Header) -> OpExecutionPayload {
        let block: Block<OpTxEnvelope> = Block { header, body: BlockBody::default() };
        OpExecutionPayload::from_block_unchecked(B256::ZERO, &block).0
    }

    #[test]
    fn payload_environment_is_the_environment_of_its_block() {
        let header = Header {
            beneficiary: Address::repeat_byte(0x22),
            number: 42,
            timestamp: 1_234,
            mix_hash: B256::repeat_byte(0x11),
            difficulty: U256::from(123),
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };
        for fork in [OpHardfork::Bedrock, OpHardfork::Canyon, OpHardfork::Ecotone] {
            let chain_spec = hardforks(fork, &[]);

            let from_payload = OpEvmEnv::for_payload(&payload(header.clone()), &chain_spec, 10);

            let from_block = OpEvmEnv::for_block(&header, &chain_spec, 10);
            assert_eq!(from_payload.spec(), from_block.spec());
            assert_eq!(
                from_payload.version.version().chain_id,
                from_block.version.version().chain_id
            );
            assert_eq!(from_payload.block, from_block.block);
        }
    }

    /// A base fee above `u64::MAX` saturates, the randomness is the payload's and the difficulty
    /// zero, and the blob base fee is pinned from Ecotone.
    #[test]
    fn payload_environment_saturates_the_base_fee() {
        let prev_randao = B256::repeat_byte(0x11);
        let mut payload = payload(Header {
            beneficiary: Address::repeat_byte(0x22),
            number: 42,
            timestamp: 1_234,
            mix_hash: prev_randao,
            difficulty: U256::from(123),
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        });
        payload.as_v1_mut().base_fee_per_gas = U256::MAX;

        for (fork, blob_basefee) in [(OpHardfork::Bedrock, 0), (OpHardfork::Ecotone, 1)] {
            let env = OpEvmEnv::for_payload(&payload, hardforks(fork, &[]), 10);

            assert_eq!(env.block.basefee, U256::from(u64::MAX));
            assert_eq!(env.block.prevrandao, U256::from_be_bytes(prev_randao.0));
            assert_eq!(env.block.difficulty, U256::ZERO);
            assert_eq!(env.block.blob_basefee, U256::from(blob_basefee));
        }
    }
}

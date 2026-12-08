//! Contains the [`L1BlockInfo`] type: the L1 fee parameters of an L2 block and the fee functions
//! over them.
use crate::{
    OpSpecId, OpTx,
    constants::{
        BASE_FEE_SCALAR_OFFSET, BLOB_BASE_FEE_SCALAR_OFFSET, DA_FOOTPRINT_GAS_SCALAR_OFFSET,
        DA_FOOTPRINT_GAS_SCALAR_SLOT, ECOTONE_L1_BLOB_BASE_FEE_SLOT, ECOTONE_L1_FEE_SCALARS_SLOT,
        EMPTY_SCALARS, L1_BASE_FEE_SLOT, L1_OVERHEAD_SLOT, L1_SCALAR_SLOT, NON_ZERO_BYTE_COST,
        OPERATOR_FEE_CONSTANT_OFFSET, OPERATOR_FEE_JOVIAN_MULTIPLIER, OPERATOR_FEE_SCALAR_DECIMAL,
        OPERATOR_FEE_SCALAR_OFFSET, OPERATOR_FEE_SCALARS_SLOT,
    },
    transaction::estimate_tx_compressed_size,
};
use alloy_primitives::U256;
use op_alloy_consensus::DEPOSIT_TX_TYPE_ID;

/// The L1 gas cost of a zero byte of calldata.
const ZERO_BYTE_COST: u64 = 4;

/// The L1 fee parameters of an L2 block, as the `L1Block` contract holds them after the block's
/// L1 attributes deposit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct L1BlockInfo {
    /// The L2 block number these parameters belong to. The EVM reloads the parameters from state
    /// when this is not the number of the block it executes.
    pub l2_block: Option<U256>,
    /// The base fee of the L1 origin block.
    pub l1_base_fee: U256,
    /// The L1 fee overhead of the Bedrock cost function. None from Ecotone, unless
    /// `empty_ecotone_scalars` is `true`.
    pub l1_fee_overhead: Option<U256>,
    /// The current L1 fee scalar.
    pub l1_base_fee_scalar: U256,
    /// The current L1 blob base fee. None if Ecotone is not activated.
    pub l1_blob_base_fee: Option<U256>,
    /// The current L1 blob base fee scalar. None if Ecotone is not activated.
    pub l1_blob_base_fee_scalar: Option<U256>,
    /// The operator fee scalar. None if Isthmus is not activated.
    pub operator_fee_scalar: Option<U256>,
    /// The operator fee constant. None if Isthmus is not activated.
    pub operator_fee_constant: Option<U256>,
    /// The DA footprint gas scalar, which sets the DA footprint block limit. None if Jovian is not
    /// activated.
    pub da_footprint_gas_scalar: Option<u16>,
    /// True if Ecotone is activated, but the L1 fee scalars have not yet been set.
    pub empty_ecotone_scalars: bool,
}

impl L1BlockInfo {
    /// Reads the DA footprint gas scalar. `storage` reads a storage slot of the `L1Block`
    /// contract.
    pub fn fetch_da_footprint_gas_scalar<E>(
        mut storage: impl FnMut(U256) -> Result<U256, E>,
    ) -> Result<u16, E> {
        let slot = storage(DA_FOOTPRINT_GAS_SCALAR_SLOT)?.to_be_bytes::<32>();
        Ok(u16::from_be_bytes([
            slot[DA_FOOTPRINT_GAS_SCALAR_OFFSET],
            slot[DA_FOOTPRINT_GAS_SCALAR_OFFSET + 1],
        ]))
    }

    /// Reads the parameters that `spec_id` uses for L2 block `l2_block`. `storage` reads a storage
    /// slot of the `L1Block` contract.
    pub fn try_fetch<E>(
        mut storage: impl FnMut(U256) -> Result<U256, E>,
        l2_block: U256,
        spec_id: OpSpecId,
    ) -> Result<Self, E> {
        let mut out = Self {
            l2_block: Some(l2_block),
            l1_base_fee: storage(L1_BASE_FEE_SLOT)?,
            ..Default::default()
        };

        if !spec_id.is_enabled_in(OpSpecId::ECOTONE) {
            out.l1_base_fee_scalar = storage(L1_SCALAR_SLOT)?;
            out.l1_fee_overhead = Some(storage(L1_OVERHEAD_SLOT)?);
            return Ok(out);
        }

        out.l1_blob_base_fee = Some(storage(ECOTONE_L1_BLOB_BASE_FEE_SLOT)?);
        let l1_fee_scalars = storage(ECOTONE_L1_FEE_SCALARS_SLOT)?.to_be_bytes::<32>();
        out.l1_base_fee_scalar = U256::from_be_slice(
            &l1_fee_scalars[BASE_FEE_SCALAR_OFFSET..BASE_FEE_SCALAR_OFFSET + 4],
        );
        let l1_blob_base_fee_scalar = U256::from_be_slice(
            &l1_fee_scalars[BLOB_BASE_FEE_SCALAR_OFFSET..BLOB_BASE_FEE_SCALAR_OFFSET + 4],
        );
        out.l1_blob_base_fee_scalar = Some(l1_blob_base_fee_scalar);

        // The first Ecotone block (unless Ecotone activates at genesis) still has unset scalars
        // and uses the Bedrock cost function, which is the only one that needs the overhead.
        out.empty_ecotone_scalars = l1_blob_base_fee_scalar.is_zero() &&
            l1_fee_scalars[BASE_FEE_SCALAR_OFFSET..BLOB_BASE_FEE_SCALAR_OFFSET + 4] ==
                EMPTY_SCALARS;
        if out.empty_ecotone_scalars {
            out.l1_fee_overhead = Some(storage(L1_OVERHEAD_SLOT)?);
        }

        if spec_id.is_enabled_in(OpSpecId::ISTHMUS) {
            let operator_fee_scalars = storage(OPERATOR_FEE_SCALARS_SLOT)?.to_be_bytes::<32>();
            out.operator_fee_scalar = Some(U256::from_be_slice(
                &operator_fee_scalars[OPERATOR_FEE_SCALAR_OFFSET..OPERATOR_FEE_SCALAR_OFFSET + 4],
            ));
            out.operator_fee_constant = Some(U256::from_be_slice(
                &operator_fee_scalars
                    [OPERATOR_FEE_CONSTANT_OFFSET..OPERATOR_FEE_CONSTANT_OFFSET + 8],
            ));
        }

        if spec_id.is_enabled_in(OpSpecId::JOVIAN) {
            out.da_footprint_gas_scalar = Some(Self::fetch_da_footprint_gas_scalar(storage)?);
        }

        Ok(out)
    }

    /// Returns the operator fee of the transaction with EIP-2718 encoding `input` for `gas`.
    ///
    /// The fee is zero before Isthmus, for a deposit and for an empty `input`.
    pub fn operator_fee_charge(&self, input: &[u8], gas: U256, spec_id: OpSpecId) -> U256 {
        if !spec_id.is_enabled_in(OpSpecId::ISTHMUS) || is_fee_exempt(input) {
            return U256::ZERO;
        }
        self.operator_fee(gas, spec_id)
    }

    /// Returns the operator fee for `gas`, without the exemptions of
    /// [`Self::operator_fee_charge`]. Missing operator fee parameters count as zero.
    fn operator_fee(&self, gas: U256, spec_id: OpSpecId) -> U256 {
        let scalar = self.operator_fee_scalar.unwrap_or_default();
        let product = if spec_id.is_enabled_in(OpSpecId::JOVIAN) {
            gas.saturating_mul(scalar).saturating_mul(U256::from(OPERATOR_FEE_JOVIAN_MULTIPLIER))
        } else {
            gas.saturating_mul(scalar) / U256::from(OPERATOR_FEE_SCALAR_DECIMAL)
        };
        product.saturating_add(self.operator_fee_constant.unwrap_or_default())
    }

    /// Returns the part of the operator fee charged for `gas_limit` that is refunded when the
    /// transaction used `gas_used`. Zero before Isthmus.
    ///
    /// Unlike [`Self::operator_fee_charge`] this has no exemption for an empty encoding, so a
    /// transaction with an empty encoding is refunded a fee that it was not charged.
    pub fn operator_fee_refund(&self, gas_limit: u64, gas_used: u64, spec_id: OpSpecId) -> U256 {
        if !spec_id.is_enabled_in(OpSpecId::ISTHMUS) {
            return U256::ZERO;
        }
        self.operator_fee(U256::from(gas_limit), spec_id)
            .saturating_sub(self.operator_fee(U256::from(gas_used), spec_id))
    }

    /// Returns the data gas for posting the transaction with EIP-2718 encoding `input` on L1.
    ///
    /// From Fjord this is 16 gas per byte of the estimated compressed size. Before Fjord it is
    /// 16 gas per non-zero byte and 4 gas per zero byte, and before Regolith it also counts 68
    /// non-zero bytes for the signature.
    pub fn data_gas(&self, input: &[u8], spec_id: OpSpecId) -> U256 {
        if spec_id.is_enabled_in(OpSpecId::FJORD) {
            return U256::from(estimate_tx_compressed_size(input))
                .saturating_mul(U256::from(NON_ZERO_BYTE_COST))
                .wrapping_div(U256::from(1_000_000));
        }

        let mut gas = input.iter().fold(0, |gas, byte| {
            gas + if *byte == 0 { ZERO_BYTE_COST } else { NON_ZERO_BYTE_COST }
        });
        if !spec_id.is_enabled_in(OpSpecId::REGOLITH) {
            gas += 68 * NON_ZERO_BYTE_COST;
        }
        U256::from(gas)
    }

    /// Returns the L1 data fee of the transaction with EIP-2718 encoding `input`.
    ///
    /// The fee is zero for a deposit and for an empty `input`.
    pub fn calculate_tx_l1_cost(&self, input: &[u8], spec_id: OpSpecId) -> U256 {
        self.tx_l1_cost_of(input, || estimate_tx_compressed_size(input), spec_id)
    }

    /// Returns [`Self::calculate_tx_l1_cost`] of the encoding of `tx`, with the compressed size
    /// estimate that `tx` keeps.
    pub(crate) fn tx_l1_cost(&self, tx: &OpTx, spec_id: OpSpecId) -> U256 {
        self.tx_l1_cost_of(tx.encoded(), || tx.estimated_compressed_size(), spec_id)
    }

    /// Returns the L1 data fee of the transaction with EIP-2718 encoding `input`, whose
    /// [`estimate_tx_compressed_size`] is `compressed_size`.
    fn tx_l1_cost_of(
        &self,
        input: &[u8],
        compressed_size: impl FnOnce() -> u64,
        spec_id: OpSpecId,
    ) -> U256 {
        if is_fee_exempt(input) {
            U256::ZERO
        } else if spec_id.is_enabled_in(OpSpecId::FJORD) {
            self.calculate_tx_l1_cost_fjord(compressed_size)
        } else if spec_id.is_enabled_in(OpSpecId::ECOTONE) {
            self.calculate_tx_l1_cost_ecotone(input, spec_id)
        } else {
            self.calculate_tx_l1_cost_bedrock(input, spec_id)
        }
    }

    /// `(dataGas + overhead) * l1BaseFee * l1BaseFeeScalar / 1e6`
    fn calculate_tx_l1_cost_bedrock(&self, input: &[u8], spec_id: OpSpecId) -> U256 {
        self.data_gas(input, spec_id)
            .saturating_add(self.l1_fee_overhead.unwrap_or_default())
            .saturating_mul(self.l1_base_fee)
            .saturating_mul(self.l1_base_fee_scalar)
            .wrapping_div(U256::from(1_000_000))
    }

    /// `dataGas * (l1BaseFee * 16 * l1BaseFeeScalar + l1BlobBaseFee * l1BlobBaseFeeScalar) / 16e6`
    fn calculate_tx_l1_cost_ecotone(&self, input: &[u8], spec_id: OpSpecId) -> U256 {
        if self.empty_ecotone_scalars {
            return self.calculate_tx_l1_cost_bedrock(input, spec_id);
        }
        self.calculate_l1_fee_scaled_ecotone()
            .saturating_mul(self.data_gas(input, spec_id))
            .wrapping_div(U256::from(1_000_000 * NON_ZERO_BYTE_COST))
    }

    /// `estimatedSize * (l1BaseFee * 16 * l1BaseFeeScalar + l1BlobBaseFee * l1BlobBaseFeeScalar) /
    /// 1e12`
    fn calculate_tx_l1_cost_fjord(&self, compressed_size: impl FnOnce() -> u64) -> U256 {
        let l1_fee_scaled = self.calculate_l1_fee_scaled_ecotone();
        if l1_fee_scaled.is_zero() {
            return U256::ZERO;
        }
        U256::from(compressed_size())
            .saturating_mul(l1_fee_scaled)
            .wrapping_div(U256::from(1_000_000_000_000u64))
    }

    /// `l1BaseFee * 16 * l1BaseFeeScalar + l1BlobBaseFee * l1BlobBaseFeeScalar`
    fn calculate_l1_fee_scaled_ecotone(&self) -> U256 {
        let calldata_cost_per_byte = self
            .l1_base_fee
            .saturating_mul(U256::from(NON_ZERO_BYTE_COST))
            .saturating_mul(self.l1_base_fee_scalar);
        let blob_cost_per_byte = self
            .l1_blob_base_fee
            .unwrap_or_default()
            .saturating_mul(self.l1_blob_base_fee_scalar.unwrap_or_default());
        calldata_cost_per_byte.saturating_add(blob_cost_per_byte)
    }
}

/// Whether the transaction with EIP-2718 encoding `input` pays neither an L1 data fee nor an
/// operator fee: a deposit, or a transaction without an encoding.
fn is_fee_exempt(input: &[u8]) -> bool {
    input.first().is_none_or(|ty| *ty == DEPOSIT_TX_TYPE_ID)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{bytes, hex};

    #[test]
    fn test_data_gas_non_zero_bytes() {
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000_000),
            l1_fee_overhead: Some(U256::from(1_000_000)),
            l1_base_fee_scalar: U256::from(1_000_000),
            ..Default::default()
        };

        // 0xFACADE = 6 nibbles = 3 bytes
        // 0xFACADE = 1111 1010 . 1100 1010 . 1101 1110

        // Pre-regolith (ie bedrock) has an extra 68 non-zero bytes
        // gas cost = 3 non-zero bytes * NON_ZERO_BYTE_COST + NON_ZERO_BYTE_COST * 68
        // gas cost = 3 * 16 + 68 * 16 = 1136
        let input = bytes!("FACADE");
        let bedrock_data_gas = l1_block_info.data_gas(&input, OpSpecId::BEDROCK);
        assert_eq!(bedrock_data_gas, U256::from(1136));

        // Regolith has no added 68 non zero bytes
        // gas cost = 3 * 16 = 48
        let regolith_data_gas = l1_block_info.data_gas(&input, OpSpecId::REGOLITH);
        assert_eq!(regolith_data_gas, U256::from(48));

        // Fjord has a minimum compressed size of 100 bytes
        // gas cost = 100 * 16 = 1600
        let fjord_data_gas = l1_block_info.data_gas(&input, OpSpecId::FJORD);
        assert_eq!(fjord_data_gas, U256::from(1600));
    }

    #[test]
    fn test_data_gas_zero_bytes() {
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000_000),
            l1_fee_overhead: Some(U256::from(1_000_000)),
            l1_base_fee_scalar: U256::from(1_000_000),
            ..Default::default()
        };

        // 0xFA00CA00DE = 10 nibbles = 5 bytes
        // 0xFA00CA00DE = 1111 1010 . 0000 0000 . 1100 1010 . 0000 0000 . 1101 1110

        // Pre-regolith (ie bedrock) has an extra 68 non-zero bytes
        // gas cost = 3 non-zero * NON_ZERO_BYTE_COST + 2 * ZERO_BYTE_COST + NON_ZERO_BYTE_COST * 68
        // gas cost = 3 * 16 + 2 * 4 + 68 * 16 = 1144
        let input = bytes!("FA00CA00DE");
        let bedrock_data_gas = l1_block_info.data_gas(&input, OpSpecId::BEDROCK);
        assert_eq!(bedrock_data_gas, U256::from(1144));

        // Regolith has no added 68 non zero bytes
        // gas cost = 3 * 16 + 2 * 4 = 56
        let regolith_data_gas = l1_block_info.data_gas(&input, OpSpecId::REGOLITH);
        assert_eq!(regolith_data_gas, U256::from(56));

        // Fjord has a minimum compressed size of 100 bytes
        // gas cost = 100 * 16 = 1600
        let fjord_data_gas = l1_block_info.data_gas(&input, OpSpecId::FJORD);
        assert_eq!(fjord_data_gas, U256::from(1600));
    }

    #[test]
    fn test_calculate_tx_l1_cost() {
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_fee_overhead: Some(U256::from(1_000)),
            l1_base_fee_scalar: U256::from(1_000),
            ..Default::default()
        };

        let input = bytes!("FACADE");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::REGOLITH);
        assert_eq!(gas_cost, U256::from(1048));

        // Zero rollup data gas cost should result in zero
        let input = bytes!("");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::REGOLITH);
        assert_eq!(gas_cost, U256::ZERO);

        // Deposit transactions with the EIP-2718 type of 0x7E should result in zero
        let input = bytes!("7EFACADE");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::REGOLITH);
        assert_eq!(gas_cost, U256::ZERO);
    }

    #[test]
    fn test_calculate_tx_l1_cost_ecotone() {
        let mut l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_base_fee_scalar: U256::from(1_000),
            l1_blob_base_fee: Some(U256::from(1_000)),
            l1_blob_base_fee_scalar: Some(U256::from(1_000)),
            l1_fee_overhead: Some(U256::from(1_000)),
            ..Default::default()
        };

        // calldataGas * (l1BaseFee * 16 * l1BaseFeeScalar + l1BlobBaseFee * l1BlobBaseFeeScalar) /
        // (16 * 1e6) = (16 * 3) * (1000 * 16 * 1000 + 1000 * 1000) / (16 * 1e6)
        // = 51
        let input = bytes!("FACADE");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::ECOTONE);
        assert_eq!(gas_cost, U256::from(51));

        // Zero rollup data gas cost should result in zero
        let input = bytes!("");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::ECOTONE);
        assert_eq!(gas_cost, U256::ZERO);

        // Deposit transactions with the EIP-2718 type of 0x7E should result in zero
        let input = bytes!("7EFACADE");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::ECOTONE);
        assert_eq!(gas_cost, U256::ZERO);

        // If the scalars are empty, the bedrock cost function should be used.
        l1_block_info.empty_ecotone_scalars = true;
        let input = bytes!("FACADE");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::ECOTONE);
        assert_eq!(gas_cost, U256::from(1048));
    }

    #[test]
    fn calculate_tx_l1_cost_ecotone() {
        // rig

        // l1 block info for OP mainnet ecotone block 118024092
        // 1710374401 (ecotone timestamp)
        // 1711603765 (block 118024092 timestamp)
        // 1720627201 (fjord timestamp)
        // <https://optimistic.etherscan.io/block/118024092>
        // decoded from
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from_be_bytes(hex!(
                "0000000000000000000000000000000000000000000000000000000af39ac327"
            )), // 47036678951
            l1_base_fee_scalar: U256::from(1368),
            l1_blob_base_fee: Some(U256::from_be_bytes(hex!(
                "0000000000000000000000000000000000000000000000000000000d5ea528d2"
            ))), // 57422457042
            l1_blob_base_fee_scalar: Some(U256::from(810949)),
            ..Default::default()
        };

        // second tx in OP mainnet ecotone block 118024092
        // <https://optimistic.etherscan.io/tx/0xa75ef696bf67439b4d5b61da85de9f3ceaa2e145abe982212101b244b63749c2>
        const TX: &[u8] = &hex!(
            "02f8b30a832253fc8402d11f39842c8a46398301388094dc6ff44d5d932cbd77b52e5612ba0529dc6226f180b844a9059cbb000000000000000000000000d43e02db81f4d46cdf8521f623d21ea0ec7562a50000000000000000000000000000000000000000000000008ac7230489e80000c001a02947e24750723b48f886931562c55d9e07f856d8e06468e719755e18bbc3a570a0784da9ce59fd7754ea5be6e17a86b348e441348cd48ace59d174772465eadbd1"
        );

        // l1 gas used for tx and l1 fee for tx, from OP mainnet block scanner
        // <https://optimistic.etherscan.io/tx/0xa75ef696bf67439b4d5b61da85de9f3ceaa2e145abe982212101b244b63749c2>
        let expected_l1_gas_used = U256::from(2456);
        let expected_l1_fee = U256::from_be_bytes(hex!(
            "000000000000000000000000000000000000000000000000000006a510bd7431" // 7306020222001 wei
        ));

        // test

        let gas_used = l1_block_info.data_gas(TX, OpSpecId::ECOTONE);

        assert_eq!(gas_used, expected_l1_gas_used);

        let l1_fee = l1_block_info.calculate_tx_l1_cost_ecotone(TX, OpSpecId::ECOTONE);

        assert_eq!(l1_fee, expected_l1_fee)
    }

    #[test]
    fn test_calculate_tx_l1_cost_fjord() {
        // l1FeeScaled = baseFeeScalar*l1BaseFee*16 + blobFeeScalar*l1BlobBaseFee
        //             = 1000 * 1000 * 16 + 1000 * 1000
        //             = 17e6
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_base_fee_scalar: U256::from(1_000),
            l1_blob_base_fee: Some(U256::from(1_000)),
            l1_blob_base_fee_scalar: Some(U256::from(1_000)),
            ..Default::default()
        };

        // fastLzSize = 4
        // estimatedSize = max(minTransactionSize, intercept + fastlzCoef*fastlzSize)
        //               = max(100e6, 836500*4 - 42585600)
        //               = 100e6
        let input = bytes!("FACADE");
        // l1Cost = estimatedSize * l1FeeScaled / 1e12
        //        = 100e6 * 17 / 1e6
        //        = 1700
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::FJORD);
        assert_eq!(gas_cost, U256::from(1700));

        // fastLzSize = 202
        // estimatedSize = max(minTransactionSize, intercept + fastlzCoef*fastlzSize)
        //               = max(100e6, 836500*202 - 42585600)
        //               = 126387400
        let input = bytes!(
            "02f901550a758302df1483be21b88304743f94f80e51afb613d764fa61751affd3313c190a86bb870151bd62fd12adb8e41ef24f3f000000000000000000000000000000000000000000000000000000000000006e000000000000000000000000af88d065e77c8cc2239327c5edb3a432268e5831000000000000000000000000000000000000000000000000000000000003c1e5000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000a000000000000000000000000000000000000000000000000000000000000000148c89ed219d02f1a5be012c689b4f5b731827bebe000000000000000000000000c001a033fd89cb37c31b2cba46b6466e040c61fc9b2a3675a7f5f493ebd5ad77c497f8a07cdf65680e238392693019b4092f610222e71b7cec06449cb922b93b6a12744e"
        );
        // l1Cost = estimatedSize * l1FeeScaled / 1e12
        //        = 126387400 * 17 / 1e6
        //        = 2148
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::FJORD);
        assert_eq!(gas_cost, U256::from(2148));

        // Zero rollup data gas cost should result in zero
        let input = bytes!("");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::FJORD);
        assert_eq!(gas_cost, U256::ZERO);

        // Deposit transactions with the EIP-2718 type of 0x7E should result in zero
        let input = bytes!("7EFACADE");
        let gas_cost = l1_block_info.calculate_tx_l1_cost(&input, OpSpecId::FJORD);
        assert_eq!(gas_cost, U256::ZERO);
    }

    #[test]
    fn calculate_tx_l1_cost_fjord() {
        // rig

        // L1 block info for OP mainnet fjord block 124665056
        // <https://optimistic.etherscan.io/block/124665056>
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1055991687),
            l1_base_fee_scalar: U256::from(5227),
            l1_blob_base_fee_scalar: Some(U256::from(1014213)),
            l1_blob_base_fee: Some(U256::from(1)),
            ..Default::default() // L1 fee overhead (l1 gas used) deprecated since Fjord
        };

        // Second tx in OP mainnet Fjord block 124665056
        // <https://optimistic.etherscan.io/tx/0x1059e8004daff32caa1f1b1ef97fe3a07a8cf40508f5b835b66d9420d87c4a4a>
        const TX: &[u8] = &hex!(
            "02f904940a8303fba78401d6d2798401db2b6d830493e0943e6f4f7866654c18f536170780344aa8772950b680b904246a761202000000000000000000000000087000a300de7200382b55d40045000000e5d60e0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000014000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003a0000000000000000000000000000000000000000000000000000000000000022482ad56cb0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000400000000000000000000000000000000000000000000000000000000000000120000000000000000000000000dc6ff44d5d932cbd77b52e5612ba0529dc6226f1000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000044095ea7b300000000000000000000000021c4928109acb0659a88ae5329b5374a3024694c0000000000000000000000000000000000000000000000049b9ca9a6943400000000000000000000000000000000000000000000000000000000000000000000000000000000000021c4928109acb0659a88ae5329b5374a3024694c000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000024b6b55f250000000000000000000000000000000000000000000000049b9ca9a694340000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000415ec214a3950bea839a7e6fbb0ba1540ac2076acd50820e2d5ef83d0902cdffb24a47aff7de5190290769c4f0a9c6fabf63012986a0d590b1b571547a8c7050ea1b00000000000000000000000000000000000000000000000000000000000000c080a06db770e6e25a617fe9652f0958bd9bd6e49281a53036906386ed39ec48eadf63a07f47cf51a4a40b4494cf26efc686709a9b03939e20ee27e59682f5faa536667e"
        );

        // L1 gas used for tx and L1 fee for tx, from OP mainnet block scanner
        // https://optimistic.etherscan.io/tx/0x1059e8004daff32caa1f1b1ef97fe3a07a8cf40508f5b835b66d9420d87c4a4a
        let expected_data_gas = U256::from(4471);
        let expected_l1_fee = U256::from_be_bytes(hex!(
            "00000000000000000000000000000000000000000000000000000005bf1ab43d"
        ));

        // test

        let data_gas = l1_block_info.data_gas(TX, OpSpecId::FJORD);

        assert_eq!(data_gas, expected_data_gas);

        let l1_fee = l1_block_info.calculate_tx_l1_cost(TX, OpSpecId::FJORD);

        assert_eq!(l1_fee, expected_l1_fee)
    }

    #[test]
    fn test_operator_fee_charge_formulas() {
        let l1_block_info = L1BlockInfo {
            operator_fee_scalar: Some(U256::from(1_000u64)),
            operator_fee_constant: Some(U256::from(10u64)),
            ..Default::default()
        };

        let input = [0x01u8];

        let pre_isthmus_fee = L1BlockInfo::default().operator_fee_charge(
            &input,
            U256::from(1_000u64),
            OpSpecId::FJORD,
        );
        assert_eq!(pre_isthmus_fee, U256::ZERO);

        let isthmus_fee =
            l1_block_info.operator_fee_charge(&input, U256::from(1_000u64), OpSpecId::ISTHMUS);
        assert_eq!(isthmus_fee, U256::from(11u64));

        let jovian_fee =
            l1_block_info.operator_fee_charge(&input, U256::from(1_000u64), OpSpecId::JOVIAN);
        assert_eq!(jovian_fee, U256::from(100_000_010u64));
    }

    #[test]
    fn test_operator_fee_refund() {
        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1055991687),
            l1_base_fee_scalar: U256::from(5227),
            operator_fee_scalar: Some(U256::from(2000)),
            operator_fee_constant: Some(U256::from(5)),
            ..Default::default()
        };

        // Nothing was used, so the whole scalar part of the charge is refunded.
        let refunded = l1_block_info.operator_fee_refund(50000, 0, OpSpecId::ISTHMUS);
        assert_eq!(refunded, U256::from(100));
        let refunded = l1_block_info.operator_fee_refund(50000, 20000, OpSpecId::ISTHMUS);
        assert_eq!(refunded, U256::from(60));
        let refunded = l1_block_info.operator_fee_refund(50000, 50000, OpSpecId::ISTHMUS);
        assert_eq!(refunded, U256::ZERO);
        let refunded = l1_block_info.operator_fee_refund(50000, 20000, OpSpecId::JOVIAN);
        assert_eq!(refunded, U256::from(30000u64 * 2000 * 100));
        let refunded = l1_block_info.operator_fee_refund(50000, 0, OpSpecId::HOLOCENE);
        assert_eq!(refunded, U256::ZERO);
    }

    #[test]
    fn test_operator_fee_without_parameters_is_zero() {
        let l1_block_info = L1BlockInfo::default();
        let fee = l1_block_info.operator_fee_charge(&[0x02], U256::from(1000), OpSpecId::ISTHMUS);
        assert_eq!(fee, U256::ZERO);
        assert_eq!(l1_block_info.operator_fee_refund(1000, 10, OpSpecId::JOVIAN), U256::ZERO);
    }

    #[test]
    fn test_operator_fee_exemptions() {
        let l1_block_info = L1BlockInfo {
            operator_fee_scalar: Some(U256::from(1_000u64)),
            operator_fee_constant: Some(U256::from(10u64)),
            ..Default::default()
        };
        for input in [&[][..], &[0x7E, 0x01]] {
            let fee = l1_block_info.operator_fee_charge(input, U256::from(1000), OpSpecId::ISTHMUS);
            assert_eq!(fee, U256::ZERO);
        }
    }

    #[test]
    fn test_try_fetch_reads_the_slots_of_the_fork() {
        let storage = |slot: U256| {
            Ok::<_, core::convert::Infallible>(match slot.to::<u64>() {
                1 => U256::from(11),
                3 => (U256::from(22) << 96) | (U256::from(33) << 64),
                5 => U256::from(55),
                6 => U256::from(66),
                7 => U256::from(77),
                8 => (U256::from(88) << 64) | U256::from(99) | (U256::from(44) << 96),
                _ => U256::ZERO,
            })
        };
        let block = U256::from(9);

        let bedrock = L1BlockInfo::try_fetch(storage, block, OpSpecId::CANYON).unwrap();
        assert_eq!(
            bedrock,
            L1BlockInfo {
                l2_block: Some(block),
                l1_base_fee: U256::from(11),
                l1_fee_overhead: Some(U256::from(55)),
                l1_base_fee_scalar: U256::from(66),
                ..Default::default()
            }
        );

        let ecotone = L1BlockInfo {
            l2_block: Some(block),
            l1_base_fee: U256::from(11),
            l1_base_fee_scalar: U256::from(22),
            l1_blob_base_fee: Some(U256::from(77)),
            l1_blob_base_fee_scalar: Some(U256::from(33)),
            ..Default::default()
        };
        assert_eq!(L1BlockInfo::try_fetch(storage, block, OpSpecId::HOLOCENE).unwrap(), ecotone);

        let isthmus = L1BlockInfo {
            operator_fee_scalar: Some(U256::from(88)),
            operator_fee_constant: Some(U256::from(99)),
            ..ecotone
        };
        assert_eq!(L1BlockInfo::try_fetch(storage, block, OpSpecId::ISTHMUS).unwrap(), isthmus);

        let jovian = L1BlockInfo { da_footprint_gas_scalar: Some(44), ..isthmus };
        assert_eq!(L1BlockInfo::try_fetch(storage, block, OpSpecId::LAGOON).unwrap(), jovian);
    }

    #[test]
    fn test_try_fetch_with_empty_ecotone_scalars_reads_the_overhead() {
        let storage = |slot: U256| {
            Ok::<_, core::convert::Infallible>(match slot.to::<u64>() {
                1 => U256::from(11),
                5 => U256::from(55),
                _ => U256::ZERO,
            })
        };
        let info = L1BlockInfo::try_fetch(storage, U256::from(9), OpSpecId::ECOTONE).unwrap();
        assert!(info.empty_ecotone_scalars);
        assert_eq!(info.l1_fee_overhead, Some(U256::from(55)));
    }
}

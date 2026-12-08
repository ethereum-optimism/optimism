//! The EVM environment of an OP block.

use crate::OpTxEnv;
use evm2::{Version, env::BlockEnv};
use op_evm2::{OpEvmTypes, OpSpecId, OpVersion};
use reth_evm::{EvmEnv, EvmTransactionValidationGasRules, EvmTransactionValidationLimits};

/// The OP EVM type family of op-reth.
pub type OpRethEvmTypes = OpEvmTypes<OpTxEnv>;

/// The spec, execution parameters and block environment that op-reth executes an OP block with.
///
/// UPSTREAM-MIRROR(copy): reth@rev:28a437c `reth_evm_ethereum::EthEvmEnv`
///
/// Copies the upstream environment and its [`EvmEnv`] implementation for the OP type family.
#[derive(Clone, Copy, Debug)]
pub struct OpEvmEnv {
    /// The spec of the block and its execution parameters on the chain.
    pub version: OpVersion,
    /// The block environment.
    pub block: BlockEnv<OpRethEvmTypes>,
}

impl OpEvmEnv {
    /// Returns the spec of the block.
    pub const fn spec(&self) -> OpSpecId {
        self.version.spec()
    }
}

impl From<op_evm2::OpEvmEnv> for OpEvmEnv {
    fn from(env: op_evm2::OpEvmEnv) -> Self {
        let op_evm2::OpEvmEnv { version, block } = env;
        Self { version, block }
    }
}

impl AsRef<BlockEnv<OpRethEvmTypes>> for OpEvmEnv {
    fn as_ref(&self) -> &BlockEnv<OpRethEvmTypes> {
        &self.block
    }
}

impl EvmEnv for OpEvmEnv {
    type EvmTypes = OpRethEvmTypes;

    fn spec_id(&self) -> OpSpecId {
        self.spec()
    }

    fn chain_id(&self) -> u64 {
        self.version.version().chain_id
    }

    fn block_env(&self) -> &BlockEnv<OpRethEvmTypes> {
        &self.block
    }

    fn block_env_mut(&mut self) -> &mut BlockEnv<OpRethEvmTypes> {
        &mut self.block
    }

    fn version(&self) -> &Version {
        self.version.version()
    }

    fn version_mut(&mut self) -> &mut Version {
        self.version.version_mut()
    }

    fn block_base_fee(&self) -> u64 {
        self.block.basefee.saturating_to()
    }

    fn block_blob_base_fee(&self) -> u64 {
        self.block.blob_basefee.saturating_to()
    }

    fn transaction_validation_limits(&self) -> EvmTransactionValidationLimits {
        // `u64::MAX` means there is no cap, which the pool expects as `0`.
        let tx_gas_limit_cap = match self.version().tx_gas_caps().0 {
            u64::MAX => 0,
            cap => cap,
        };

        EvmTransactionValidationLimits {
            max_initcode_size: self.version().max_initcode_size,
            tx_gas_limit_cap,
        }
    }

    fn transaction_validation_gas_rules(&self) -> EvmTransactionValidationGasRules {
        EvmTransactionValidationGasRules { version: *self.version() }
    }

    fn uses_separate_block_gas(&self) -> bool {
        self.version().feature(evm2::EvmFeatures::EIP8037)
    }

    fn regular_gas_limit_cap(&self) -> u64 {
        self.version().tx_gas_limit_cap
    }

    fn with_nonce_check_disabled(mut self) -> Self {
        self.version_mut().features.remove(evm2::EvmFeatures::NONCE_CHECK);
        self
    }

    fn with_balance_check_disabled(mut self) -> Self {
        self.version_mut().features.remove(evm2::EvmFeatures::BALANCE_CHECK);
        self
    }
}

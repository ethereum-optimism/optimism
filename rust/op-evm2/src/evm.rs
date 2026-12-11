//! Contains the OP EVM type family and its constructor.
use crate::{AsOpTx, L1BlockInfo, OpSpecId, OpTx, handler::op_tx_registry, result::OpTxResultExt};
use alloy_primitives::U256;
use core::marker::PhantomData;
use evm2::{
    BaseEvmConfigSelector, Evm, EvmTypesHost, ExecutionConfig, TxResultExt, Version,
    env::BlockEnv,
    evm::{DynDatabase, precompile::PrecompileProvider},
};

/// The OP EVM type family, with transactions of type `X`.
#[derive(Debug)]
pub struct OpEvmTypes<X = OpTx>(PhantomData<fn() -> X>);

impl<X: AsOpTx> EvmTypesHost for OpEvmTypes<X> {
    // No OP fork changes an opcode, so the Ethereum opcode tables of the mapped spec apply.
    type ConfigSelector = BaseEvmConfigSelector;
    type SpecId = OpSpecId;
    type Tx = X;
    type EvmExt = OpEvmExt;
    type MessageExt = ();
    type MessageResultExt = ();
    type TxEnvExt = ();
    type TxResultExt = OpTxResultExt;
    type BlockEnvExt = ();
    type Host<'a> = Evm<'a, Self>;
}

/// The OP EVM, with transactions of type `X`.
pub type OpEvm<'a, X = OpTx> = Evm<'a, OpEvmTypes<X>>;

/// The result of a transaction that the OP EVM executed.
pub type OpTxResult = TxResultExt<OpTxResultExt>;

/// The state that an OP EVM keeps across transactions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpEvmExt {
    /// The L1 fee parameters.
    ///
    /// Before the EVM charges a transaction other than a deposit it reloads these from the
    /// `L1Block` contract, unless `l2_block` is already the number of the block it executes. Set
    /// them together with that `l2_block` to execute with parameters that are not in state.
    pub l1_block_info: L1BlockInfo,
    /// The L1 data fee of the transaction in execution, which its preparation computes and its
    /// settlement credits. Every execution prepares its transaction first.
    pub(crate) tx_l1_cost: U256,
}

/// The execution parameters of an OP spec on a chain. It is built for one spec, which also
/// selects the opcode table, the transaction handlers and the precompiles of the EVM.
#[derive(Clone, Copy, Debug)]
pub struct OpVersion {
    spec: OpSpecId,
    version: Version,
}

impl OpVersion {
    /// Returns the execution parameters of `spec` on the chain `chain_id`.
    pub const fn new(spec: OpSpecId, chain_id: u64) -> Self {
        let mut version = Version::new(spec.into_eth_spec());
        version.chain_id = chain_id;
        Self { spec, version }
    }

    /// Returns the spec of the parameters.
    pub const fn spec(&self) -> OpSpecId {
        self.spec
    }

    /// Returns the parameters.
    pub const fn version(&self) -> &Version {
        &self.version
    }

    /// Returns the parameters, to relax what a caller may change for simulation: the feature bits
    /// that switch a check, the fee charge or the balance top-up off (such as `NONCE_CHECK`,
    /// `EIP3607`, `FEE_CHARGE` or `BALANCE_TOP_UP`), `tx_gas_limit_cap` and `memory_limit`. What
    /// the fork defines (gas parameters, the feature bits of protocol rules, code size and gas
    /// caps) must stay as built.
    pub const fn version_mut(&mut self) -> &mut Version {
        &mut self.version
    }
}

/// Creates an OP EVM with the execution parameters `version` that executes transactions of the
/// block `block` on `database`, with the transaction handlers of their spec and the precompiles
/// that `precompiles` returns for it.
///
/// Pass [`op_precompiles`](crate::op_precompiles) for [`OpTx`], or `|spec| CACHE.get(spec)` with
/// an [`OpPrecompileCache`](crate::OpPrecompileCache) `CACHE` for another transaction type.
pub fn op_evm<'a, X: AsOpTx, P: PrecompileProvider<OpEvmTypes<X>> + 'a>(
    version: OpVersion,
    block: BlockEnv<OpEvmTypes<X>>,
    database: impl DynDatabase + 'a,
    precompiles: impl FnOnce(OpSpecId) -> P,
) -> OpEvm<'a, X> {
    let OpVersion { spec, version } = version;
    Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(spec, version),
        spec,
        block,
        op_tx_registry(spec),
        database,
        precompiles(spec),
    )
}

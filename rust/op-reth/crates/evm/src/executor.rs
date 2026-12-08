//! The OP block executor of op-reth and its factory.
//!
//! [`OpBlockExecutor`] wraps [`op_evm2::OpBlockExecutor`], which implements OP block execution,
//! and adapts it to reth's [`BlockExecutor`] trait.

use crate::{OpEvmEnv, OpRethEvmTypes, OpTxEnv};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use alloy_eip7928::{BlockAccessIndex, BlockAccessList};
use core::fmt::Debug;
use evm2::{
    Precompiles,
    block::{BlockExecutor as _, BlockState},
    evm::{Bal, DynDatabase, PendingState, precompile::PrecompileProvider},
};
use op_alloy_consensus::SDMGasEntry;
use op_evm2::{
    OpBlockExecutionCtx, OpEvm, OpPrecompileCache, OpSpecId, OpTransactionResultWithState,
    PostExecMode,
    post_exec::{PostExecRefundEvent, RefundObserver},
};
use reth_evm::{
    BlockExecutionError, BlockExecutionOutput, BlockExecutor, BlockExecutorFactory, BundleState,
    CommitChanges, ExecutorTx, GasOutput, RecoveredTx, StateUpdate,
};
use reth_optimism_chainspec::OpChainSpec;
use reth_optimism_primitives::{OpReceipt, OpTransactionSigned};

#[cfg(feature = "std")]
use reth_evm::precompile_cache::PrecompileCachePolicy;

/// Returns the precompiles of `spec` for op-reth's transaction type.
pub fn op_reth_precompiles(spec: OpSpecId) -> Precompiles<OpRethEvmTypes> {
    static PRECOMPILES: OpPrecompileCache<OpTxEnv> = OpPrecompileCache::new();
    PRECOMPILES.get(spec)
}

/// Creates the [`RefundObserver`] of each block executor, which proposes the post-execution
/// refunds of the blocks that the node produces.
pub trait RefundObserverFactory: Debug + Send + Sync {
    /// Creates the refund observer of one block.
    fn create(&self) -> Box<dyn RefundObserver<OpTxEnv>>;
}

/// Creates the OP block executors of op-reth and the EVMs they execute with.
#[derive(Debug, Clone)]
pub struct OpBlockExecutorFactory {
    chain_spec: Arc<OpChainSpec>,
    precompiles: fn(OpSpecId) -> Precompiles<OpRethEvmTypes>,
    #[cfg(feature = "std")]
    precompile_cache_policy: PrecompileCachePolicy,
    refund_observer_factory: Option<Arc<dyn RefundObserverFactory>>,
}

impl OpBlockExecutorFactory {
    /// Creates a factory for the chain with `chain_spec`, whose executors produce no
    /// post-execution refunds.
    pub const fn new(chain_spec: Arc<OpChainSpec>) -> Self {
        Self {
            chain_spec,
            precompiles: op_reth_precompiles,
            // Every precompile of `op_reth_precompiles` is a pure function of its input and spec.
            #[cfg(feature = "std")]
            precompile_cache_policy: PrecompileCachePolicy::All,
            refund_observer_factory: None,
        }
    }

    /// Sets the precompiles of each spec, in place of [`op_reth_precompiles`].
    ///
    /// The engine serves none of their results from its precompile cache unless
    /// `with_precompile_cache_policy` says which of them are pure.
    pub fn with_precompiles(
        mut self,
        precompiles: fn(OpSpecId) -> Precompiles<OpRethEvmTypes>,
    ) -> Self {
        self.precompiles = precompiles;
        #[cfg(feature = "std")]
        {
            self.precompile_cache_policy = PrecompileCachePolicy::Disabled;
        }
        self
    }

    /// Sets which precompiles the engine may serve from its precompile cache. Only a precompile
    /// whose output depends on nothing but its input and the spec may be cached.
    #[cfg(feature = "std")]
    pub fn with_precompile_cache_policy(mut self, policy: PrecompileCachePolicy) -> Self {
        self.precompile_cache_policy = policy;
        self
    }

    /// Returns the precompiles of `spec`.
    pub fn precompiles(&self, spec: OpSpecId) -> Precompiles<OpRethEvmTypes> {
        (self.precompiles)(spec)
    }

    /// Returns which precompiles the engine may serve from its precompile cache.
    #[cfg(feature = "std")]
    pub const fn precompile_cache_policy(&self) -> &PrecompileCachePolicy {
        &self.precompile_cache_policy
    }

    /// Sets the factory of the refund observers that the executors produce post-execution
    /// refunds with.
    pub fn with_refund_observer_factory(mut self, factory: Arc<dyn RefundObserverFactory>) -> Self {
        self.refund_observer_factory = Some(factory);
        self
    }

    /// Returns the chain spec.
    pub const fn spec(&self) -> &Arc<OpChainSpec> {
        &self.chain_spec
    }

    /// Creates an EVM for `env` on `db` with the precompiles that `precompiles` returns for the
    /// spec of `env`.
    pub fn build_evm<'a, P: PrecompileProvider<OpRethEvmTypes> + 'a>(
        &self,
        db: impl DynDatabase + 'a,
        env: OpEvmEnv,
        precompiles: impl FnOnce(OpSpecId) -> P,
    ) -> OpEvm<'a, OpTxEnv> {
        let OpEvmEnv { version, block } = env;
        op_evm2::op_evm(version, block, db, precompiles)
    }
}

impl BlockExecutorFactory for OpBlockExecutorFactory {
    type EvmFactory = ();
    type EvmTypes = OpRethEvmTypes;
    type Transaction = OpTransactionSigned;
    type Receipt = OpReceipt;
    type Evm<'a> = OpEvm<'a, OpTxEnv>;
    type EvmEnv = OpEvmEnv;
    type ExecutionCtx<'a> = OpBlockExecutionCtx;
    type Executor<'a> = OpBlockExecutor<'a>;

    fn create_executor<'a>(
        &'a self,
        evm: Self::Evm<'a>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::Executor<'a>
    where
        Self: 'a,
    {
        let producing = matches!(ctx.post_exec_mode, PostExecMode::Produce);
        let mut inner = op_evm2::OpBlockExecutor::new(evm, ctx, self.chain_spec.as_ref());
        if producing && let Some(factory) = &self.refund_observer_factory {
            // reth's `create_executor` cannot fail, and a producer always takes an observer.
            inner
                .set_refund_observer(factory.create())
                .expect("an executor in PostExecMode::Produce takes a refund observer");
        }
        OpBlockExecutor { inner }
    }

    fn evm_factory(&self) -> &Self::EvmFactory {
        &()
    }

    fn evm_with_env<'a, DB>(&self, db: DB, evm_env: Self::EvmEnv) -> Self::Evm<'a>
    where
        DB: DynDatabase + 'a,
    {
        self.build_evm(db, evm_env, self.precompiles)
    }
}

/// UPSTREAM-MIRROR(copy): reth@rev:28a437c `reth_evm_ethereum::EthBlockExecutor`
///
/// Executes the transactions of an OP block: forwards reth's [`BlockExecutor`] to the inner
/// [`op_evm2::OpBlockExecutor`] like upstream forwards to evm2's Ethereum executor.
#[derive(Debug)]
pub struct OpBlockExecutor<'a> {
    /// The executor of `op-evm2`.
    pub inner: op_evm2::OpBlockExecutor<'a, OpTxEnv>,
}

impl<'a> OpBlockExecutor<'a> {
    /// Returns the execution context.
    pub const fn ctx(&self) -> &OpBlockExecutionCtx {
        self.inner.ctx()
    }

    /// Returns the state changes of the transactions committed so far.
    pub const fn block_state(&self) -> &BlockState {
        self.inner.block_state()
    }

    /// Commits state changes that no transaction made to the EVM and the block.
    pub fn commit_pending_state(&mut self, state: &PendingState) {
        self.inner.commit_pending_state(state);
    }

    /// See [`op_evm2::OpBlockExecutor::post_exec_entries`].
    pub const fn post_exec_entries(&self) -> &[SDMGasEntry] {
        self.inner.post_exec_entries()
    }

    /// See [`op_evm2::OpBlockExecutor::take_post_exec_entries`].
    pub fn take_post_exec_entries(&mut self) -> Vec<SDMGasEntry> {
        self.inner.take_post_exec_entries()
    }

    /// See [`op_evm2::OpBlockExecutor::take_refund_events_by_tx`].
    pub fn take_refund_events_by_tx(&mut self) -> Vec<Vec<PostExecRefundEvent>> {
        self.inner.take_refund_events_by_tx()
    }

    /// See [`op_evm2::OpBlockExecutor::resume_at_tx_index`].
    pub fn resume_at_tx_index(&mut self, first_tx_index: u64) -> Result<(), BlockExecutionError> {
        self.inner.resume_at_tx_index(first_tx_index)
    }
}

impl<'a> BlockExecutor for OpBlockExecutor<'a> {
    type Transaction = OpTransactionSigned;
    type Receipt = OpReceipt;
    type Evm = OpEvm<'a, OpTxEnv>;
    type TransactionResultWithState = OpTransactionResultWithState<OpTxEnv>;
    type BlockAccessList = Bal;

    fn evm(&self) -> &Self::Evm {
        self.inner.evm()
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        self.inner.evm_mut()
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.inner.set_state_hook(hook)
    }

    fn convert_block_access_list(
        block_access_list: &BlockAccessList,
    ) -> Result<Self::BlockAccessList, BlockExecutionError> {
        Bal::try_from(block_access_list.as_slice()).map_err(BlockExecutionError::other)
    }

    fn set_block_access_list(&mut self, block_access_list: Arc<Self::BlockAccessList>) {
        self.inner.set_block_access_list(block_access_list);
    }

    fn set_block_access_index(&mut self, index: BlockAccessIndex) {
        self.inner.set_block_access_index(index);
    }

    fn enable_block_access_list_builder(&mut self) {
        self.inner.enable_block_access_list_builder();
    }

    fn take_block_access_list(&mut self) -> Option<BlockAccessList> {
        self.inner.take_block_access_list().map(Into::into)
    }

    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.inner.apply_pre_execution_changes()
    }

    fn into_state(self) -> BundleState {
        self.inner.into_state()
    }

    fn validate_transaction_gas_limit(
        &mut self,
        gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        self.inner.validate_transaction_gas_limit(gas_limit)
    }

    fn execute_transaction_with_commit_condition(
        &mut self,
        transaction: impl ExecutorTx<Self>,
        commit: impl FnOnce(&evm2::TxResult<OpRethEvmTypes>, evm2::TxStateChanges<'_>) -> CommitChanges,
    ) -> Result<Option<GasOutput>, BlockExecutionError> {
        let (transaction, tx) = transaction.into_parts();
        self.inner.execute_transaction_with_commit_condition((transaction, tx.tx()), commit)
    }

    fn execute_transaction_without_commit(
        &mut self,
        transaction: impl ExecutorTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        let (transaction, tx) = transaction.into_parts();
        self.inner.execute_transaction_without_commit((transaction, tx.tx()))
    }

    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        self.inner.commit_transaction(output)
    }

    fn receipts(&self) -> &[Self::Receipt] {
        self.inner.receipts()
    }

    fn finish_with_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<BlockAccessList>), BlockExecutionError>
    {
        let (output, bal) = self.finish_with_prepared_block_access_list()?;
        Ok((output, bal.map(Into::into)))
    }

    fn finish_with_prepared_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<Bal>), BlockExecutionError> {
        let (output, bal) = self.inner.finish_with_block_access_list()?;
        Ok((output.into(), bal))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConfigurePostExecEvm, OpEvmConfig, PostExecMode, is_invalid_payload_error};
    use alloy_consensus::{Block, Header, SignableTransaction, TxEip1559, transaction::Recovered};
    use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use evm2::{
        Inspector,
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB, precompile::PrecompileOutput},
        precompiles::{Precompile, PrecompileId},
    };
    use op_evm2::{
        constants::L1_BLOCK_CONTRACT,
        op_precompile_map,
        post_exec::{PostExecExecutedTx, PostExecTxContext, RevertToCheckpointError},
    };
    use reth_evm::{
        ConfigureEvm, database::StateProviderDatabase, precompile_cache::PrecompileCacheMap,
    };
    use reth_optimism_chainspec::{OP_DEV, OpChainSpecBuilder};
    use reth_optimism_primitives::OpBlock;
    use reth_primitives_traits::{Account, Bytecode as RethBytecode, SealedBlock};
    use reth_storage_api::EvmStateProvider;
    use reth_storage_errors::provider::{ProviderError, ProviderResult};
    use std::borrow::Cow;

    const CALLER: Address = Address::repeat_byte(0xaa);
    const TARGET: Address = Address::repeat_byte(0x33);
    const REFUND: u64 = 1_000;

    /// Proposes [`REFUND`] for the first transaction it observes and nothing after, so a refund
    /// on a later transaction reveals an observer that did not start fresh.
    #[derive(Default)]
    struct FirstTxObserver {
        observed_txs: u64,
        checkpoint: u64,
    }

    impl Inspector<OpRethEvmTypes> for FirstTxObserver {}

    impl RefundObserver<OpTxEnv> for FirstTxObserver {
        fn begin_tx(&mut self, _: PostExecTxContext) {}

        fn note_account_touch(&mut self, _: Address) {}

        fn finish_tx(&mut self) -> PostExecExecutedTx {
            let refund_total = if self.observed_txs == 0 { REFUND } else { 0 };
            self.observed_txs += 1;
            PostExecExecutedTx { refund_total, refund_events: Vec::new() }
        }

        fn checkpoint(&mut self) {
            self.checkpoint = self.observed_txs;
        }

        fn revert_to_checkpoint(&mut self) -> Result<(), RevertToCheckpointError> {
            self.observed_txs = self.checkpoint;
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct CountingFactory {
        created: AtomicUsize,
    }

    impl RefundObserverFactory for CountingFactory {
        fn create(&self) -> Box<dyn RefundObserver<OpTxEnv>> {
            self.created.fetch_add(1, Ordering::Relaxed);
            Box::new(FirstTxObserver::default())
        }
    }

    fn config() -> OpEvmConfig {
        OpEvmConfig::optimism(Arc::new(
            OpChainSpecBuilder::default()
                .chain(OP_DEV.chain)
                .genesis(OP_DEV.genesis.clone())
                .jovian_activated()
                .build(),
        ))
    }

    /// An empty block with a zero base fee.
    fn block() -> SealedBlock<OpBlock> {
        SealedBlock::seal_slow(Block {
            header: Header {
                number: 1,
                gas_limit: 30_000_000,
                base_fee_per_gas: Some(0),
                parent_beacon_block_root: Some(B256::ZERO),
                ..Default::default()
            },
            body: Default::default(),
        })
    }

    /// A funded caller and a contract that reads a cold slot, which spends enough gas above the
    /// calldata floor that the executor grants [`REFUND`] in full.
    fn db() -> InMemoryDB {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &CALLER,
            AccountInfo::default().with_balance(U256::from(1u64 << 40)),
        );
        db.insert_account_info(&TARGET, AccountInfo::default().with_code(target_code()));
        db
    }

    /// PUSH1 0; SLOAD; POP; STOP
    fn target_code() -> Bytecode {
        Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x54, 0x50, 0x00]))
    }

    fn call(nonce: u64) -> Recovered<OpTransactionSigned> {
        call_to(TARGET, nonce)
    }

    fn call_to(to: Address, nonce: u64) -> Recovered<OpTransactionSigned> {
        let tx = TxEip1559 {
            chain_id: OP_DEV.chain.id(),
            nonce,
            gas_limit: 100_000,
            to: TxKind::Call(to),
            ..Default::default()
        }
        .into_signed(Signature::new(U256::ZERO, U256::ZERO, false));
        Recovered::new_unchecked(tx.into(), CALLER)
    }

    /// Executes and commits `tx`, and returns the refund the executor granted it.
    fn execute(executor: &mut OpBlockExecutor<'_>, tx: Recovered<OpTransactionSigned>) -> u64 {
        let output = executor.execute_transaction_without_commit(tx).expect("the tx executes");
        let refund = output.post_exec().map_or(0, |adjustment| adjustment.refund);
        executor.commit_transaction(output).expect("the tx commits");
        refund
    }

    #[test]
    fn producer_refunds_through_the_observer_of_the_configured_factory() {
        let factory = Arc::new(CountingFactory::default());
        let config = config().with_refund_observer_factory(factory.clone());
        let block = block();
        let mut executor = config
            .post_exec_executor_for_block(db(), &block, PostExecMode::Produce)
            .expect("the executor builds");

        assert_eq!(factory.created.load(Ordering::Relaxed), 1);
        assert_eq!(execute(&mut executor, call(0)), REFUND);
        assert_eq!(execute(&mut executor, call(1)), 0, "one observer spans the block");
        assert_eq!(
            executor.post_exec_entries(),
            [SDMGasEntry { index: 0, gas_refund: REFUND }],
            "the block's post-exec transaction carries the granted refund"
        );
    }

    #[test]
    fn each_executor_gets_a_fresh_observer() {
        let factory = Arc::new(CountingFactory::default());
        let config = config().with_refund_observer_factory(factory.clone());
        let block = block();

        let mut first = config
            .post_exec_executor_for_block(db(), &block, PostExecMode::Produce)
            .expect("the first executor builds");
        assert_eq!(execute(&mut first, call(0)), REFUND);

        let mut second = config
            .post_exec_executor_for_block(db(), &block, PostExecMode::Produce)
            .expect("the second executor builds");
        assert_eq!(factory.created.load(Ordering::Relaxed), 2);
        assert_eq!(
            execute(&mut second, call(0)),
            REFUND,
            "the observer of the first executor must not carry over"
        );
    }

    #[test]
    fn executor_that_does_not_produce_gets_no_observer() {
        let factory = Arc::new(CountingFactory::default());
        let config = config().with_refund_observer_factory(factory.clone());
        let block = block();
        let mut executor = config
            .post_exec_executor_for_block(db(), &block, PostExecMode::Disabled)
            .expect("the executor builds");

        assert_eq!(factory.created.load(Ordering::Relaxed), 0);
        assert_eq!(execute(&mut executor, call(0)), 0);
        assert!(executor.post_exec_entries().is_empty());
    }

    const COUNTER: Address = Address::repeat_byte(0xcc);
    static COUNTER_CALLS: AtomicU64 = AtomicU64::new(0);

    /// The OP precompiles and, at [`COUNTER`], an impure precompile that counts its calls.
    fn counting_precompiles(spec: OpSpecId) -> Precompiles<OpRethEvmTypes> {
        let mut precompiles = Precompiles::new(Cow::Owned(op_precompile_map(spec)));
        precompiles.as_map_mut().insert(Precompile::new(
            COUNTER,
            PrecompileId::custom("counter"),
            |_, _, _| {
                let calls = COUNTER_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(PrecompileOutput::new(Bytes::copy_from_slice(&calls.to_be_bytes())))
            },
        ));
        precompiles
    }

    /// Calls [`COUNTER`] in two blocks that the engine executes with one precompile cache, and
    /// returns how often the precompile ran.
    fn counter_runs_on_the_engine_path(config: &OpEvmConfig) -> u64 {
        let block = block();
        let cache = PrecompileCacheMap::default();
        let before = COUNTER_CALLS.load(Ordering::Relaxed);
        for _ in 0..2 {
            let env = config.evm_env(block.header()).expect("the env builds");
            let evm = config.evm_with_precompile_cache(db(), env, cache.clone(), false);
            let ctx = config.context_for_block(&block).expect("the context builds");
            let mut executor = config.block_executor_factory().create_executor(evm, ctx);
            executor.apply_pre_execution_changes().expect("the pre-execution changes apply");
            execute(&mut executor, call_to(COUNTER, 0));
        }
        COUNTER_CALLS.load(Ordering::Relaxed) - before
    }

    /// A precompile set installed with `with_precompiles` may hold impure precompiles, so the
    /// engine caches none of its results unless the caller states a policy.
    #[test]
    fn custom_precompiles_are_uncached_unless_a_policy_says_otherwise() {
        let custom = config().with_precompiles(counting_precompiles);
        assert_eq!(counter_runs_on_the_engine_path(&custom), 2, "each call executes");

        let cached = custom.with_precompile_cache_policy(PrecompileCachePolicy::All);
        assert_eq!(counter_runs_on_the_engine_path(&cached), 1, "the second call is cached");
    }

    #[test]
    fn op_precompiles_are_cached() {
        assert!(matches!(
            config().executor_factory.precompile_cache_policy(),
            PrecompileCachePolicy::All
        ));
    }

    /// The state of [`db`] behind reth's state provider interface, whose storage reads of
    /// `failing` return a provider error.
    struct FailingStorage {
        failing: Address,
    }

    impl EvmStateProvider for FailingStorage {
        fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
            Ok(match *address {
                CALLER => Some(Account { balance: U256::from(1u64 << 40), ..Default::default() }),
                TARGET => Some(Account {
                    bytecode_hash: Some(target_code().hash_slow()),
                    ..Default::default()
                }),
                _ => None,
            })
        }

        fn block_hash(&self, _: u64) -> ProviderResult<Option<B256>> {
            Ok(None)
        }

        fn bytecode_by_hash(&self, _: &B256) -> ProviderResult<Option<RethBytecode>> {
            Ok(Some(RethBytecode(target_code())))
        }

        fn storage(&self, account: Address, _: B256) -> ProviderResult<Option<U256>> {
            if account == self.failing {
                return Err(ProviderError::StateAtBlockPruned(0));
            }
            Ok(None)
        }
    }

    /// Executes [`call`] on a state whose storage reads of `failing` fail, and returns the error.
    fn execute_with_failing_storage(failing: Address) -> BlockExecutionError {
        let config = config();
        let block = block();
        let db = StateProviderDatabase::new(FailingStorage { failing });
        let mut executor = config
            .post_exec_executor_for_block(db, &block, PostExecMode::Disabled)
            .expect("the executor builds");
        executor.apply_pre_execution_changes().expect("the pre-execution changes apply");
        executor.execute_transaction_without_commit(call(0)).expect_err("the storage read fails")
    }

    /// A provider error is a failure of the node, not of the block: it must stay internal, so
    /// that the block is retried and neither the transaction nor the block is marked invalid.
    #[rstest::rstest]
    #[case::contract_storage(TARGET)]
    #[case::fee_parameters(L1_BLOCK_CONTRACT)]
    fn provider_error_during_execution_is_internal(#[case] failing: Address) {
        let err = execute_with_failing_storage(failing);

        assert!(matches!(err, BlockExecutionError::Internal(_)), "{err:?}");
        assert!(!is_invalid_payload_error(&err), "{err:?}");
        assert!(
            err.to_string().contains(&ProviderError::StateAtBlockPruned(0).to_string()),
            "the error is the provider's: {err:?}"
        );
    }

    #[test]
    fn producer_without_an_observer_factory_refunds_nothing() {
        let config = config();
        let block = block();
        let mut executor = config
            .post_exec_executor_for_block(db(), &block, PostExecMode::Produce)
            .expect("the executor builds");

        assert_eq!(execute(&mut executor, call(0)), 0);
        assert!(executor.post_exec_entries().is_empty());
    }
}

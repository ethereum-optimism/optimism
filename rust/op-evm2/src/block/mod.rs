//! Contains the OP block executor.
//!
//! [`OpBlockExecutor`] executes the transactions of one block on an [`OpEvm`] and produces their
//! receipts and the state changes of the block.
use crate::{
    AsOpTx, L1BlockInfo, OpEvm, OpEvmTypes, OpSpecId, OpTx, OpTxResult,
    constants::{BASE_FEE_RECIPIENT, L1_BLOCK_CONTRACT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT},
    post_exec::{
        PostExecAdjustment, PostExecExecutedTx, PostExecMode, PostExecRefundEvent, PostExecState,
        PostExecTxContext, PostExecTxKind, RefundCorrection, RefundObserver,
        sanitize_producer_refund,
    },
    transaction::tx_da_footprint,
};
use alloc::{boxed::Box, format, string::String, sync::Arc, vec::Vec};
use alloy_consensus::{Eip658Value, Receipt, Transaction, transaction::Recovered};
use alloy_eips::eip7685::Requests;
use alloy_op_hardforks::OpHardforks;
use alloy_primitives::{Address, B256, Bytes};
use core::borrow::Borrow;
use evm2::{
    SpecId, TxResult, TxResultWithState, TxStateChanges,
    block::{
        BlockExecutionError, BlockExecutionOutput, BlockExecutionResult, BlockExecutor, BlockState,
        BlockValidationError, BundleState, CommitChanges, ExecutableTx, GasOutput, StateUpdate,
        ethereum::execution::{self, commit_detached_transaction, map_transaction_error},
        map_database_error, map_handler_error,
    },
    bytecode::Bytecode,
    evm::{
        BEACON_ROOTS_ADDRESS, Bal, BlockAccessIndex, ExecutedTx, HISTORY_STORAGE_ADDRESS,
        PendingState, SystemTx,
    },
    registry::HandlerResult,
    version::GasId,
};
use op_alloy_consensus::{
    OpDepositReceipt, OpReceipt, OpTxEnvelope, OpTxType, PostExecPayload, SDMGasEntry,
};

mod canyon;
use canyon::{CREATE_2_DEPLOYER_ADDRESS, CREATE_2_DEPLOYER_CODE, CREATE_2_DEPLOYER_CODE_HASH};

mod error;
pub use error::{OpBlockExecutionError, is_invalid_payload_error};

mod result;
pub use result::OpTransactionResultWithState;

mod settlement;
use settlement::apply_refund_to_result;

#[cfg(test)]
mod tests;

/// What the execution of an OP block needs besides its EVM environment and its transactions.
#[derive(Clone, Debug, Default)]
pub struct OpBlockExecutionCtx {
    /// The hash of the parent block.
    pub parent_hash: B256,
    /// Whether the block is the activation block of a fork from Jovian on, which must contain
    /// only deposits. See [`OpHardforks::is_no_user_tx_activation_block`].
    pub no_user_tx_activation_block: bool,
    /// The parent beacon block root of the block.
    pub parent_beacon_block_root: Option<B256>,
    /// The extra data of the block. Execution does not read it.
    pub extra_data: Bytes,
    /// How the block treats post-execution gas refunds.
    pub post_exec_mode: PostExecMode,
}

/// The rules of the chain that depend on the forks that are active in the block.
#[derive(Clone, Copy, Debug)]
struct ForkRules {
    regolith: bool,
    canyon: bool,
    /// Whether the block is the first of Canyon, which deploys the create2 deployer.
    canyon_transition: bool,
    cancun: bool,
    prague: bool,
    jovian: bool,
}

impl ForkRules {
    /// Returns the rules of a block at `timestamp` that executes with `spec`. The chain's
    /// hardforks only tell whether the block is the first of a fork, which `spec` cannot.
    fn new(spec: OpSpecId, chain_spec: impl OpHardforks, timestamp: u64) -> Self {
        let has = |fork| spec.is_enabled_in(fork);
        let eth_spec = spec.into_eth_spec();
        let canyon = has(OpSpecId::CANYON);
        Self {
            regolith: has(OpSpecId::REGOLITH),
            canyon,
            // The block time is 2 seconds or less, so the parent is at most that far back. A
            // chain with Canyon from genesis deploys the contract in its genesis state.
            canyon_transition: canyon &&
                !chain_spec.is_canyon_active_at_timestamp(timestamp.saturating_sub(2)),
            cancun: eth_spec.enables(SpecId::CANCUN),
            prague: eth_spec.enables(SpecId::PRAGUE),
            jovian: has(OpSpecId::JOVIAN),
        }
    }
}

type StateHook = Option<Box<dyn FnMut(StateUpdate) + Send>>;

/// Executes the transactions of one OP block.
///
/// The executor applies the rules of a block around the transactions that its [`OpEvm`]
/// executes: the state changes before the first transaction, the gas and DA footprint limits of
/// the block, the receipts, and post-execution gas refunds ([`PostExecMode`]).
///
/// The forks of the block rules are those of the EVM's spec. The chain's hardforks only tell
/// whether the block is the first of a fork, at the timestamp of the EVM's block, so the EVM must
/// be built for that block on the same chain: see
/// [`OpEvmEnv::for_block`](crate::OpEvmEnv::for_block).
///
/// The signer of a deposit must be its `from` address.
pub struct OpBlockExecutor<'a, X: AsOpTx = OpTx> {
    evm: OpEvm<'a, X>,
    ctx: OpBlockExecutionCtx,
    rules: ForkRules,
    block_state: BlockState,
    state_hook: StateHook,
    receipts: Vec<OpReceipt>,
    gas_used: u64,
    evm_gas_used: u64,
    da_footprint_used: u64,
    post_exec: PostExecState,
    refund_observer: Option<Box<dyn RefundObserver<X> + 'a>>,
    refund_events_by_tx: Vec<Vec<PostExecRefundEvent>>,
    first_tx_index: u64,
    /// The fee parameters that settle refunds, once the first refund of the block read them.
    settlement_l1_block_info: Option<L1BlockInfo>,
}

impl<X: AsOpTx> core::fmt::Debug for OpBlockExecutor<'_, X> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpBlockExecutor")
            .field("ctx", &self.ctx)
            .field("rules", &self.rules)
            .field("receipts", &self.receipts.len())
            .field("gas_used", &self.gas_used)
            .field("evm_gas_used", &self.evm_gas_used)
            .field("da_footprint_used", &self.da_footprint_used)
            .field("post_exec", &self.post_exec)
            .field("has_refund_observer", &self.refund_observer.is_some())
            .field("first_tx_index", &self.first_tx_index)
            .finish_non_exhaustive()
    }
}

impl<'a, X: AsOpTx> OpBlockExecutor<'a, X> {
    /// Creates the executor of the block that `evm` is built for, on the chain with the
    /// hardforks `chain_spec`. The rules of the block follow the spec of `evm`, and only whether
    /// the block is the first of Canyon follows `chain_spec`.
    pub fn new(evm: OpEvm<'a, X>, ctx: OpBlockExecutionCtx, chain_spec: impl OpHardforks) -> Self {
        let rules =
            ForkRules::new(evm.config_spec_id(), chain_spec, evm.block().timestamp.saturating_to());
        let post_exec = PostExecState::new(ctx.post_exec_mode.clone());
        Self {
            evm,
            ctx,
            rules,
            block_state: BlockState::new(),
            state_hook: None,
            receipts: Vec::new(),
            gas_used: 0,
            evm_gas_used: 0,
            da_footprint_used: 0,
            post_exec,
            refund_observer: None,
            refund_events_by_tx: Vec::new(),
            first_tx_index: 0,
            settlement_l1_block_info: None,
        }
    }

    /// Sets the source of the refunds that the executor grants. Without one, a producer grants
    /// none.
    ///
    /// # Errors
    ///
    /// Returns an error unless the executor started in [`PostExecMode::Produce`], the only mode
    /// that takes refunds from an observer.
    pub fn set_refund_observer(
        &mut self,
        observer: Box<dyn RefundObserver<X> + 'a>,
    ) -> Result<(), BlockExecutionError> {
        if !self.post_exec.is_producing() {
            return Err(BlockExecutionError::msg(
                "a refund observer needs an executor in PostExecMode::Produce",
            ));
        }
        self.refund_observer = Some(observer);
        Ok(())
    }

    /// Returns the context of the block. Its
    /// [`post_exec_mode`](OpBlockExecutionCtx::post_exec_mode) is the mode that the executor
    /// started in, not the state of the payload that the executor has consumed or produced since.
    pub const fn ctx(&self) -> &OpBlockExecutionCtx {
        &self.ctx
    }

    /// Returns the state changes of the transactions committed so far.
    pub const fn block_state(&self) -> &BlockState {
        &self.block_state
    }

    /// Returns the gas that the receipts of the committed transactions account for.
    pub const fn gas_used(&self) -> u64 {
        self.gas_used
    }

    /// Returns the gas that the EVM used for the committed transactions, before post-execution
    /// refunds. The block gas limit bounds it.
    pub const fn evm_gas_used(&self) -> u64 {
        self.evm_gas_used
    }

    /// Returns the DA footprint of the committed transactions. Zero before Jovian.
    pub const fn da_footprint_used(&self) -> u64 {
        self.da_footprint_used
    }

    /// Returns the refund entries of the transactions that the executor committed in
    /// [`PostExecMode::Produce`], which the post-exec transaction of the block carries.
    pub const fn post_exec_entries(&self) -> &[SDMGasEntry] {
        self.post_exec.produced_entries()
    }

    /// Takes the entries of [`Self::post_exec_entries`].
    pub fn take_post_exec_entries(&mut self) -> Vec<SDMGasEntry> {
        self.post_exec.take_entries()
    }

    /// Takes the refund attribution of each committed transaction other than a post-exec
    /// transaction, in the order of their receipts. Empty unless the executor produces refunds.
    pub fn take_refund_events_by_tx(&mut self) -> Vec<Vec<PostExecRefundEvent>> {
        core::mem::take(&mut self.refund_events_by_tx)
    }

    /// Resumes the block at the transaction index `first_tx_index`, after a prefix that another
    /// executor ran.
    ///
    /// The caller supplies the state after the prefix as the state of this executor's EVM and
    /// does not call [`BlockExecutor::apply_pre_execution_changes`], which the prefix applied.
    /// In [`PostExecMode::Verify`] the payload's entries for indexes below `first_tx_index` count
    /// as applied, so the prefix must have run against exactly those entries. The receipts, the
    /// refund events and the gas totals, including the block gas and DA footprint budgets, cover
    /// only the transactions that this executor runs.
    ///
    /// # Errors
    ///
    /// Returns the payload errors of [`BlockExecutor::apply_pre_execution_changes`], an error
    /// once the executor has committed a transaction, and an error in [`PostExecMode::Produce`],
    /// whose entries and refund observer state cannot be rebuilt from the state after the prefix.
    pub fn resume_at_tx_index(&mut self, first_tx_index: u64) -> Result<(), BlockExecutionError> {
        if !self.receipts.is_empty() {
            return Err(BlockExecutionError::msg(
                "cannot resume a block after the executor has committed transactions",
            ));
        }
        if self.post_exec.is_producing() {
            return Err(BlockExecutionError::msg(
                "cannot resume a post-exec producer mid-block: its entries and refund state are lost",
            ));
        }
        self.check_post_exec_payload()?;
        self.first_tx_index = first_tx_index;
        self.post_exec.skip_verifier_entries_before(first_tx_index);
        Ok(())
    }

    /// Marks the block-scoped state of the refund observer, so that
    /// [`Self::revert_refund_checkpoint`] can undo the transactions executed from here on. Does
    /// nothing unless the executor produces refunds with an observer.
    ///
    /// [`BlockExecutor::execute_transaction_with_commit_condition`] does both itself. A caller
    /// of [`BlockExecutor::execute_transaction_without_commit`] that may not commit the result
    /// must call them, or the refunds of later transactions account for a transaction that is
    /// not in the block.
    pub fn refund_checkpoint(&mut self) {
        if let Some(observer) = self.refund_observer.as_deref_mut() {
            observer.checkpoint();
        }
    }

    /// Undoes what the refund observer recorded since the last [`Self::refund_checkpoint`].
    ///
    /// # Errors
    ///
    /// Returns an internal error that holds the observer's
    /// [`RevertToCheckpointError`](crate::post_exec::RevertToCheckpointError). The observer's
    /// state is unspecified from then on, so the block cannot be continued.
    pub fn revert_refund_checkpoint(&mut self) -> Result<(), BlockExecutionError> {
        let Some(observer) = self.refund_observer.as_deref_mut() else { return Ok(()) };
        observer.revert_to_checkpoint().map_err(BlockExecutionError::other)
    }

    /// Commits state changes that no transaction made to the EVM and the block.
    pub fn commit_pending_state(&mut self, state: &PendingState) {
        execution::commit_pending_state(
            &mut self.evm,
            &mut self.block_state,
            self.state_hook.is_some(),
            &mut state_sink(&mut self.state_hook),
            state,
        );
    }

    /// Returns the index in the block of the next transaction to commit.
    const fn next_tx_index(&self) -> u64 {
        // A block holds far fewer transactions than an index can count.
        self.first_tx_index + self.receipts.len() as u64
    }

    fn block_number(&self) -> u64 {
        self.evm.block().number.saturating_to()
    }

    fn block_gas_limit(&self) -> u64 {
        self.evm.block().gas_limit.saturating_to()
    }

    /// Fails if the post-exec payload of the block is known to be invalid before execution.
    fn check_post_exec_payload(&self) -> Result<(), BlockExecutionError> {
        if let Some(reason) = self.post_exec.invalid_reason() {
            return Err(invalid_post_exec_payload(reason));
        }
        if let Some(reason) = self.post_exec.verify_block_number(self.block_number()) {
            return Err(invalid_post_exec_payload(reason));
        }
        Ok(())
    }

    /// UPSTREAM-MIRROR(port): evm2@rev:66687c1
    /// `evm2::block::ethereum::execution::execute_system_call`
    ///
    /// Calls a system contract and commits the state changes of the call. Like upstream, a call
    /// that reverts or halts is not an error. Re-check that upstream still accepts both for the
    /// beacon roots and the history storage contract.
    fn system_call(&mut self, address: Address, data: Bytes) -> Result<(), BlockExecutionError> {
        let output = self
            .evm
            .system_call(SystemTx::new(address, data))
            .map(ExecutedTx::detach)
            .map_err(map_handler_error)?;
        let _ = commit_detached_transaction(
            &mut self.evm,
            &mut self.block_state,
            self.state_hook.is_some(),
            &mut state_sink(&mut self.state_hook),
            output,
        );
        Ok(())
    }

    /// Sets the code of the create2 deployer, which Canyon deploys in its first block.
    fn deploy_create2_deployer(&mut self) -> Result<(), BlockExecutionError> {
        let before =
            self.evm.read_account_info(&CREATE_2_DEPLOYER_ADDRESS).map_err(map_database_error)?;
        let mut after = before.clone().unwrap_or_default();
        after.code_hash = CREATE_2_DEPLOYER_CODE_HASH;
        after.code = Some(Bytecode::new_legacy(Bytes::from_static(&CREATE_2_DEPLOYER_CODE)));
        let mut state = PendingState::default();
        state.insert_account(CREATE_2_DEPLOYER_ADDRESS, before, Some(after));
        self.commit_pending_state(&state);
        Ok(())
    }

    /// Returns the DA footprint of a transaction other than a deposit, with the scalar that the
    /// `L1Block` contract holds after the transactions committed so far.
    fn da_footprint(
        &mut self,
        evm_tx: &OpTx,
        tx: &OpTxEnvelope,
    ) -> Result<u64, BlockExecutionError> {
        let state = self.evm.state_mut();
        let scalar = L1BlockInfo::fetch_da_footprint_gas_scalar(|slot| {
            state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &slot)
        })
        .map_err(map_database_error)?
        .into();
        Ok(if evm_tx.encoded().is_empty() {
            tx_da_footprint(tx, scalar)
        } else {
            evm_tx.da_footprint(scalar)
        })
    }

    /// Returns the refund that the payload to verify grants the transaction `tx_index`, which
    /// used `evm_gas_used`. Zero without a payload or an entry for it.
    fn verifier_refund(
        &self,
        tx_index: u64,
        tx_type: OpTxType,
        evm_gas_used: u64,
    ) -> Result<u64, BlockExecutionError> {
        // A deposit and a post-exec transaction are only an error if an entry names them.
        let Some(refund) = self.post_exec.verifier_refund(tx_index) else {
            return Ok(0);
        };
        match tx_type {
            OpTxType::Deposit => Err(invalid_post_exec_payload(format!(
                "payload entry targets deposit tx index {tx_index}"
            ))),
            OpTxType::PostExec => Err(invalid_post_exec_payload(format!(
                "payload entry targets post-exec tx index {tx_index}"
            ))),
            _ if refund > evm_gas_used => Err(invalid_post_exec_payload(format!(
                "payload refund {refund} exceeds evm_gas_used {evm_gas_used} for tx index {tx_index}"
            ))),
            _ => Ok(refund),
        }
    }

    /// Verifies the post-exec transaction `tx_index` with `payload`, which executes nothing:
    /// it carries the refunds of the block.
    fn execute_post_exec_tx(
        &mut self,
        tx_index: u64,
        payload: &PostExecPayload,
    ) -> Result<OpTransactionResultWithState<X>, BlockExecutionError> {
        self.post_exec.verify_post_exec_tx(tx_index, payload).map_err(invalid_post_exec_payload)?;
        self.verifier_refund(tx_index, OpTxType::PostExec, 0)?;
        Ok(OpTransactionResultWithState {
            result: TxResultWithState {
                result: OpTxResult { status: true, ..Default::default() },
                ..Default::default()
            },
            tx_type: OpTxType::PostExec,
            evm_gas_used: 0,
            canonical_gas_used: 0,
            da_footprint: 0,
            depositor_nonce: None,
            post_exec: None,
            refund_correction: None,
            settled_created: Vec::new(),
        })
    }

    /// Returns the DA footprint of a transaction other than a deposit, and fails if it is above
    /// what the block has left.
    fn check_da_footprint(
        &mut self,
        evm_tx: &OpTx,
        tx: &OpTxEnvelope,
    ) -> Result<u64, BlockExecutionError> {
        let available = self.block_gas_limit().saturating_sub(self.da_footprint_used);
        let da_footprint = self.da_footprint(evm_tx, tx)?;
        if da_footprint > available {
            return Err(OpBlockExecutionError::TransactionDaFootprintAboveGasLimit {
                transaction_da_footprint: da_footprint,
                available_block_da_footprint: available,
            }
            .into());
        }
        Ok(da_footprint)
    }

    /// Returns the refund of the transaction `tx_index` with the EVM result `result`: in
    /// [`PostExecMode::Produce`] the refund that `proposal` proposes, with the correction if it
    /// is not taken as proposed, and the attribution; otherwise the refund that the payload to
    /// verify grants.
    fn select_refund(
        &self,
        tx_index: u64,
        tx_type: OpTxType,
        result: &OpTxResult,
        proposal: PostExecExecutedTx,
    ) -> Result<(u64, Option<RefundCorrection>, Vec<PostExecRefundEvent>), BlockExecutionError>
    {
        if !self.post_exec.is_producing() {
            let refund = self.verifier_refund(tx_index, tx_type, result.tx_gas_used())?;
            return Ok((refund, None, Vec::new()));
        }
        // The observer only proposes: a faulty one is contained here, before its refund changes
        // gas, balances, the receipt or the block's payload.
        let max_refund_quotient = self.evm.version().gas_params.get(GasId::MaxRefundQuotient);
        let (refund, correction) = sanitize_producer_refund(
            proposal.refund_total,
            result,
            max_refund_quotient,
            tx_type == OpTxType::Deposit,
        );
        Ok((refund, correction, proposal.refund_events))
    }

    /// Returns the nonce that the sender of a deposit had before it, which the receipt of the
    /// deposit carries from Regolith. `tx_state` holds the state changes of the deposit.
    fn depositor_nonce(
        &mut self,
        tx_state: &PendingState,
        sender: Address,
    ) -> Result<u64, BlockExecutionError> {
        let before = match tx_state.account_changes_for(&sender) {
            Some(changes) => changes.original.map(|account| account.nonce),
            None => self
                .evm
                .read_account_info(&sender)
                .map_err(map_database_error)?
                .map(|account| account.nonce),
        };
        Ok(before.unwrap_or_default())
    }

    /// Executes a transaction in the EVM. In [`PostExecMode::Produce`] the refund observer
    /// inspects the execution next to the inspector of the EVM, if it has one, and proposes the
    /// refund.
    fn transact(
        &mut self,
        tx: &Recovered<X>,
        tx_index: u64,
        is_deposit: bool,
    ) -> (HandlerResult<TxResultWithState<OpEvmTypes<X>>>, PostExecExecutedTx) {
        let Some(observer) = self.refund_observer.as_deref_mut() else {
            let result = self.evm.transact(tx).map(ExecutedTx::detach);
            return (result, PostExecExecutedTx::default());
        };

        observer.begin_tx(PostExecTxContext {
            tx_index,
            kind: if is_deposit { PostExecTxKind::Deposit } else { PostExecTxKind::Normal },
        });
        // The EVM runs one inspector, so its own is taken out and paired with the observer for
        // this transaction. It is put back as the same box, so that its owner still finds it.
        let mut inspectors = (self.evm.clear_inspector(), &mut *observer);
        let result = self.evm.transact_with_inspector(tx, &mut inspectors).map(ExecutedTx::detach);
        if let Some(inspector) = inspectors.0 {
            self.evm.set_boxed_inspector(inspector);
        }
        // The fee vaults are credited outside the interpreter, where the observer does not see
        // them. An invalid transaction counts as well: the observer's checkpoint undoes it.
        if !is_deposit {
            observer.note_account_touch(L1_FEE_RECIPIENT);
            observer.note_account_touch(BASE_FEE_RECIPIENT);
            if self.evm.config_spec_id().is_enabled_in(OpSpecId::ISTHMUS) {
                observer.note_account_touch(OPERATOR_FEE_RECIPIENT);
            }
        }
        (result, observer.finish_tx())
    }

    /// UPSTREAM-MIRROR(port): evm2@rev:66687c1
    /// `evm2::block::ethereum::execution::commit_detached_transaction`
    ///
    /// Commits the state changes of a transaction to the block and to the EVM. Unlike upstream,
    /// an account in `settled_created` counts as created, in the block state and for the storage
    /// that the EVM keeps of it. Re-check how upstream accumulates the changes of a transaction
    /// in the block state, hands the transaction state back to the EVM, and commits a created
    /// account there.
    fn commit_state(&mut self, tx_state: PendingState, settled_created: &[Address]) {
        let stream = self.state_hook.is_some();
        let mut update = StateUpdate::default();
        for mut changes in tx_state.account_changes() {
            changes.created |= settled_created.contains(&changes.address);
            self.block_state.commit_account_changes(changes, stream.then_some(&mut update));
        }
        // A creation discards the storage that the address had, which the EVM would do on the
        // mark that the settlement dropped.
        for address in settled_created {
            self.evm.overlay_db_mut().cache.storage.entry(*address).or_default().wipe();
        }
        // The EVM takes the transaction state back to reuse its allocations.
        self.evm.state_mut().set_pending_state(tx_state);
        self.evm.state_mut().commit_transaction();
        if stream && !update.is_empty() {
            state_sink(&mut self.state_hook)(update);
        }
    }
}

/// Returns the sink of the state updates of a block, which drops them without a hook.
fn state_sink(hook: &mut StateHook) -> impl FnMut(StateUpdate) + '_ {
    move |update| {
        if let Some(hook) = hook {
            hook(update);
        }
    }
}

fn invalid_post_exec_payload(reason: impl Into<String>) -> BlockExecutionError {
    OpBlockExecutionError::InvalidPostExecPayload(reason.into()).into()
}

/// UPSTREAM-MIRROR(port): evm2@rev:66687c1 `evm2::block::ethereum::EthBlockExecutor`
///
/// Follows the structure of upstream's `BlockExecutor` implementation with the OP block rules in
/// place of the Ethereum ones. Differences to re-check: upstream tracks regular and state gas of
/// the block apart once EIP-8037 is active, this tracks the gas used with and without
/// post-execution refunds; upstream clamps the gas limit of a transaction to the transaction gas
/// limit cap in its admission check, this does not; upstream builds and reads block access lists,
/// this ignores them, as no OP fork has block access lists.
impl<'a, X: AsOpTx> BlockExecutor for OpBlockExecutor<'a, X> {
    type Transaction = OpTxEnvelope;
    type Receipt = OpReceipt;
    type EvmTypes = OpEvmTypes<X>;
    type Evm = OpEvm<'a, X>;
    type TransactionResultWithState = OpTransactionResultWithState<X>;

    fn evm(&self) -> &Self::Evm {
        &self.evm
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        &mut self.evm
    }

    fn set_state_hook(&mut self, hook: impl FnMut(StateUpdate) + Send + 'static) -> bool {
        self.state_hook = Some(Box::new(hook));
        true
    }

    /// Does nothing: no OP fork has block access lists.
    fn set_block_access_list(&mut self, _block_access_list: Arc<Bal>) {}

    /// Does nothing: no OP fork has block access lists.
    fn set_block_access_index(&mut self, _index: BlockAccessIndex) {}

    /// Does nothing: no OP fork has block access lists.
    fn enable_block_access_list_builder(&mut self) {}

    /// Returns `None`: no OP fork has block access lists.
    fn take_block_access_list(&mut self) -> Option<Bal> {
        None
    }

    /// UPSTREAM-MIRROR(port): evm2@rev:66687c1
    /// `evm2::block::ethereum::execution::pre_execution_system_call_state_changes`
    ///
    /// Makes the EIP-2935 call before the EIP-4788 call, the reverse of upstream, with
    /// upstream's conditions for each, and then deploys the create2 deployer in the first block
    /// of Canyon. Re-check the conditions of both calls.
    fn apply_pre_execution_changes(&mut self) -> Result<(), BlockExecutionError> {
        self.check_post_exec_payload()?;
        let is_genesis = self.block_number() == 0;

        if self.rules.prague && !is_genesis {
            self.system_call(HISTORY_STORAGE_ADDRESS, self.ctx.parent_hash.0.into())?;
        }

        if self.rules.cancun {
            let parent_beacon_block_root = self
                .ctx
                .parent_beacon_block_root
                .ok_or(BlockValidationError::MissingParentBeaconBlockRoot)?;
            if !is_genesis {
                self.system_call(BEACON_ROOTS_ADDRESS, parent_beacon_block_root.0.into())?;
            } else if !parent_beacon_block_root.is_zero() {
                return Err(BlockValidationError::CancunGenesisParentBeaconBlockRootNotZero {
                    parent_beacon_block_root,
                }
                .into());
            }
        }

        if self.rules.canyon_transition {
            self.deploy_create2_deployer()?;
        }
        Ok(())
    }

    fn into_state(self) -> BundleState {
        self.block_state.into_bundle()
    }

    /// Takes a checkpoint of the refund observer before the transaction and reverts to it if the
    /// transaction fails or `f` declines it, so that a transaction that is not in the block
    /// leaves no trace in the refunds of later ones. A failed revert outranks the error of the
    /// transaction.
    fn execute_transaction_with_commit_condition(
        &mut self,
        tx: impl ExecutableTx<Self>,
        f: impl FnOnce(&TxResult<Self::EvmTypes>, TxStateChanges<'_>) -> CommitChanges,
    ) -> Result<Option<GasOutput>, BlockExecutionError> {
        self.refund_checkpoint();
        let output = match self.execute_transaction_without_commit(tx) {
            Ok(output) => output,
            Err(err) => {
                self.revert_refund_checkpoint()?;
                return Err(err);
            }
        };
        if !f(&output.result.result, output.result.pending_state.changes()).should_commit() {
            self.revert_refund_checkpoint()?;
            return Ok(None);
        }
        self.commit_transaction(output).map(Some)
    }

    /// Fails if a transaction other than a deposit with this gas limit does not fit into the gas
    /// that the block has left, which is the block gas limit less the gas that the EVM used
    /// before post-execution refunds.
    fn validate_transaction_gas_limit(
        &mut self,
        gas_limit: u64,
    ) -> Result<(), BlockExecutionError> {
        let block_available_gas = self.block_gas_limit().saturating_sub(self.evm_gas_used);
        if gas_limit > block_available_gas {
            return Err(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: gas_limit,
                block_available_gas,
            }
            .into());
        }
        Ok(())
    }

    /// Executes a transaction without a checkpoint of the refund observer, see
    /// [`OpBlockExecutor::refund_checkpoint`].
    fn execute_transaction_without_commit(
        &mut self,
        tx: impl ExecutableTx<Self>,
    ) -> Result<Self::TransactionResultWithState, BlockExecutionError> {
        let (evm_tx, tx) = tx.into_parts();
        let tx: &OpTxEnvelope = tx.borrow();
        let tx_type = tx.tx_type();
        let is_deposit = tx_type == OpTxType::Deposit;
        let is_post_exec = tx_type == OpTxType::PostExec;
        let tx_index = self.next_tx_index();

        // A post-exec transaction is not a transaction of a user.
        if self.ctx.no_user_tx_activation_block && !is_deposit && !is_post_exec {
            return Err(OpBlockExecutionError::UnexpectedNonDepositTxInForkActivationBlock.into());
        }

        // The limit bounds the gas that the EVM uses, not the gas after post-execution refunds,
        // so that refunds do not admit more computation than the block gas limit allows. A
        // deposit before Regolith always fits.
        if self.rules.regolith || !is_deposit {
            self.validate_transaction_gas_limit(tx.gas_limit())?;
        }

        if let OpTxEnvelope::PostExec(post_exec_tx) = tx {
            return self.execute_post_exec_tx(tx_index, &post_exec_tx.inner().payload);
        }

        let da_footprint = if self.rules.jovian && !is_deposit {
            self.check_da_footprint(evm_tx.inner().op_tx(), tx)?
        } else {
            0
        };

        let (result, proposal) = self.transact(&evm_tx, tx_index, is_deposit);
        let mut result = result.map_err(|err| map_transaction_error(err, tx.tx_hash()))?;

        let evm_gas_used = result.result.tx_gas_used();
        let (refund, refund_correction, refund_events) =
            self.select_refund(tx_index, tx_type, &result.result, proposal)?;
        let canonical_gas_used = evm_gas_used.saturating_sub(refund);

        let encoded = evm_tx.inner().op_tx().encoded();
        let deltas = self.settlement_deltas(tx, encoded, evm_gas_used, refund)?;
        let sender = evm_tx.signer();
        let settled_created = self.settle(&mut result.pending_state, sender, &deltas)?;
        apply_refund_to_result(&mut result.result, &deltas);
        let post_exec = (refund > 0 || !refund_events.is_empty())
            .then_some(PostExecAdjustment { refund_events, ..deltas });

        let depositor_nonce = if self.rules.regolith && is_deposit {
            Some(self.depositor_nonce(&result.pending_state, sender)?)
        } else {
            None
        };

        Ok(OpTransactionResultWithState {
            result,
            tx_type,
            evm_gas_used,
            canonical_gas_used,
            da_footprint,
            depositor_nonce,
            post_exec,
            refund_correction,
            settled_created,
        })
    }

    /// Returns the gas that the receipt accounts for as the gas of the transaction, and the gas
    /// that the EVM used before a post-execution refund as its regular gas.
    ///
    /// A post-exec transaction counts as in the block once it is committed. Committing a second
    /// one of a block that verifies a payload fails.
    fn commit_transaction(
        &mut self,
        output: Self::TransactionResultWithState,
    ) -> Result<GasOutput, BlockExecutionError> {
        let tx_index = self.next_tx_index();
        if output.tx_type == OpTxType::PostExec {
            self.post_exec.commit_post_exec_tx(tx_index).map_err(invalid_post_exec_payload)?;
        }
        let OpTransactionResultWithState {
            result: TxResultWithState { result, pending_state, .. },
            tx_type,
            evm_gas_used,
            canonical_gas_used,
            da_footprint,
            depositor_nonce,
            post_exec,
            refund_correction: _,
            settled_created,
        } = output;
        let (refund, refund_events) =
            post_exec.map_or_else(Default::default, |deltas| (deltas.refund, deltas.refund_events));

        if refund > 0 {
            if let Some(entries) = self.post_exec.produced_entries_mut() {
                entries.push(SDMGasEntry { index: tx_index, gas_refund: refund });
            }
            self.post_exec.consume_verifier_entry(tx_index);
        }
        if self.post_exec.is_producing() && tx_type != OpTxType::PostExec {
            self.refund_events_by_tx.push(refund_events);
        }

        // A deposit before Regolith reports its whole gas limit and skips the gas check, so the
        // block gas limit does not bound the sums.
        self.gas_used = self.gas_used.saturating_add(canonical_gas_used);
        self.evm_gas_used = self.evm_gas_used.saturating_add(evm_gas_used);
        self.da_footprint_used = self.da_footprint_used.saturating_add(da_footprint);

        let state_gas_used = result.state_gas_spent();
        let receipt = Receipt {
            status: Eip658Value::Eip658(result.is_success()),
            cumulative_gas_used: self.gas_used,
            logs: result.logs,
        };
        self.receipts.push(match tx_type {
            OpTxType::Legacy => OpReceipt::Legacy(receipt),
            OpTxType::Eip2930 => OpReceipt::Eip2930(receipt),
            OpTxType::Eip1559 => OpReceipt::Eip1559(receipt),
            OpTxType::Eip7702 => OpReceipt::Eip7702(receipt),
            OpTxType::PostExec => OpReceipt::PostExec(receipt),
            OpTxType::Deposit => OpReceipt::Deposit(OpDepositReceipt {
                inner: receipt,
                deposit_nonce: depositor_nonce,
                // From Canyon the receipt hash covers the deposit nonce, which this version
                // marks.
                deposit_receipt_version: self.rules.canyon.then_some(1),
            }),
        });

        self.commit_state(pending_state, &settled_created);

        // The regular gas is the gas that counts towards the block gas limit.
        Ok(GasOutput::new_with_regular(canonical_gas_used, evm_gas_used, state_gas_used))
    }

    fn receipts(&self) -> &[Self::Receipt] {
        &self.receipts
    }

    /// Fails if the block has not consumed the post-exec payload that it verifies. The block
    /// access list is `None`: no OP fork has one.
    fn finish_with_block_access_list(
        self,
    ) -> Result<(BlockExecutionOutput<Self::Receipt>, Option<Bal>), BlockExecutionError> {
        let indexes = self.post_exec.remaining_verifier_indexes();
        if !indexes.is_empty() {
            return Err(invalid_post_exec_payload(format!(
                "{} unconsumed post-exec payload entries for tx indexes {:?}",
                indexes.len(),
                indexes,
            )));
        }
        if self.post_exec.missing_post_exec_tx() {
            return Err(invalid_post_exec_payload(
                "post-exec payload present but block carries no post-exec tx",
            ));
        }

        let result = BlockExecutionResult {
            receipts: self.receipts,
            requests: Requests::default(),
            gas_used: self.gas_used,
            // From Jovian the blob gas of a block is its DA footprint.
            blob_gas_used: self.da_footprint_used,
        };
        Ok((BlockExecutionOutput::new(result, self.block_state.into_bundle()), None))
    }
}

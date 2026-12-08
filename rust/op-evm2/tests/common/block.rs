//! Runs one block on the `alloy-op-evm` block executor, the consensus reference, and on the
//! `op-evm2` block executor, and reduces both runs to a form that compares.
#![allow(dead_code, unreachable_pub)]

use crate::common::{Invalid, State, evm2_invalid, revm_invalid};
use alloy_consensus::{Header, TxReceipt, proofs::calculate_receipt_root, transaction::Recovered};
use alloy_eips::{Encodable2718, eip7685::Requests};
use alloy_evm::{
    EvmFactory, FromTxWithEncoded,
    block::{
        BlockExecutionError as OracleError, BlockExecutor as OracleExecutor,
        BlockValidationError as OracleValidation, CommitChanges as OracleCommit,
    },
};
use alloy_op_evm::{
    OpEvmFactory, OpTxError,
    block::{OpAlloyReceiptBuilder, OpBlockExecutionError as OracleOpError},
    post_exec::{
        NullRefundPolicy, PostExecExecutedTx as OracleExecutedTx,
        PostExecRefundEvent as OracleEvent, PostExecRefundInspector,
        PostExecRefundKind as OracleKind, PostExecRefundPolicyFactory,
        PostExecTxContext as OracleTxContext, RevertToCheckpointError as OracleRevertError,
    },
};
use alloy_op_hardforks::{ForkCondition, OpChainHardforks, OpHardfork, OpHardforks};
use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, U256, keccak256};
use core::any::Any;
use evm2::{
    AccountInfo as Evm2AccountInfo, Inspector,
    block::{
        AccountUpdate, BlockExecutionError as NewError, BlockExecutor as NewExecutor,
        BlockTransactionResult, BlockValidationError as NewValidation, BundleState as NewBundle,
        CommitChanges as NewCommit,
        bundle_state::{AccountInfoRevert as NewInfoRevert, RevertToSlot as NewSlotRevert},
    },
    bytecode::Bytecode as Evm2Bytecode,
    evm::{InMemoryDB, TxStateChanges},
    registry::HandlerError,
};
use op_alloy_consensus::{
    OpReceipt, OpReceiptEnvelope, OpTxEnvelope, PostExecPayload, SDMGasEntry, build_post_exec_tx,
};
use op_evm2::{
    OpBlockExecutionCtx, OpBlockExecutionError as NewOpError, OpEvmEnv, OpEvmTypes, RefundObserver,
    constants::{BASE_FEE_RECIPIENT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT},
    op_precompiles,
    post_exec::{
        PostExecExecutedTx as NewExecutedTx, PostExecRefundEvent as NewEvent,
        PostExecRefundKind as NewKind, PostExecTxContext as NewTxContext,
        RevertToCheckpointError as NewRevertError,
    },
};
use revm::{
    database::{
        CacheDB, EmptyDB, RevertToSlot as OracleSlotRevert, State as OracleDb,
        states::{bundle_state::BundleRetention, reverts::AccountInfoRevert as OracleInfoRevert},
    },
    state::{AccountInfo, Bytecode},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

pub const CHAIN_ID: u64 = 10;

/// Returns a chain on which every fork through `genesis` is active from genesis, each
/// `scheduled` fork activates at its timestamp, and every other fork never activates.
pub fn hardforks(genesis: OpHardfork, scheduled: &[(OpHardfork, u64)]) -> OpChainHardforks {
    OpChainHardforks::new(OpHardfork::VARIANTS.iter().map(|&fork| {
        let condition = if fork == OpHardfork::Bedrock {
            ForkCondition::Block(0)
        } else if fork <= genesis {
            ForkCondition::Timestamp(0)
        } else if let Some(&(_, timestamp)) = scheduled.iter().find(|(f, _)| *f == fork) {
            ForkCondition::Timestamp(timestamp)
        } else {
            ForkCondition::Never
        };
        (fork, condition)
    }))
}

/// Fixed refunds that a block producer proposes, by transaction index. `growing` adds that much
/// gas for every transaction the producer saw before in the block, which makes a producer that
/// leaks a declined or invalid candidate into later refunds visible.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Refunds {
    pub by_index: BTreeMap<u64, u64>,
    pub growing: u64,
}

impl Refunds {
    pub fn fixed(entries: &[(u64, u64)]) -> Self {
        Self { by_index: entries.iter().copied().collect(), growing: 0 }
    }
}

/// The producer state that both sides' refund sources share.
#[derive(Clone, Debug, Default)]
struct Producer {
    refunds: Refunds,
    current: Option<u64>,
    seen: u64,
    checkpoint: u64,
}

impl Producer {
    fn new(refunds: Refunds) -> Self {
        Self { refunds, ..Default::default() }
    }

    const fn begin(&mut self, tx_index: u64) {
        self.current = Some(tx_index);
    }

    /// The proposed refund of the current transaction and its single attribution event.
    fn finish(&mut self) -> (u64, Option<(u64, u64)>) {
        let index = self.current.take().expect("a transaction began");
        let refund = self.refunds.by_index.get(&index).copied().unwrap_or_default() +
            self.refunds.growing * self.seen;
        self.seen += 1;
        (refund, (refund > 0).then_some((index, refund)))
    }
}

/// The attribution event that a [`Producer`] reports for a refund.
const EVENT_ADDRESS: Address = Address::repeat_byte(0xee);

/// The refund policy of the reference.
#[derive(Clone, Debug)]
pub struct OraclePolicy(Producer);

impl PostExecRefundPolicyFactory for Refunds {
    type Policy = OraclePolicy;

    fn create(&self) -> OraclePolicy {
        OraclePolicy(Producer::new(self.clone()))
    }
}

impl PostExecRefundInspector for OraclePolicy {
    type Checkpoint = u64;

    fn begin_tx(&mut self, ctx: OracleTxContext) {
        self.0.begin(ctx.tx_index);
    }

    fn note_account_touch(&mut self, _: Address) {}

    fn finish_tx(&mut self) -> OracleExecutedTx {
        let (refund_total, event) = self.0.finish();
        OracleExecutedTx {
            refund_total,
            refund_events: event
                .map(|(index, amount)| OracleEvent {
                    claiming_tx_index: index,
                    kind: OracleKind::WarmSload,
                    amount,
                    address: EVENT_ADDRESS,
                    slot: Some(B256::with_last_byte(index as u8)),
                    first_warmed_by_tx_index: 0,
                })
                .into_iter()
                .collect(),
        }
    }

    fn inspect_step<CTX>(&mut self, _: &mut revm::interpreter::Interpreter, _: &mut CTX)
    where
        CTX: revm::context_interface::ContextTr<Journal: revm::inspector::JournalExt>,
    {
    }

    fn inspect_call<CTX>(&mut self, _: &mut CTX, _: &mut revm::interpreter::CallInputs)
    where
        CTX: revm::context_interface::ContextTr<Journal: revm::inspector::JournalExt>,
    {
    }

    fn inspect_call_end<CTX>(
        &mut self,
        _: &mut CTX,
        _: &revm::interpreter::CallInputs,
        _: &revm::interpreter::CallOutcome,
    ) where
        CTX: revm::context_interface::ContextTr<Journal: revm::inspector::JournalExt>,
    {
    }

    fn inspect_create<CTX>(&mut self, _: &mut CTX, _: &mut revm::interpreter::CreateInputs)
    where
        CTX: revm::context_interface::ContextTr<Journal: revm::inspector::JournalExt>,
    {
    }

    fn inspect_create_end<CTX>(
        &mut self,
        _: &mut CTX,
        _: &revm::interpreter::CreateInputs,
        _: &revm::interpreter::CreateOutcome,
    ) where
        CTX: revm::context_interface::ContextTr<Journal: revm::inspector::JournalExt>,
    {
    }

    fn inspect_selfdestruct(&mut self, _: Address, _: Address, _: U256) {}

    fn checkpoint(&mut self) -> u64 {
        self.0.seen
    }

    fn revert_to_checkpoint(&mut self, checkpoint: u64) -> Result<(), OracleRevertError> {
        self.0.seen = checkpoint;
        Ok(())
    }
}

/// The refund observer of `op-evm2`.
#[derive(Debug)]
pub struct Observer(Producer);

impl Inspector<OpEvmTypes> for Observer {}

impl RefundObserver for Observer {
    fn begin_tx(&mut self, ctx: NewTxContext) {
        self.0.begin(ctx.tx_index);
    }

    fn note_account_touch(&mut self, _: Address) {}

    fn finish_tx(&mut self) -> NewExecutedTx {
        let (refund_total, event) = self.0.finish();
        NewExecutedTx {
            refund_total,
            refund_events: event
                .map(|(index, amount)| NewEvent {
                    claiming_tx_index: index,
                    kind: NewKind::WarmSload,
                    amount,
                    address: EVENT_ADDRESS,
                    slot: Some(B256::with_last_byte(index as u8)),
                    first_warmed_by_tx_index: 0,
                })
                .into_iter()
                .collect(),
        }
    }

    fn checkpoint(&mut self) {
        self.0.checkpoint = self.0.seen;
    }

    fn revert_to_checkpoint(&mut self) -> Result<(), NewRevertError> {
        self.0.seen = self.0.checkpoint;
        Ok(())
    }
}

/// How the block treats post-execution refunds, for both executors.
#[derive(Clone, Debug)]
pub enum Mode {
    Disabled,
    /// A producer with the refund source `Some`, or without one.
    Produce(Option<Refunds>),
    Verify(PostExecPayload),
    Invalid(String),
}

/// A block and the state before it.
#[derive(Clone, Debug)]
pub struct BlockCase {
    pub chain: OpChainHardforks,
    pub number: u64,
    pub timestamp: u64,
    pub parent_timestamp: u64,
    pub gas_limit: u64,
    pub base_fee: u64,
    pub beneficiary: Address,
    pub parent_beacon_block_root: Option<B256>,
    pub mode: Mode,
    pub state: State,
    pub txs: Vec<Recovered<OpTxEnvelope>>,
    /// Positions whose transaction a commit condition declines.
    pub declined: BTreeSet<usize>,
    /// Positions whose transaction the executors get with an EVM input of an empty encoding,
    /// next to the signed transaction.
    pub unencoded: BTreeSet<usize>,
    /// Resumes the block at this transaction index instead of applying the pre-execution
    /// changes. `txs` then starts at that index.
    pub resume_at: Option<u64>,
    /// Whether to finish the block, or only take its state.
    pub finish: bool,
}

pub const BASE_FEE: u64 = 1_000_000;
pub const BENEFICIARY: Address = Address::repeat_byte(0xbe);
pub const PARENT_HASH: B256 = B256::repeat_byte(0x11);
pub const BEACON_ROOT: B256 = B256::repeat_byte(0x22);

impl BlockCase {
    /// Block `number` at `timestamp` on `chain`, two seconds after its parent.
    pub const fn new(chain: OpChainHardforks, number: u64, timestamp: u64) -> Self {
        Self {
            chain,
            number,
            timestamp,
            parent_timestamp: timestamp.saturating_sub(2),
            gas_limit: 30_000_000,
            base_fee: BASE_FEE,
            beneficiary: BENEFICIARY,
            parent_beacon_block_root: Some(BEACON_ROOT),
            mode: Mode::Disabled,
            state: State::new(),
            txs: Vec::new(),
            declined: BTreeSet::new(),
            unencoded: BTreeSet::new(),
            resume_at: None,
            finish: true,
        }
    }

    fn header(&self) -> Header {
        Header {
            parent_hash: PARENT_HASH,
            number: self.number,
            timestamp: self.timestamp,
            beneficiary: self.beneficiary,
            gas_limit: self.gas_limit,
            base_fee_per_gas: Some(self.base_fee),
            mix_hash: B256::repeat_byte(0x33),
            parent_beacon_block_root: self.parent_beacon_block_root,
            ..Default::default()
        }
    }

    /// The encoding of the EVM input of the transaction at `position`.
    fn evm_encoding(&self, position: usize) -> Bytes {
        if self.unencoded.contains(&position) {
            Bytes::new()
        } else {
            self.txs[position].inner().encoded_2718().into()
        }
    }

    fn no_user_tx_activation_block(&self) -> bool {
        self.chain.is_no_user_tx_activation_block(self.parent_timestamp, self.timestamp)
    }

    /// A compact description of the block for failure messages.
    pub fn describe(&self) -> String {
        let txs: Vec<String> = self
            .txs
            .iter()
            .map(|tx| {
                use alloy_consensus::Transaction;
                format!(
                    "{:?} from {} nonce {} gas {} to {:?} value {} input {}",
                    tx.inner().tx_type(),
                    tx.signer(),
                    tx.nonce(),
                    tx.gas_limit(),
                    tx.kind(),
                    tx.value(),
                    tx.input(),
                )
            })
            .collect();
        format!(
            "block {} at {} (parent at {}), {:?}, gas limit {}, base fee {}, mode {:?}, declined \
             {:?}, unencoded {:?}, resume at {:?}\ntxs:\n  {}\nstate: {:?}",
            self.number,
            self.timestamp,
            self.parent_timestamp,
            op_evm2::env::spec_by_timestamp_after_bedrock(&self.chain, self.header().timestamp),
            self.gas_limit,
            self.base_fee,
            self.mode,
            self.declined,
            self.unencoded,
            self.resume_at,
            txs.join("\n  "),
            self.state,
        )
    }
}

/// A post-exec transaction of block `number` with `entries`.
pub fn post_exec_tx(number: u64, entries: Vec<SDMGasEntry>) -> Recovered<OpTxEnvelope> {
    let tx = build_post_exec_tx(number, entries);
    let tx = OpTxEnvelope::PostExec(alloy_consensus::Sealed::new(tx));
    Recovered::new_unchecked(tx, Address::ZERO)
}

/// The post-exec payload of block `number` with `entries`.
pub fn payload(number: u64, entries: Vec<SDMGasEntry>) -> PostExecPayload {
    build_post_exec_tx(number, entries).payload
}

/// Why a block, or one of its transactions, failed, as far as both executors distinguish it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailureKind {
    InvalidTx {
        hash: B256,
        class: Invalid,
    },
    GasLimitMoreThanAvailable {
        transaction_gas_limit: u64,
        block_available_gas: u64,
    },
    BlockGasExceeded,
    MissingParentBeaconBlockRoot,
    CancunGenesisRootNotZero(B256),
    DaFootprint {
        transaction_da_footprint: u64,
        available_block_da_footprint: u64,
    },
    UnexpectedNonDeposit,
    InvalidPostExecPayload(String),
    SettlementUnderflow {
        address: Address,
        delta: U256,
    },
    /// Any other error, by its message.
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    pub invalid_payload: bool,
}

/// The balance changes of a post-execution refund.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adjustment {
    pub refund: u64,
    pub sender: U256,
    pub beneficiary: U256,
    pub base_fee: U256,
    pub operator_fee: U256,
    pub events: Vec<Event>,
}

/// A refund attribution event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub claiming_tx_index: u64,
    pub kind: String,
    pub amount: u64,
    pub address: Address,
    pub slot: Option<B256>,
    pub first_warmed_by_tx_index: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxInfo {
    pub is_deposit: bool,
    pub evm_gas_used: u64,
    pub canonical_gas_used: u64,
    pub da_footprint: u64,
    pub tx_gas_used: u64,
    /// The gas before the refund that committing the transaction reports.
    pub regular_gas_used: u64,
    pub adjustment: Option<Adjustment>,
    /// The uncommitted result of the transaction.
    pub pending: Seen,
}

/// What a commit condition saw of a transaction: its receipt gas and the balances of the
/// accounts that settle a refund, if the transaction loaded them and they exist and are not
/// empty after it. The reference shows a loaded empty account, which the block then deletes, and
/// `op-evm2` shows none. The reference marks a destroyed account as self-destructed and keeps its
/// balance, which committing it discards; `op-evm2` shows none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub tx_gas_used: u64,
    pub balances: Vec<(Address, Option<U256>)>,
}

/// The accounts that settle a refund of a transaction from `sender`.
const fn settling_accounts(sender: Address, beneficiary: Address) -> [Address; 5] {
    [sender, beneficiary, BASE_FEE_RECIPIENT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT]
}

/// What a transaction result shows of `accounts`, given the balance of each account that the
/// transaction loaded and that is not empty after it.
fn seen(
    tx_gas_used: u64,
    accounts: [Address; 5],
    balance: impl Fn(&Address) -> Option<U256>,
) -> Seen {
    Seen {
        tx_gas_used,
        balances: accounts.iter().map(|address| (*address, balance(address))).collect(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxRun {
    Executed(TxInfo),
    Declined(Seen),
    Failed(Failure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub balance: U256,
    pub nonce: u64,
    pub code_hash: B256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleAccount {
    pub original: Option<Info>,
    pub present: Option<Info>,
    pub status: String,
    /// The original and present value of each slot.
    pub storage: BTreeMap<U256, (U256, U256)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InfoRevert {
    DoNothing,
    DeleteIt,
    RevertTo(Info),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotRevert {
    Some(U256),
    Destroyed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountRevert {
    pub account: InfoRevert,
    pub storage: BTreeMap<U256, SlotRevert>,
    pub previous_status: String,
    pub wipe_storage: bool,
}

/// The state changes of a block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bundle {
    pub accounts: BTreeMap<Address, BundleAccount>,
    pub contracts: BTreeMap<B256, Bytes>,
    pub reverts: Vec<BTreeMap<Address, AccountRevert>>,
}

/// What a block produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub receipts: Vec<OpReceiptEnvelope>,
    pub receipts_root: B256,
    pub gas_used: u64,
    pub blob_gas_used: u64,
    pub requests: Requests,
    pub bundle: Bundle,
}

/// A run of a block on one executor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub pre_execution: Result<(), Failure>,
    pub txs: Vec<TxRun>,
    /// The refund entries that a producer collected.
    pub produced: Vec<SDMGasEntry>,
    pub events: Vec<Vec<Event>>,
    /// `None` if the pre-execution changes failed.
    pub output: Option<Result<Output, Failure>>,
}

impl Run {
    pub fn output(&self) -> &Output {
        match &self.output {
            Some(Ok(output)) => output,
            other => panic!("the block did not finish: {other:?}"),
        }
    }

    pub fn failures(&self) -> Vec<(usize, &Failure)> {
        self.txs
            .iter()
            .enumerate()
            .filter_map(|(index, run)| match run {
                TxRun::Failed(failure) => Some((index, failure)),
                _ => None,
            })
            .collect()
    }

    pub fn executed(&self, index: usize) -> &TxInfo {
        match &self.txs[index] {
            TxRun::Executed(info) => info,
            other => panic!("transaction {index} did not execute: {other:?}"),
        }
    }

    /// The present account of `address` after the block.
    pub fn account(&self, address: Address) -> Option<&Info> {
        self.output().bundle.accounts.get(&address)?.present.as_ref()
    }

    pub fn balance(&self, address: Address) -> U256 {
        self.account(address).map_or(U256::ZERO, |info| info.balance)
    }
}

/// What a state hook saw of an account that a transaction or a system call changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    pub address: Address,
    pub current: Option<Info>,
    /// Whether the change drops the storage that the account had.
    pub wiped: bool,
    pub storage: Vec<(U256, U256)>,
}

/// Changes the account at `address` of `state` to `info`, without the storage that it had if
/// `wiped`, and with the values of `slots`. `contracts` holds the code that the block set.
fn change_account(
    state: &mut State,
    address: Address,
    info: Option<&Info>,
    wiped: bool,
    slots: impl Iterator<Item = (U256, U256)>,
    contracts: &BTreeMap<B256, Bytes>,
) {
    let Some(info) = info else {
        state.remove(&address);
        return;
    };
    let entry = state.entry(address).or_default();
    if wiped {
        entry.storage.clear();
    }
    entry.balance = info.balance;
    entry.nonce = info.nonce;
    if info.code_hash == KECCAK256_EMPTY {
        entry.code = Bytes::new();
    } else if info.code_hash != keccak256(&entry.code) {
        entry.code = contracts[&info.code_hash].clone();
    }
    for (slot, value) in slots {
        if value.is_zero() {
            entry.storage.remove(&slot);
        } else {
            entry.storage.insert(slot, value);
        }
    }
}

/// `state` with the changes of `bundle`.
pub fn state_after(state: &State, bundle: &Bundle) -> State {
    let mut state = state.clone();
    for (address, account) in &bundle.accounts {
        let wiped = account.status.starts_with("Destroyed");
        let slots = account.storage.iter().map(|(slot, (_, value))| (*slot, *value));
        change_account(
            &mut state,
            *address,
            account.present.as_ref(),
            wiped,
            slots,
            &bundle.contracts,
        );
    }
    state
}

/// `state` with the changes of `updates`, in order. The updates name the code of an account by
/// its hash, and `contracts` holds the code that the block set.
pub fn state_after_updates(
    state: &State,
    updates: &[Update],
    contracts: &BTreeMap<B256, Bytes>,
) -> State {
    let mut state = state.clone();
    for update in updates {
        change_account(
            &mut state,
            update.address,
            update.current.as_ref(),
            update.wiped,
            update.storage.iter().copied(),
            contracts,
        );
    }
    state
}

fn event_kind(kind: impl core::fmt::Debug) -> String {
    format!("{kind:?}")
}

// ---------------------------------------------------------------------------------------------
// The reference: `alloy-op-evm` on `op-revm`.
// ---------------------------------------------------------------------------------------------

fn oracle_db(state: &State) -> OracleDb<CacheDB<EmptyDB>> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (address, account) in state {
        let code = Bytecode::new_raw(account.code.clone());
        db.insert_account_info(
            *address,
            AccountInfo {
                balance: account.balance,
                nonce: account.nonce,
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
        for (slot, value) in &account.storage {
            db.insert_account_storage(*address, *slot, *value).unwrap();
        }
    }
    OracleDb::builder().with_database(db).with_bundle_update().build()
}

fn oracle_mode(mode: &Mode) -> alloy_op_evm::PostExecMode {
    match mode {
        Mode::Disabled => alloy_op_evm::PostExecMode::Disabled,
        Mode::Produce(_) => alloy_op_evm::PostExecMode::Produce,
        Mode::Verify(payload) => alloy_op_evm::PostExecMode::Verify(payload.clone()),
        Mode::Invalid(reason) => alloy_op_evm::PostExecMode::Invalid(reason.clone()),
    }
}

fn oracle_failure(err: &OracleError) -> Failure {
    let kind = match err {
        OracleError::Validation(validation) => match validation {
            OracleValidation::InvalidTx { hash, error } => {
                let any: &dyn Any = &**error;
                let class = any.downcast_ref::<OpTxError>().map_or_else(
                    || Invalid::Other(format!("not an OP transaction error: {error}")),
                    |error| revm_invalid(error.0.clone()),
                );
                FailureKind::InvalidTx { hash: *hash, class }
            }
            OracleValidation::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit,
                block_available_gas,
            } => FailureKind::GasLimitMoreThanAvailable {
                transaction_gas_limit: *transaction_gas_limit,
                block_available_gas: *block_available_gas,
            },
            OracleValidation::BlockGasExceeded => FailureKind::BlockGasExceeded,
            OracleValidation::MissingParentBeaconBlockRoot => {
                FailureKind::MissingParentBeaconBlockRoot
            }
            OracleValidation::CancunGenesisParentBeaconBlockRootNotZero {
                parent_beacon_block_root,
            } => FailureKind::CancunGenesisRootNotZero(*parent_beacon_block_root),
            OracleValidation::Other(error) => match error.downcast_ref::<OracleOpError>() {
                Some(OracleOpError::TransactionDaFootprintAboveGasLimit {
                    transaction_da_footprint,
                    available_block_da_footprint,
                }) => FailureKind::DaFootprint {
                    transaction_da_footprint: *transaction_da_footprint,
                    available_block_da_footprint: *available_block_da_footprint,
                },
                Some(OracleOpError::UnexpectedNonDepositTxInForkActivationBlock) => {
                    FailureKind::UnexpectedNonDeposit
                }
                Some(OracleOpError::InvalidPostExecPayload(reason)) => {
                    FailureKind::InvalidPostExecPayload(reason.clone())
                }
                Some(OracleOpError::PostExecSettlementUnderflow { address, delta }) => {
                    FailureKind::SettlementUnderflow { address: *address, delta: *delta }
                }
                None => FailureKind::Other(error.to_string()),
            },
            other => FailureKind::Other(other.to_string()),
        },
        OracleError::Internal(error) => FailureKind::Other(error.to_string()),
    };
    Failure { kind, invalid_payload: alloy_op_evm::block::is_invalid_payload_error(err) }
}

fn oracle_event(event: &OracleEvent) -> Event {
    Event {
        claiming_tx_index: event.claiming_tx_index,
        kind: event_kind(event.kind),
        amount: event.amount,
        address: event.address,
        slot: event.slot,
        first_warmed_by_tx_index: event.first_warmed_by_tx_index,
    }
}

const fn oracle_info(info: &AccountInfo) -> Info {
    Info { balance: info.balance, nonce: info.nonce, code_hash: info.code_hash }
}

fn oracle_bundle(bundle: revm::database::BundleState) -> Bundle {
    let accounts = bundle
        .state
        .iter()
        .map(|(address, account)| {
            let storage = account
                .storage
                .iter()
                .map(|(slot, value)| {
                    (*slot, (value.previous_or_original_value, value.present_value))
                })
                .collect();
            let account = BundleAccount {
                original: account.original_info.as_ref().map(oracle_info),
                present: account.info.as_ref().map(oracle_info),
                status: format!("{:?}", account.status),
                storage,
            };
            (*address, account)
        })
        .collect();
    // `revm`'s bundle also lists the empty code of the accounts that a block changes, which says
    // nothing about the block.
    let contracts = bundle
        .contracts
        .iter()
        .filter(|(hash, _)| **hash != KECCAK256_EMPTY)
        .map(|(hash, code)| (*hash, code.original_bytes()))
        .collect();
    let reverts = bundle
        .reverts
        .iter()
        .map(|transition| {
            transition
                .iter()
                .map(|(address, revert)| {
                    let account = match &revert.account {
                        OracleInfoRevert::DoNothing => InfoRevert::DoNothing,
                        OracleInfoRevert::DeleteIt => InfoRevert::DeleteIt,
                        OracleInfoRevert::RevertTo(info) => InfoRevert::RevertTo(oracle_info(info)),
                    };
                    let storage = revert
                        .storage
                        .iter()
                        .map(|(slot, value)| {
                            let value = match value {
                                OracleSlotRevert::Some(value) => SlotRevert::Some(*value),
                                OracleSlotRevert::Destroyed => SlotRevert::Destroyed,
                            };
                            (*slot, value)
                        })
                        .collect();
                    let revert = AccountRevert {
                        account,
                        storage,
                        previous_status: format!("{:?}", revert.previous_status),
                        wipe_storage: revert.wipe_storage,
                    };
                    (*address, revert)
                })
                .collect()
        })
        .collect();
    Bundle { accounts, contracts, reverts }
}

fn oracle_output(
    receipts: Vec<OpReceiptEnvelope>,
    gas_used: u64,
    blob_gas_used: u64,
    requests: Requests,
    db: &mut OracleDb<CacheDB<EmptyDB>>,
) -> Output {
    db.merge_transitions(BundleRetention::Reverts);
    let bundle = oracle_bundle(db.take_bundle());
    let receipts_root = calculate_receipt_root(&receipts);
    Output { receipts, receipts_root, gas_used, blob_gas_used, requests, bundle }
}

fn oracle_seen(
    result: &revm::context::result::ResultAndState<impl core::fmt::Debug>,
    accounts: [Address; 5],
) -> Seen {
    seen(result.result.tx_gas_used(), accounts, |address| {
        let account = result.state.get(address);
        let present = account.filter(|a| !a.is_selfdestructed() && !a.info.is_empty());
        present.map(|a| a.info.balance)
    })
}

/// Runs `case` on the reference executor, whose producer takes its refunds from `factory`.
pub fn run_oracle_with<F: PostExecRefundPolicyFactory>(case: &BlockCase, factory: F) -> Run {
    let mut db = oracle_db(&case.state);
    let header = case.header();
    let env = alloy_op_evm::evm_env_for_op_block(&header, &case.chain, CHAIN_ID);
    let evm = OpEvmFactory::<alloy_op_evm::OpTx, F>::new(factory).create_evm(&mut db, env);
    let ctx = alloy_op_evm::OpBlockExecutionCtx {
        parent_hash: PARENT_HASH,
        parent_beacon_block_root: case.parent_beacon_block_root,
        extra_data: Bytes::new(),
        no_user_tx_activation_block: case.no_user_tx_activation_block(),
        post_exec_mode: oracle_mode(&case.mode),
    };
    let producing = matches!(case.mode, Mode::Produce(_));
    let mut executor = alloy_op_evm::OpBlockExecutor::new(
        evm,
        ctx,
        case.chain.clone(),
        OpAlloyReceiptBuilder::default(),
    );

    let pre_execution = match case.resume_at {
        Some(index) => executor.resume_at_tx_index(index),
        None => executor.apply_pre_execution_changes(),
    }
    .map_err(|err| oracle_failure(&err));
    if pre_execution.is_err() {
        return Run {
            pre_execution,
            txs: Vec::new(),
            produced: Vec::new(),
            events: Vec::new(),
            output: None,
        };
    }

    let mut txs = Vec::new();
    for (position, tx) in case.txs.iter().enumerate() {
        let evm_tx = || {
            let encoded = case.evm_encoding(position);
            (alloy_op_evm::OpTx::from_encoded_tx(tx.inner(), tx.signer(), encoded), tx)
        };
        if case.declined.contains(&position) {
            let mut seen = None;
            let accounts = settling_accounts(tx.signer(), case.beneficiary);
            let run = match executor.execute_transaction_with_commit_condition(evm_tx(), |result| {
                seen = Some(oracle_seen(&result.inner.result, accounts));
                OracleCommit::No
            }) {
                Ok(None) => TxRun::Declined(seen.expect("the condition ran")),
                Ok(Some(_)) => panic!("a declined transaction was committed"),
                Err(err) => TxRun::Failed(oracle_failure(&err)),
            };
            txs.push(run);
            continue;
        }
        let checkpoint = producing.then(|| executor.evm.refund_checkpoint());
        let accounts = settling_accounts(tx.signer(), case.beneficiary);
        match executor.execute_transaction_without_commit(evm_tx()) {
            Ok(result) => {
                let mut info = TxInfo {
                    is_deposit: result.is_deposit,
                    evm_gas_used: result.evm_gas_used,
                    canonical_gas_used: result.canonical_gas_used,
                    da_footprint: result.inner.blob_gas_used,
                    tx_gas_used: 0,
                    // The reference reports no regular gas: the gas that its block gas limit
                    // counts is the gas that the EVM used.
                    regular_gas_used: result.evm_gas_used,
                    adjustment: result.post_exec.as_ref().map(|adjustment| Adjustment {
                        refund: adjustment.refund,
                        sender: adjustment.sender_balance_delta,
                        beneficiary: adjustment.beneficiary_balance_delta,
                        base_fee: adjustment.base_fee_balance_delta,
                        operator_fee: adjustment.operator_fee_balance_delta,
                        events: adjustment.refund_events.iter().map(oracle_event).collect(),
                    }),
                    pending: oracle_seen(&result.inner.result, accounts),
                };
                info.tx_gas_used = executor.commit_transaction(result).tx_gas_used();
                txs.push(TxRun::Executed(info));
            }
            Err(err) => {
                if let Some(checkpoint) = checkpoint {
                    executor.evm.revert_refund_checkpoint(checkpoint).expect("the policy reverts");
                }
                txs.push(TxRun::Failed(oracle_failure(&err)));
            }
        }
    }

    let produced = executor.take_post_exec_entries();
    let events = executor.take_refund_events_by_tx();
    // The oracle lists the empty attribution of every transaction in every mode, `op-evm2` only
    // the attributions of a producer.
    let events = if producing {
        events.iter().map(|events| events.iter().map(oracle_event).collect()).collect()
    } else {
        assert!(events.iter().all(Vec::is_empty), "the oracle attributes refunds it never grants");
        Vec::new()
    };
    let output = if case.finish {
        match executor.finish() {
            Ok((evm, result)) => {
                drop(evm);
                Ok(oracle_output(
                    result.receipts,
                    result.gas_used,
                    result.blob_gas_used,
                    result.requests,
                    &mut db,
                ))
            }
            Err(err) => Err(oracle_failure(&err)),
        }
    } else {
        let receipts = executor.receipts().to_vec();
        let (gas_used, blob_gas_used) = (executor.gas_used, executor.da_footprint_used);
        drop(executor);
        Ok(oracle_output(receipts, gas_used, blob_gas_used, Requests::default(), &mut db))
    };
    Run { pre_execution, txs, produced, events, output: Some(output) }
}

/// Runs `case` on the reference executor, with the refunds of its mode.
pub fn run_oracle(case: &BlockCase) -> Run {
    if let Mode::Produce(Some(refunds)) = &case.mode {
        run_oracle_with(case, refunds.clone())
    } else {
        run_oracle_with(case, NullRefundPolicy)
    }
}

// ---------------------------------------------------------------------------------------------
// The executor under test: `op-evm2`.
// ---------------------------------------------------------------------------------------------

fn new_db(state: &State) -> InMemoryDB {
    let mut db = InMemoryDB::default();
    for (address, account) in state {
        db.insert_account_info(
            address,
            Evm2AccountInfo {
                balance: account.balance,
                nonce: account.nonce,
                code_hash: keccak256(&account.code),
                code: Some(Evm2Bytecode::new_raw(account.code.clone())),
                ..Default::default()
            },
        );
        for (slot, value) in &account.storage {
            db.insert_account_storage(address, slot, value);
        }
    }
    db
}

fn new_mode(mode: &Mode) -> op_evm2::PostExecMode {
    match mode {
        Mode::Disabled => op_evm2::PostExecMode::Disabled,
        Mode::Produce(_) => op_evm2::PostExecMode::Produce,
        Mode::Verify(payload) => op_evm2::PostExecMode::Verify(payload.clone()),
        Mode::Invalid(reason) => op_evm2::PostExecMode::Invalid(reason.clone()),
    }
}

fn new_failure(err: &NewError) -> Failure {
    let kind = match err {
        NewError::Validation(validation) => match validation {
            NewValidation::InvalidTx { hash, error } => {
                let class = error.as_any().downcast_ref::<HandlerError>().map_or_else(
                    || Invalid::Other(format!("not a handler error: {error}")),
                    evm2_invalid,
                );
                FailureKind::InvalidTx { hash: *hash, class }
            }
            NewValidation::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit,
                block_available_gas,
            } => FailureKind::GasLimitMoreThanAvailable {
                transaction_gas_limit: *transaction_gas_limit,
                block_available_gas: *block_available_gas,
            },
            NewValidation::BlockGasExceeded => FailureKind::BlockGasExceeded,
            NewValidation::MissingParentBeaconBlockRoot => {
                FailureKind::MissingParentBeaconBlockRoot
            }
            NewValidation::CancunGenesisParentBeaconBlockRootNotZero {
                parent_beacon_block_root,
            } => FailureKind::CancunGenesisRootNotZero(*parent_beacon_block_root),
            NewValidation::Other(error) => match error.downcast_ref::<NewOpError>() {
                Some(NewOpError::TransactionDaFootprintAboveGasLimit {
                    transaction_da_footprint,
                    available_block_da_footprint,
                }) => FailureKind::DaFootprint {
                    transaction_da_footprint: *transaction_da_footprint,
                    available_block_da_footprint: *available_block_da_footprint,
                },
                Some(NewOpError::UnexpectedNonDepositTxInForkActivationBlock) => {
                    FailureKind::UnexpectedNonDeposit
                }
                Some(NewOpError::InvalidPostExecPayload(reason)) => {
                    FailureKind::InvalidPostExecPayload(reason.clone())
                }
                Some(NewOpError::PostExecSettlementUnderflow { address, delta }) => {
                    FailureKind::SettlementUnderflow { address: *address, delta: *delta }
                }
                None => FailureKind::Other(error.to_string()),
            },
            other => FailureKind::Other(other.to_string()),
        },
        NewError::Internal(error) => FailureKind::Other(error.to_string()),
    };
    Failure { kind, invalid_payload: op_evm2::is_invalid_payload_error(err) }
}

fn new_event(event: &NewEvent) -> Event {
    Event {
        claiming_tx_index: event.claiming_tx_index,
        kind: event_kind(event.kind),
        amount: event.amount,
        address: event.address,
        slot: event.slot,
        first_warmed_by_tx_index: event.first_warmed_by_tx_index,
    }
}

const fn new_info(info: &Evm2AccountInfo) -> Info {
    Info { balance: info.balance, nonce: info.nonce, code_hash: info.code_hash }
}

fn new_bundle(bundle: &NewBundle) -> Bundle {
    let accounts = bundle
        .state
        .iter()
        .map(|(address, account)| {
            let storage = account
                .storage
                .iter()
                .map(|(slot, value)| {
                    (*slot, (value.previous_or_original_value, value.present_value))
                })
                .collect();
            let account = BundleAccount {
                original: account.original_info.as_ref().map(new_info),
                present: account.info.as_ref().map(new_info),
                status: format!("{:?}", account.status),
                storage,
            };
            (*address, account)
        })
        .collect();
    let contracts =
        bundle.contracts.iter().map(|(hash, code)| (*hash, code.original_bytes())).collect();
    let reverts = bundle
        .reverts
        .iter()
        .map(|transition| {
            transition
                .iter()
                .map(|(address, revert)| {
                    let account = match &revert.account {
                        NewInfoRevert::DoNothing => InfoRevert::DoNothing,
                        NewInfoRevert::DeleteIt => InfoRevert::DeleteIt,
                        NewInfoRevert::RevertTo(info) => InfoRevert::RevertTo(new_info(info)),
                    };
                    let storage = revert
                        .storage
                        .iter()
                        .map(|(slot, value)| {
                            let value = match value {
                                NewSlotRevert::Some(value) => SlotRevert::Some(*value),
                                NewSlotRevert::Destroyed => SlotRevert::Destroyed,
                            };
                            (*slot, value)
                        })
                        .collect();
                    let revert = AccountRevert {
                        account,
                        storage,
                        previous_status: format!("{:?}", revert.previous_status),
                        wipe_storage: revert.wipe_storage,
                    };
                    (*address, revert)
                })
                .collect()
        })
        .collect();
    Bundle { accounts, contracts, reverts }
}

fn new_output(
    receipts: &[OpReceipt],
    gas_used: u64,
    blob_gas_used: u64,
    requests: Requests,
    bundle: &NewBundle,
) -> Output {
    let receipts: Vec<OpReceiptEnvelope> =
        receipts.iter().map(|receipt| receipt.clone().into_with_bloom().into()).collect();
    let receipts_root = calculate_receipt_root(&receipts);
    let bundle = new_bundle(bundle);
    Output { receipts, receipts_root, gas_used, blob_gas_used, requests, bundle }
}

fn new_seen(tx_gas_used: u64, state: TxStateChanges<'_>, accounts: [Address; 5]) -> Seen {
    seen(tx_gas_used, accounts, |address| {
        state.account_info(address).filter(|a| !a.is_empty()).map(|a| a.balance)
    })
}

/// The `op-evm2` executor of the block of `case`, whose producer has a refund observer with the
/// refunds of its mode, if any.
pub fn new_executor(case: &BlockCase) -> op_evm2::OpBlockExecutor<'static> {
    let header = case.header();
    let env = OpEvmEnv::for_block(&header, &case.chain, CHAIN_ID);
    let evm = env.into_evm(new_db(&case.state), op_precompiles);
    let ctx = OpBlockExecutionCtx {
        parent_hash: PARENT_HASH,
        no_user_tx_activation_block: case.no_user_tx_activation_block(),
        parent_beacon_block_root: case.parent_beacon_block_root,
        extra_data: Bytes::new(),
        post_exec_mode: new_mode(&case.mode),
    };
    let mut executor = op_evm2::OpBlockExecutor::new(evm, ctx, case.chain.clone());
    if let Mode::Produce(Some(refunds)) = &case.mode {
        executor.set_refund_observer(Box::new(Observer(Producer::new(refunds.clone())))).unwrap();
    }
    executor
}

/// Runs `case` on the `op-evm2` executor.
pub fn run_new(case: &BlockCase) -> Run {
    run_new_on(case, new_executor(case))
}

fn new_update(update: &AccountUpdate) -> Update {
    Update {
        address: update.address,
        current: update.current.as_ref().map(new_info),
        wiped: update.wiped,
        storage: update.storage.iter().map(|(slot, value)| (*slot, value.present_value)).collect(),
    }
}

/// Runs `case` on the `op-evm2` executor with a state hook, and returns the run and what the
/// hook saw, in order.
pub fn run_new_hooked(case: &BlockCase) -> (Run, Vec<Update>) {
    let updates = Arc::new(Mutex::new(Vec::new()));
    let sink = updates.clone();
    let mut executor = new_executor(case);
    let hooked = executor.set_state_hook(move |update| {
        sink.lock().unwrap().extend(update.accounts.iter().map(new_update));
    });
    assert!(hooked, "the executor takes a state hook");
    let run = run_new_on(case, executor);
    let updates = std::mem::take(&mut *updates.lock().unwrap());
    (run, updates)
}

fn run_new_on(case: &BlockCase, mut executor: op_evm2::OpBlockExecutor<'static>) -> Run {
    let pre_execution = match case.resume_at {
        Some(index) => executor.resume_at_tx_index(index),
        None => executor.apply_pre_execution_changes(),
    }
    .map_err(|err| new_failure(&err));
    if pre_execution.is_err() {
        return Run {
            pre_execution,
            txs: Vec::new(),
            produced: Vec::new(),
            events: Vec::new(),
            output: None,
        };
    }

    let mut txs = Vec::new();
    for (position, tx) in case.txs.iter().enumerate() {
        let evm_tx = || {
            let evm_tx =
                op_evm2::OpTx::from_encoded(tx.inner().clone(), case.evm_encoding(position));
            (Recovered::new_unchecked(evm_tx, tx.signer()), tx.inner())
        };
        if case.declined.contains(&position) {
            let mut seen = None;
            let accounts = settling_accounts(tx.signer(), case.beneficiary);
            let run = match executor.execute_transaction_with_commit_condition(
                evm_tx(),
                |result, state| {
                    seen = Some(new_seen(result.tx_gas_used(), state, accounts));
                    NewCommit::No
                },
            ) {
                Ok(None) => TxRun::Declined(seen.expect("the condition ran")),
                Ok(Some(_)) => panic!("a declined transaction was committed"),
                Err(err) => TxRun::Failed(new_failure(&err)),
            };
            txs.push(run);
            continue;
        }
        executor.refund_checkpoint();
        let accounts = settling_accounts(tx.signer(), case.beneficiary);
        let result = match executor.execute_transaction_without_commit(evm_tx()) {
            Ok(result) => result,
            Err(err) => {
                executor.revert_refund_checkpoint().expect("the observer reverts");
                txs.push(TxRun::Failed(new_failure(&err)));
                continue;
            }
        };
        let mut info = TxInfo {
            is_deposit: result.is_deposit(),
            evm_gas_used: result.evm_gas_used(),
            canonical_gas_used: result.canonical_gas_used(),
            da_footprint: result.da_footprint(),
            tx_gas_used: 0,
            regular_gas_used: 0,
            adjustment: result.post_exec().map(|adjustment| Adjustment {
                refund: adjustment.refund,
                sender: adjustment.sender_balance_delta,
                beneficiary: adjustment.beneficiary_balance_delta,
                base_fee: adjustment.base_fee_balance_delta,
                operator_fee: adjustment.operator_fee_balance_delta,
                events: adjustment.refund_events.iter().map(new_event).collect(),
            }),
            pending: {
                let pending = &result.result().result;
                let state = result.result().pending_state.changes();
                new_seen(pending.tx_gas_used(), state, accounts)
            },
        };
        match executor.commit_transaction(result) {
            Ok(gas) => {
                info.tx_gas_used = gas.tx_gas_used();
                info.regular_gas_used = gas.regular_gas_used();
                txs.push(TxRun::Executed(info));
            }
            Err(err) => txs.push(TxRun::Failed(new_failure(&err))),
        }
    }

    let produced = executor.take_post_exec_entries();
    let events = executor
        .take_refund_events_by_tx()
        .iter()
        .map(|events| events.iter().map(new_event).collect())
        .collect();
    let output = if case.finish {
        executor
            .finish()
            .map(|output| {
                let result = output.result;
                new_output(
                    &result.receipts,
                    result.gas_used,
                    result.blob_gas_used,
                    result.requests,
                    &output.state,
                )
            })
            .map_err(|err| new_failure(&err))
    } else {
        let receipts = executor.receipts().to_vec();
        let (gas_used, blob_gas_used) = (executor.gas_used(), executor.da_footprint_used());
        let bundle = executor.into_state();
        Ok(new_output(&receipts, gas_used, blob_gas_used, Requests::default(), &bundle))
    };
    Run { pre_execution, txs, produced, events, output: Some(output) }
}

// ---------------------------------------------------------------------------------------------
// Comparison.
// ---------------------------------------------------------------------------------------------

fn diff_bundle(new: &Bundle, oracle: &Bundle, out: &mut Vec<String>) {
    let addresses: BTreeSet<&Address> = new.accounts.keys().chain(oracle.accounts.keys()).collect();
    for address in addresses {
        let (n, o) = (new.accounts.get(address), oracle.accounts.get(address));
        if n != o {
            out.push(format!("bundle account {address}:\n    new    {n:?}\n    oracle {o:?}"));
        }
    }
    for (hash, code) in &oracle.contracts {
        let n = new.contracts.get(hash);
        if n != Some(code) {
            out.push(format!("bundle contract {hash}:\n    new    {n:?}\n    oracle {code:?}"));
        }
    }
    for (side, bundle) in [("new", new), ("oracle", oracle)] {
        for (hash, code) in &bundle.contracts {
            if keccak256(code) != *hash {
                out.push(format!("bundle contract {hash} of {side}: not the hash of {code}"));
            }
        }
    }
    let final_code: BTreeSet<B256> = new
        .accounts
        .values()
        .filter_map(|account| account.present.as_ref().map(|info| info.code_hash))
        .collect();
    for hash in new.contracts.keys() {
        if !oracle.contracts.contains_key(hash) && final_code.contains(hash) {
            out.push(format!("bundle contract {hash}: only in new, as an account's final code"));
        }
    }
    if new.reverts.len() != oracle.reverts.len() {
        out.push(format!(
            "bundle revert transitions: new {} oracle {}",
            new.reverts.len(),
            oracle.reverts.len()
        ));
    }
    for (index, (n, o)) in new.reverts.iter().zip(&oracle.reverts).enumerate() {
        let addresses: BTreeSet<&Address> = n.keys().chain(o.keys()).collect();
        for address in addresses {
            let (n, o) = (n.get(address), o.get(address));
            if n != o {
                out.push(format!(
                    "bundle revert {index} of {address}:\n    new    {n:?}\n    oracle {o:?}"
                ));
            }
        }
    }
}

/// Lists what differs between the run of `op-evm2` and the run of the reference.
///
/// Every contract of the reference's bundle must be in the bundle of `op-evm2`. A contract only
/// in the bundle of `op-evm2` is accepted if no account of that bundle ends with its code hash:
/// the reference lists only the final code of each account, and `op-evm2` also the code that a
/// later transaction of the block replaced or destroyed. Every contract of either bundle must be
/// the code of its hash.
pub fn diff(new: &Run, oracle: &Run) -> Vec<String> {
    let mut out = Vec::new();
    if new.pre_execution != oracle.pre_execution {
        out.push(format!(
            "pre-execution:\n    new    {:?}\n    oracle {:?}",
            new.pre_execution, oracle.pre_execution
        ));
    }
    if new.txs.len() != oracle.txs.len() {
        out.push(format!("transactions: new {} oracle {}", new.txs.len(), oracle.txs.len()));
    }
    for (index, (n, o)) in new.txs.iter().zip(&oracle.txs).enumerate() {
        if n != o {
            out.push(format!("transaction {index}:\n    new    {n:?}\n    oracle {o:?}"));
        }
    }
    if new.produced != oracle.produced {
        out.push(format!(
            "produced entries:\n    new    {:?}\n    oracle {:?}",
            new.produced, oracle.produced
        ));
    }
    if new.events != oracle.events {
        out.push(format!(
            "refund events:\n    new    {:?}\n    oracle {:?}",
            new.events, oracle.events
        ));
    }
    match (&new.output, &oracle.output) {
        (Some(Ok(n)), Some(Ok(o))) => {
            if n.receipts.len() != o.receipts.len() {
                out.push(format!("receipts: new {} oracle {}", n.receipts.len(), o.receipts.len()));
            }
            for (index, (nr, or)) in n.receipts.iter().zip(&o.receipts).enumerate() {
                if nr != or {
                    out.push(format!("receipt {index}:\n    new    {nr:?}\n    oracle {or:?}"));
                }
                if nr.bloom() != or.bloom() {
                    out.push(format!("receipt {index} bloom"));
                }
            }
            if n.receipts_root != o.receipts_root {
                out.push(format!(
                    "receipts root: new {} oracle {}",
                    n.receipts_root, o.receipts_root
                ));
            }
            for (name, nv, ov) in [
                ("gas used", n.gas_used, o.gas_used),
                ("blob gas used", n.blob_gas_used, o.blob_gas_used),
            ] {
                if nv != ov {
                    out.push(format!("{name}: new {nv} oracle {ov}"));
                }
            }
            if n.requests != o.requests {
                out.push(format!(
                    "requests:\n    new    {:?}\n    oracle {:?}",
                    n.requests, o.requests
                ));
            }
            diff_bundle(&n.bundle, &o.bundle, &mut out);
        }
        (n, o) if n != o => {
            out.push(format!("output:\n    new    {n:?}\n    oracle {o:?}"));
        }
        _ => {}
    }
    out
}

/// Runs `case` on `op-evm2` with a state hook and lists what differs from `new`, its run without
/// one: the run itself, and the accounts that the updates of the hook leave in another state than
/// the bundle does. The reference reports its state changes in another form, so the updates
/// compare with it through the bundle.
fn diff_updates(case: &BlockCase, new: &Run) -> Vec<String> {
    let (hooked, updates) = run_new_hooked(case);
    let mut out = Vec::new();
    if hooked != *new {
        out.push(format!("run with a state hook:\n    hooked {hooked:?}\n    plain  {new:?}"));
    }
    let Some(Ok(output)) = &new.output else { return out };
    let by_bundle = state_after(&case.state, &output.bundle);
    let by_updates = state_after_updates(&case.state, &updates, &output.bundle.contracts);
    let addresses: BTreeSet<&Address> = by_bundle.keys().chain(by_updates.keys()).collect();
    for address in addresses {
        let (b, u) = (by_bundle.get(address), by_updates.get(address));
        if b != u {
            out.push(format!("state of {address}:\n    updates {u:?}\n    bundle  {b:?}"));
        }
    }
    out
}

/// The reason that a verifier fails a block without its post-exec transaction for.
pub const MISSING_POST_EXEC_TX: &str =
    "post-exec payload present but block carries no post-exec tx";

/// Makes the run of the reference on `case` that of a reference that counts a post-exec
/// transaction as in the block only once it is committed, as `op-evm2` does.
///
/// The reference marks the post-exec transaction of the payload that it verifies when it
/// executes it. After a post-exec transaction that a commit condition declined, and none
/// committed, it finishes the block, which then lacks its post-exec transaction.
pub fn count_only_committed_post_exec_txs(case: &BlockCase, oracle: &mut Run) {
    let post_exec_runs = || {
        case.txs
            .iter()
            .zip(&oracle.txs)
            .filter(|(tx, _)| tx.inner().is_post_exec())
            .map(|(_, run)| run)
    };
    let declined = post_exec_runs().any(|run| matches!(run, TxRun::Declined(_)));
    let committed = post_exec_runs().any(|run| matches!(run, TxRun::Executed(_)));
    if matches!(case.mode, Mode::Verify(_)) &&
        case.finish &&
        declined &&
        !committed &&
        matches!(oracle.output, Some(Ok(_)))
    {
        oracle.output = Some(Err(Failure {
            kind: FailureKind::InvalidPostExecPayload(MISSING_POST_EXEC_TX.into()),
            invalid_payload: true,
        }));
    }
}

/// Runs `case` on both executors and returns the runs, or what differs between them. If they
/// agree, the state updates of `op-evm2` must agree with them too. The run of the reference
/// counts only committed post-exec transactions, see [`count_only_committed_post_exec_txs`].
pub fn compare(case: &BlockCase) -> Result<(Run, Run), String> {
    let (new, mut oracle) = (run_new(case), run_oracle(case));
    count_only_committed_post_exec_txs(case, &mut oracle);
    let mut differences = diff(&new, &oracle);
    if differences.is_empty() {
        differences = diff_updates(case, &new);
    }
    if differences.is_empty() {
        Ok((new, oracle))
    } else {
        Err(format!("the executors differ:\n{}\non {}", differences.join("\n"), case.describe()))
    }
}

/// Runs `case` on both executors, asserts that they agree, and returns the run.
#[track_caller]
pub fn assert_block_parity(case: &BlockCase) -> Run {
    match compare(case) {
        Ok((new, _)) => new,
        Err(message) => panic!("{message}"),
    }
}

//! Tests of the block executor.
use super::*;
use crate::{
    OpEvmEnv,
    constants::{
        BASE_FEE_SCALAR_OFFSET, DA_FOOTPRINT_GAS_SCALAR_SLOT, ECOTONE_L1_BLOB_BASE_FEE_SLOT,
        ECOTONE_L1_FEE_SCALARS_SLOT, L1_BASE_FEE_SLOT, OPERATOR_FEE_SCALARS_SLOT,
    },
    op_precompiles,
    post_exec::RevertToCheckpointError,
    test_utils::hardforks,
    transaction::estimate_tx_compressed_size,
};
use alloc::{collections::BTreeSet, rc::Rc, vec};
use alloy_consensus::{Header, Sealed, SignableTransaction, Signed, TxEip1559, TxLegacy};
use alloy_eips::{Encodable2718, eip7825::MAX_TX_GAS_LIMIT_OSAKA};
use alloy_op_hardforks::{OpChainHardforks, OpHardfork};
use alloy_primitives::{Signature, TxKind, U256, address, b256};
use core::cell::{Ref, RefCell};
use evm2::{
    Inspector,
    block::{BlockTransactionResult, bundle_state::AccountStatus},
    evm::{AccountInfo, InMemoryDB},
    interpreter::{Interpreter, Message, MessageResult},
    registry::HandlerError,
};
use op_alloy_consensus::{TxDeposit, build_post_exec_tx};
use rstest::rstest;

mod gas;
mod observer;
mod post_exec;
mod settlement;

const SENDER: Address = address!("0x00000000000000000000000000000000000000a1");

const DEPOSITOR: Address = address!("0x00000000000000000000000000000000000000d1");

const BENEFICIARY: Address = address!("0x00000000000000000000000000000000000000b1");

const CONTRACT: Address = address!("0x00000000000000000000000000000000000000c1");

const PARENT_HASH: B256 =
    b256!("0x1111111111111111111111111111111111111111111111111111111111111111");

const BEACON_ROOT: B256 =
    b256!("0x2222222222222222222222222222222222222222222222222222222222222222");

const CHAIN_ID: u64 = 10;

const BLOCK_NUMBER: u64 = 7;

const BLOCK_GAS_LIMIT: u64 = 30_000_000;

const BASE_FEE: u64 = 1_000;

const TIP: u64 = 100;

const TX_GAS_LIMIT: u64 = 100_000;

/// Reads storage slot 0 and stops.
const SLOAD_CODE: [u8; 4] = [0x60, 0x00, 0x54, 0x00];

/// Stores the first word of the calldata in storage slot 0.
const STORE_CALLDATA_CODE: [u8; 7] = [0x60, 0x00, 0x35, 0x60, 0x00, 0x55, 0x00];

const JOVIAN_TIMESTAMP: u64 = 1_746_806_402;

const KARST_TIMESTAMP: u64 = JOVIAN_TIMESTAMP + 1_000;

const DEFAULT_DA_FOOTPRINT_GAS_SCALAR: u16 = 7;

const DEFAULT_GAS_LIMIT: u64 = 100_000;

/// The sender of the transactions, unless a test names another.
const USER: Address = Address::ZERO;

const TARGET: Address = Address::repeat_byte(0x11);

/// Executes CREATE, CALL and SELFDESTRUCT.
const OBSERVER_TEST_CONTRACT: Address = Address::with_last_byte(0x42);

const OBSERVER_TEST_CODE: &[u8] = &[
    0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0xf0, 0x50, // CREATE; POP
    0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, // CALL output and input
    0x60, 0x00, 0x60, 0x00, 0x5a, 0xf1, 0x50, // value, target, GAS, CALL, POP
    0x60, 0x00, 0xff, // SELFDESTRUCT to the zero address
];

const CALLDATA_FLOOR_TEST_CONTRACT: Address = Address::with_last_byte(0x43);

fn account(balance: u64, code: &'static [u8]) -> AccountInfo {
    AccountInfo::default()
        .with_balance(U256::from(balance))
        .with_code(Bytecode::new_raw(Bytes::from_static(code)))
}

/// The state before the block: a funded sender and a contract.
fn db() -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(&SENDER, account(1_000_000_000_000, &[]));
    db.insert_account_info(&CONTRACT, account(0, &SLOAD_CODE));
    db
}

/// The L1 base fee 1, blob base fee 2, base fee scalar 3, blob base fee scalar 4, operator
/// fee scalar 5 and constant 6, the DA footprint gas scalar, and a funded [`USER`].
fn jovian_db(da_footprint_gas_scalar: u16) -> InMemoryDB {
    let l1_fee_scalars =
        U256::from_limbs([0, (3u64 << (64 - BASE_FEE_SCALAR_OFFSET * 2)) | 4, 0, 0]);
    let mut operator_fee_and_da_footprint = [0u8; 32];
    operator_fee_and_da_footprint[31] = 6;
    operator_fee_and_da_footprint[23] = 5;
    operator_fee_and_da_footprint[18..20].copy_from_slice(&da_footprint_gas_scalar.to_be_bytes());

    let mut db = InMemoryDB::default();
    db.insert_account_info(&L1_BLOCK_CONTRACT, AccountInfo::default());
    for (slot, value) in [
        (L1_BASE_FEE_SLOT, U256::from(1)),
        (ECOTONE_L1_FEE_SCALARS_SLOT, l1_fee_scalars),
        (ECOTONE_L1_BLOB_BASE_FEE_SLOT, U256::from(2)),
        (OPERATOR_FEE_SCALARS_SLOT, U256::from_be_bytes(operator_fee_and_da_footprint)),
    ] {
        db.insert_account_storage(&L1_BLOCK_CONTRACT, &slot, &value);
    }
    db.insert_account_info(&USER, AccountInfo::default().with_balance(U256::from(400_000_000)));
    db
}

fn with_code(code: impl Into<Bytes>) -> AccountInfo {
    AccountInfo::default().with_code(Bytecode::new_raw(code.into()))
}

fn observer_db() -> InMemoryDB {
    let mut db = jovian_db(0);
    db.insert_account_info(&OBSERVER_TEST_CONTRACT, with_code(OBSERVER_TEST_CODE));
    db
}

/// A contract that earns an EVM storage refund and executes enough to stay above the
/// EIP-7623 floor of [`calldata_floor_tx`].
fn calldata_floor_db() -> InMemoryDB {
    let mut code = Vec::new();
    for _ in 0..100 {
        // PUSH0; SLOAD; POP
        code.extend_from_slice(&[0x5f, 0x54, 0x50]);
    }
    // Clears the nonzero slot zero and stops.
    code.extend_from_slice(&[0x5f, 0x5f, 0x55, 0x00]);
    let mut db = jovian_db(0);
    db.insert_account_info(&CALLDATA_FLOOR_TEST_CONTRACT, with_code(code));
    db.insert_account_storage(&CALLDATA_FLOOR_TEST_CONTRACT, &U256::ZERO, &U256::from(1));
    db
}

/// Every fork through Isthmus from genesis and Jovian at `jovian_timestamp`.
fn jovian_hardforks(jovian_timestamp: u64) -> OpChainHardforks {
    hardforks(OpHardfork::Isthmus, &[(OpHardfork::Jovian, jovian_timestamp)])
}

/// Every fork from Jovian on at its own timestamp, Karst at [`KARST_TIMESTAMP`].
fn activation_hardforks() -> (OpChainHardforks, Vec<(OpHardfork, u64)>) {
    let schedule: Vec<_> = OpHardfork::Jovian
        .forks_from()
        .enumerate()
        .map(|(i, fork)| (fork, JOVIAN_TIMESTAMP + i as u64 * 1_000))
        .collect();
    (hardforks(OpHardfork::Isthmus, &schedule), schedule)
}

/// Every fork from Jovian through Lagoon at [`JOVIAN_TIMESTAMP`].
fn lagoon_hardforks() -> OpChainHardforks {
    let schedule: Vec<_> = OpHardfork::Jovian
        .forks_from()
        .take_while(|fork| *fork <= OpHardfork::Lagoon)
        .map(|fork| (fork, JOVIAN_TIMESTAMP))
        .collect();
    hardforks(OpHardfork::Isthmus, &schedule)
}

/// A block, whose EVM and executor take the forks that `chain_spec` activates at `timestamp`.
struct Block {
    chain_spec: OpChainHardforks,
    number: u64,
    timestamp: u64,
    /// Tells whether the block is the first of a fork, which takes no transaction of a user.
    /// Unknown, the block is not checked to be one.
    parent_timestamp: Option<u64>,
    gas_limit: u64,
    base_fee: u64,
    beneficiary: Address,
    parent_beacon_block_root: Option<B256>,
    post_exec_mode: PostExecMode,
}

impl Block {
    /// Block [`BLOCK_NUMBER`] of a chain with every fork through `fork` from genesis, with
    /// [`BASE_FEE`], [`BENEFICIARY`], [`BLOCK_GAS_LIMIT`], [`PARENT_HASH`] and
    /// [`BEACON_ROOT`].
    fn at(fork: OpHardfork, post_exec_mode: PostExecMode) -> Self {
        Self {
            chain_spec: hardforks(fork, &[]),
            number: BLOCK_NUMBER,
            timestamp: 1_000,
            parent_timestamp: None,
            gas_limit: BLOCK_GAS_LIMIT,
            base_fee: BASE_FEE,
            beneficiary: BENEFICIARY,
            parent_beacon_block_root: Some(BEACON_ROOT),
            post_exec_mode,
        }
    }

    /// The genesis block at the activation of Jovian, with neither a base fee nor a
    /// beneficiary.
    fn jovian(gas_limit: u64) -> Self {
        Self {
            chain_spec: jovian_hardforks(JOVIAN_TIMESTAMP),
            number: 0,
            timestamp: JOVIAN_TIMESTAMP,
            parent_timestamp: None,
            gas_limit,
            base_fee: 0,
            beneficiary: Address::ZERO,
            parent_beacon_block_root: None,
            post_exec_mode: PostExecMode::Disabled,
        }
    }

    /// A block that verifies a post-exec payload with `entries`.
    fn verifier(gas_limit: u64, entries: Vec<SDMGasEntry>) -> Self {
        Self { post_exec_mode: verify_at_genesis(entries), ..Self::jovian(gas_limit) }
    }

    /// A block that a producer builds, with the rules of Isthmus.
    fn producer() -> Self {
        Self {
            chain_spec: hardforks(OpHardfork::Isthmus, &[]),
            post_exec_mode: PostExecMode::Produce,
            ..Self::jovian(500_000)
        }
    }

    fn env(&self) -> OpEvmEnv {
        let header = Header {
            number: self.number,
            timestamp: self.timestamp,
            beneficiary: self.beneficiary,
            gas_limit: self.gas_limit,
            base_fee_per_gas: Some(self.base_fee),
            ..Default::default()
        };
        OpEvmEnv::for_block(&header, &self.chain_spec, CHAIN_ID)
    }

    fn executor(&self, db: InMemoryDB) -> OpBlockExecutor<'static> {
        let env = self.env();
        let no_user_tx_activation_block = self.parent_timestamp.is_some_and(|parent| {
            self.chain_spec.is_no_user_tx_activation_block(parent, self.timestamp)
        });
        let ctx = OpBlockExecutionCtx {
            parent_hash: PARENT_HASH,
            parent_beacon_block_root: self.parent_beacon_block_root,
            no_user_tx_activation_block,
            post_exec_mode: self.post_exec_mode.clone(),
            ..Default::default()
        };
        OpBlockExecutor::new(env.into_evm(db, op_precompiles), ctx, &self.chain_spec)
    }
}

/// An executor of [`Block::at`] on [`db`].
fn executor(fork: OpHardfork, post_exec_mode: PostExecMode) -> OpBlockExecutor<'static> {
    Block::at(fork, post_exec_mode).executor(db())
}

/// A call of the contract by the sender.
fn call(nonce: u64) -> Recovered<OpTxEnvelope> {
    call_with_gas_limit(nonce, TX_GAS_LIMIT)
}

fn call_with_gas_limit(nonce: u64, gas_limit: u64) -> Recovered<OpTxEnvelope> {
    let tx = TxEip1559 {
        chain_id: CHAIN_ID,
        nonce,
        gas_limit,
        max_fee_per_gas: u128::from(BASE_FEE + TIP),
        max_priority_fee_per_gas: u128::from(TIP),
        to: TxKind::Call(CONTRACT),
        ..Default::default()
    };
    let hash = B256::with_last_byte(nonce as u8 + 1);
    let signed = Signed::new_unchecked(tx, Signature::test_signature(), hash);
    Recovered::new_unchecked(OpTxEnvelope::Eip1559(signed), SENDER)
}

/// A deposit that calls the contract.
fn deposit() -> Recovered<OpTxEnvelope> {
    deposit_with_gas_limit(TX_GAS_LIMIT)
}

fn deposit_with_gas_limit(gas_limit: u64) -> Recovered<OpTxEnvelope> {
    let tx = TxDeposit {
        from: DEPOSITOR,
        to: TxKind::Call(CONTRACT),
        mint: U256::from(5),
        gas_limit,
        ..Default::default()
    };
    Recovered::new_unchecked(OpTxEnvelope::Deposit(Sealed::new(tx)), DEPOSITOR)
}

fn post_exec(entries: Vec<SDMGasEntry>) -> Recovered<OpTxEnvelope> {
    let tx = build_post_exec_tx(BLOCK_NUMBER, entries);
    Recovered::new_unchecked(OpTxEnvelope::PostExec(Sealed::new(tx)), Address::ZERO)
}

fn verify(entries: Vec<SDMGasEntry>) -> PostExecMode {
    PostExecMode::Verify(build_post_exec_tx(BLOCK_NUMBER, entries).payload)
}

fn verify_at_genesis(entries: Vec<SDMGasEntry>) -> PostExecMode {
    PostExecMode::Verify(build_post_exec_tx(0, entries).payload)
}

fn post_exec_at_genesis(entries: Vec<SDMGasEntry>) -> Recovered<OpTxEnvelope> {
    let tx = build_post_exec_tx(0, entries);
    Recovered::new_unchecked(OpTxEnvelope::PostExec(Sealed::new(tx)), Address::ZERO)
}

fn entry(index: u64, gas_refund: u64) -> SDMGasEntry {
    SDMGasEntry { index, gas_refund }
}

/// A legacy transaction with a zero signature, recovered to `sender`.
fn legacy_from(sender: Address, tx: TxLegacy) -> Recovered<OpTxEnvelope> {
    let signature = Signature::new(U256::ZERO, U256::ZERO, false);
    Recovered::new_unchecked(OpTxEnvelope::Legacy(tx.into_signed(signature)), sender)
}

fn legacy(tx: TxLegacy) -> Recovered<OpTxEnvelope> {
    legacy_from(USER, tx)
}

fn legacy_call(
    nonce: u64,
    to: Address,
    gas_limit: u64,
    gas_price: u128,
) -> Recovered<OpTxEnvelope> {
    legacy(TxLegacy { nonce, gas_limit, gas_price, to: TxKind::Call(to), ..Default::default() })
}

fn observer_test_tx() -> Recovered<OpTxEnvelope> {
    legacy_call(0, OBSERVER_TEST_CONTRACT, 200_000, 0)
}

/// Executes [`CALLDATA_FLOOR_TEST_CONTRACT`] with enough nonzero calldata for an EIP-7623
/// floor that matters.
fn calldata_floor_tx() -> Recovered<OpTxEnvelope> {
    legacy(TxLegacy {
        to: TxKind::Call(CALLDATA_FLOOR_TEST_CONTRACT),
        gas_limit: 200_000,
        input: vec![0xff; 128].into(),
        ..Default::default()
    })
}

/// A deposit like the L1 attributes deposit of a block, from a depositor other than [`USER`].
fn l1_attributes_like_deposit() -> Recovered<OpTxEnvelope> {
    let deposit = TxDeposit {
        from: Address::with_last_byte(1),
        to: TxKind::Call(L1_BLOCK_CONTRACT),
        gas_limit: 50_000,
        ..Default::default()
    };
    Recovered::new_unchecked(
        OpTxEnvelope::Deposit(Sealed::new_unchecked(deposit, B256::ZERO)),
        Address::with_last_byte(1),
    )
}

/// Runs the block of `txs` and returns its output.
fn run(
    mut executor: OpBlockExecutor<'static>,
    txs: &[Recovered<OpTxEnvelope>],
) -> Result<BlockExecutionOutput<OpReceipt>, BlockExecutionError> {
    executor.apply_pre_execution_changes()?;
    for tx in txs {
        executor.execute_transaction(tx)?;
    }
    executor.finish()
}

/// Returns the state before the block with the changes of `bundle`.
fn db_after(bundle: &BundleState) -> InMemoryDB {
    let mut db = db();
    for (address, account) in &bundle.state {
        db.insert_account_info(address, account.info.clone().expect("the account exists"));
        for (slot, value) in &account.storage {
            db.insert_account_storage(address, slot, &value.present_value);
        }
    }
    db
}

fn balance(output: &BlockExecutionOutput<OpReceipt>, address: Address) -> U256 {
    output.state.state[&address].info.as_ref().expect("the account exists").balance
}

/// The balance of `address` after the block of `output`. The accounts that the block does
/// not change hold nothing in these tests.
fn balance_after(output: &BlockExecutionOutput<OpReceipt>, address: Address) -> U256 {
    output
        .state
        .state
        .get(&address)
        .and_then(|account| account.info.as_ref())
        .map_or(U256::ZERO, |info| info.balance)
}

fn op_error(err: &BlockExecutionError) -> &OpBlockExecutionError {
    let Some(BlockValidationError::Other(err)) = err.as_validation() else {
        panic!("not an OP block error: {err}")
    };
    err.downcast_ref().expect("an OP block error")
}

fn invalid_payload_reason(err: &BlockExecutionError) -> &str {
    let OpBlockExecutionError::InvalidPostExecPayload(reason) = op_error(err) else {
        panic!("not an invalid post-exec payload: {err}")
    };
    reason
}

fn handler_error(err: &BlockExecutionError) -> &HandlerError {
    let Some(BlockValidationError::InvalidTx { error, .. }) = err.as_validation() else {
        panic!("not an invalid transaction: {err}")
    };
    error.as_any().downcast_ref().expect("a handler error")
}

fn assert_gas_limit_exceeded(err: &BlockExecutionError, tx_gas_limit: u64, available: u64) {
    assert!(
        matches!(
            err.as_validation(),
            Some(&BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit,
                block_available_gas,
            }) if transaction_gas_limit == tx_gas_limit && block_available_gas == available
        ),
        "{err}"
    );
}

/// Loads the L1 fee parameters of the block from state, as the EVM does before it executes
/// the first transaction other than a deposit.
fn load_l1_block_info(executor: &mut OpBlockExecutor<'_>) {
    let block = executor.evm().block().number;
    let state = executor.evm_mut().state_mut();
    let info = L1BlockInfo::try_fetch(
        |slot| state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &slot),
        block,
        OpSpecId::JOVIAN,
    )
    .unwrap();
    executor.evm_mut().ext_mut().l1_block_info = info;
}

/// An inspector of a caller that counts the instructions it sees.
#[derive(Debug, Default)]
struct Tracer {
    steps: usize,
}

impl Inspector<OpEvmTypes> for Tracer {
    fn step(&mut self, _: &mut Interpreter<'_, '_, OpEvmTypes>) {
        self.steps += 1;
    }
}

/// What a [`TestObserver`] proposes as the refund of a transaction.
#[derive(Clone, Copy, Debug)]
enum Proposal {
    /// The same refund for every transaction, with an event for a refund above zero.
    Fixed(u64),
    /// `user` for a transaction of a user and `deposit` for a deposit.
    ByKind { user: u64, deposit: u64 },
    /// A bit for each kind of hook that the transaction ran: step, call, create, selfdestruct,
    /// call end and create end.
    Hooks,
    /// The number of transactions that the observer finished in the block.
    Finished,
}

/// A refund of one gas for every transaction of a user.
const ONE_GAS: Proposal = Proposal::ByKind { user: 1, deposit: 0 };

/// What a [`TestObserver`] saw. A revert to its checkpoint takes back its block-scoped state,
/// `block_finished` and `touched`, and none of its record of calls.
#[derive(Debug, Default, PartialEq, Eq)]
struct Observed {
    begun: Vec<PostExecTxContext>,
    touches: Vec<Address>,
    finished: usize,
    steps: usize,
    checkpoints: usize,
    reverts: usize,
    block_finished: u64,
    touched: BTreeSet<Address>,
}

/// Borrows what an observer saw. `RefCell::borrow` by name, as `Borrow` is in scope.
fn seen(observed: &Rc<RefCell<Observed>>) -> Ref<'_, Observed> {
    RefCell::borrow(observed)
}

/// A refund observer that proposes refunds by its [`Proposal`] and records what it saw. It
/// checkpoints its block-scoped state by a copy, or by a journal of the accounts touched since
/// the checkpoint if `journaling`. With a `revert_error` it refuses to revert.
struct TestObserver {
    proposal: Proposal,
    revert_error: Option<&'static str>,
    journaling: bool,
    observed: Rc<RefCell<Observed>>,
    tx: Option<PostExecTxContext>,
    hooks: u64,
    checkpoint: (u64, BTreeSet<Address>),
    journal: Vec<Address>,
}

impl TestObserver {
    fn new(proposal: Proposal) -> (Self, Rc<RefCell<Observed>>) {
        let observed = Rc::<RefCell<Observed>>::default();
        let observer = Self {
            proposal,
            revert_error: None,
            journaling: false,
            observed: observed.clone(),
            tx: None,
            hooks: 0,
            checkpoint: Default::default(),
            journal: Vec::new(),
        };
        (observer, observed)
    }
}

impl Inspector<OpEvmTypes> for TestObserver {
    fn step(&mut self, _: &mut Interpreter<'_, '_, OpEvmTypes>) {
        self.observed.borrow_mut().steps += 1;
        self.hooks |= 1;
    }

    fn call(
        &mut self,
        _: &mut Interpreter<'_, '_, OpEvmTypes>,
        _: &mut Message<OpEvmTypes>,
    ) -> Option<MessageResult<OpEvmTypes>> {
        self.hooks |= 2;
        None
    }

    fn create(
        &mut self,
        _: &mut Interpreter<'_, '_, OpEvmTypes>,
        _: &mut Message<OpEvmTypes>,
    ) -> Option<MessageResult<OpEvmTypes>> {
        self.hooks |= 4;
        None
    }

    fn selfdestruct(&mut self, _: &Address, _: &Address, _: &U256, _: &mut OpEvm<'_>) {
        self.hooks |= 8;
    }

    fn call_end(
        &mut self,
        _: &mut Interpreter<'_, '_, OpEvmTypes>,
        _: &Message<OpEvmTypes>,
        _: &mut MessageResult<OpEvmTypes>,
    ) {
        self.hooks |= 16;
    }

    fn create_end(
        &mut self,
        _: &mut Interpreter<'_, '_, OpEvmTypes>,
        _: &Message<OpEvmTypes>,
        _: &mut MessageResult<OpEvmTypes>,
    ) {
        self.hooks |= 32;
    }
}

impl RefundObserver for TestObserver {
    fn begin_tx(&mut self, ctx: PostExecTxContext) {
        self.observed.borrow_mut().begun.push(ctx);
        self.tx = Some(ctx);
        self.hooks = 0;
    }

    fn note_account_touch(&mut self, address: Address) {
        let mut observed = self.observed.borrow_mut();
        observed.touches.push(address);
        if observed.touched.insert(address) {
            self.journal.push(address);
        }
    }

    fn finish_tx(&mut self) -> PostExecExecutedTx {
        let mut observed = self.observed.borrow_mut();
        observed.finished += 1;
        observed.block_finished += 1;
        let tx = self.tx.take().expect("a transaction began");
        let refund_total = match self.proposal {
            Proposal::Fixed(refund) => refund,
            Proposal::ByKind { user, deposit } => match tx.kind {
                PostExecTxKind::Normal => user,
                PostExecTxKind::Deposit => deposit,
                _ => 0,
            },
            Proposal::Hooks => self.hooks,
            Proposal::Finished => observed.block_finished,
        };
        let refund_events = match self.proposal {
            Proposal::Fixed(refund) if refund > 0 => vec![PostExecRefundEvent {
                claiming_tx_index: tx.tx_index,
                kind: crate::post_exec::PostExecRefundKind::WarmSload,
                amount: refund,
                address: CONTRACT,
                slot: Some(B256::ZERO),
                first_warmed_by_tx_index: 0,
            }],
            _ => Vec::new(),
        };
        PostExecExecutedTx { refund_total, refund_events }
    }

    fn checkpoint(&mut self) {
        let mut observed = self.observed.borrow_mut();
        observed.checkpoints += 1;
        self.checkpoint = (observed.block_finished, observed.touched.clone());
        self.journal.clear();
    }

    fn revert_to_checkpoint(&mut self) -> Result<(), RevertToCheckpointError> {
        let mut observed = self.observed.borrow_mut();
        observed.reverts += 1;
        if let Some(reason) = self.revert_error {
            return Err(RevertToCheckpointError::new(reason));
        }
        observed.block_finished = self.checkpoint.0;
        if self.journaling {
            for address in self.journal.drain(..) {
                observed.touched.remove(&address);
            }
        } else {
            observed.touched = self.checkpoint.1.clone();
        }
        Ok(())
    }
}

/// An executor of `block` on `db` with a [`TestObserver`] that proposes `proposal`.
fn observing(
    block: &Block,
    db: InMemoryDB,
    proposal: Proposal,
) -> (OpBlockExecutor<'static>, Rc<RefCell<Observed>>) {
    let (observer, observed) = TestObserver::new(proposal);
    let mut executor = block.executor(db);
    executor.set_refund_observer(Box::new(observer)).unwrap();
    (executor, observed)
}

#[test]
fn receipts_follow_the_transactions() {
    let output =
        run(executor(OpHardfork::Canyon, PostExecMode::Disabled), &[deposit(), call(0), call(1)])
            .unwrap();

    let receipts = &output.result.receipts;
    let [OpReceipt::Deposit(first), OpReceipt::Eip1559(second), OpReceipt::Eip1559(third)] =
        receipts.as_slice()
    else {
        panic!("unexpected receipts: {receipts:?}")
    };
    assert!(first.inner.status.coerce_status());
    assert!(second.status.coerce_status());
    let deposit_gas = first.inner.cumulative_gas_used;
    let call_gas = second.cumulative_gas_used - deposit_gas;
    assert!(deposit_gas > 21_000 && call_gas > 21_000);
    assert_eq!(third.cumulative_gas_used, deposit_gas + 2 * call_gas);
    assert_eq!(output.result.gas_used, third.cumulative_gas_used);
    assert_eq!(output.result.blob_gas_used, 0);
    assert_eq!(output.result.requests, Requests::default());

    // The deposit mints, the calls pay the base fee to its vault and the tip to the beneficiary.
    assert_eq!(balance(&output, DEPOSITOR), U256::from(5));
    assert_eq!(balance(&output, BASE_FEE_RECIPIENT), U256::from(2 * call_gas * BASE_FEE));
    assert_eq!(balance(&output, BENEFICIARY), U256::from(2 * call_gas * TIP));
}

/// From Regolith the receipt of a deposit has the nonce that the sender had before it, and from
/// Canyon the version that marks the nonce as part of the receipt hash.
#[rstest]
#[case(OpHardfork::Bedrock, None, None)]
#[case(OpHardfork::Regolith, Some(3), None)]
#[case(OpHardfork::Canyon, Some(3), Some(1))]
#[case(OpHardfork::Lagoon, Some(3), Some(1))]
fn deposit_receipt_follows_the_forks(
    #[case] fork: OpHardfork,
    #[case] deposit_nonce: Option<u64>,
    #[case] deposit_receipt_version: Option<u64>,
) {
    let mut db = db();
    db.insert_account_info(&DEPOSITOR, AccountInfo::default().with_nonce(3));

    let executor = Block::at(fork, PostExecMode::Disabled).executor(db);
    let output = run(executor, &[deposit()]).unwrap();

    let [OpReceipt::Deposit(receipt)] = output.result.receipts.as_slice() else {
        panic!("unexpected receipts: {:?}", output.result.receipts)
    };
    assert_eq!(receipt.deposit_nonce, deposit_nonce);
    assert_eq!(receipt.deposit_receipt_version, deposit_receipt_version);
}

/// A transaction executes the same given as its envelope and given with its encoding.
#[test]
fn transaction_with_its_encoding_executes_like_the_envelope() {
    let block = Block {
        chain_spec: hardforks(OpHardfork::Regolith, &[]),
        timestamp: 0,
        ..Block::jovian(0)
    };
    let new_executor = || block.executor(InMemoryDB::default());
    let tx = legacy(TxLegacy::default());
    let encoded = OpTx::from_encoded(tx.inner().clone(), tx.inner().encoded_2718().into());
    let with_encoding = (Recovered::new_unchecked(encoded, tx.signer()), tx.inner());

    let plain = new_executor().execute_transaction(&tx).map_err(|err| err.to_string());
    let encoded = new_executor().execute_transaction(with_encoding).map_err(|e| e.to_string());

    assert_eq!(plain, encoded);
}

/// Canyon deploys the create2 deployer in its first block, and only there.
#[rstest]
#[case::before(998, false)]
#[case::first_block(1_000, true)]
#[case::first_block_off_the_grid(1_001, true)]
#[case::second_block(1_002, false)]
fn canyon_deploys_the_create2_deployer(#[case] timestamp: u64, #[case] deploys: bool) {
    let chain_spec = hardforks(OpHardfork::Regolith, &[(OpHardfork::Canyon, 1_000)]);
    let mut db = db();
    db.insert_account_info(&CREATE_2_DEPLOYER_ADDRESS, AccountInfo::default().with_nonce(4));
    let block =
        Block { chain_spec, timestamp, ..Block::at(OpHardfork::Regolith, PostExecMode::Disabled) };

    let output = run(block.executor(db), &[deposit()]).unwrap();

    let deployer = output.state.state.get(&CREATE_2_DEPLOYER_ADDRESS);
    assert_eq!(deployer.is_some(), deploys);
    if let Some(deployer) = deployer {
        let info = deployer.info.as_ref().unwrap();
        assert_eq!((info.nonce, info.code_hash), (4, CREATE_2_DEPLOYER_CODE_HASH));
        assert!(output.state.contracts.contains_key(&CREATE_2_DEPLOYER_CODE_HASH));
    }
}

/// The rules of a block follow the spec of its EVM where the chain spec has another fork at the
/// block's timestamp: here the version of the deposit receipt, which Canyon sets. Whether the
/// block is the first of Canyon, which deploys the create2 deployer, follows the chain spec.
#[rstest]
#[case::evm_with_canyon_chain_without(OpHardfork::Canyon, OpHardfork::Regolith, Some(1), true)]
#[case::evm_without_canyon_chain_with(OpHardfork::Regolith, OpHardfork::Canyon, None, false)]
#[case::both_with_canyon(OpHardfork::Canyon, OpHardfork::Canyon, Some(1), false)]
fn rules_follow_the_evm_and_the_canyon_transition_the_chain(
    #[case] evm_fork: OpHardfork,
    #[case] chain_fork: OpHardfork,
    #[case] deposit_receipt_version: Option<u64>,
    #[case] deploys: bool,
) {
    let env = Block::at(evm_fork, PostExecMode::Disabled).env();
    let ctx = OpBlockExecutionCtx::default();
    let evm = env.into_evm(db(), op_precompiles);
    let executor = OpBlockExecutor::new(evm, ctx, hardforks(chain_fork, &[]));

    let output = run(executor, &[deposit()]).unwrap();

    let [OpReceipt::Deposit(receipt)] = output.result.receipts.as_slice() else {
        panic!("unexpected receipts: {:?}", output.result.receipts)
    };
    assert_eq!(receipt.deposit_receipt_version, deposit_receipt_version);
    assert_eq!(output.state.state.contains_key(&CREATE_2_DEPLOYER_ADDRESS), deploys);
}

/// The parent hash goes to the history storage contract from Isthmus and the parent beacon
/// block root to the beacon roots contract from Ecotone.
#[rstest]
#[case(OpHardfork::Canyon, false, false)]
#[case(OpHardfork::Ecotone, true, false)]
#[case(OpHardfork::Isthmus, true, true)]
fn system_contracts_are_called_before_the_block(
    #[case] fork: OpHardfork,
    #[case] beacon_root: bool,
    #[case] history: bool,
) {
    let mut db = db();
    db.insert_account_info(&BEACON_ROOTS_ADDRESS, account(0, &STORE_CALLDATA_CODE));
    db.insert_account_info(&HISTORY_STORAGE_ADDRESS, account(0, &STORE_CALLDATA_CODE));
    let mut executor = Block::at(fork, PostExecMode::Disabled).executor(db);

    executor.apply_pre_execution_changes().unwrap();

    let bundle = executor.into_state();
    let stored = |address| {
        bundle.state.get(&address).map(|account| account.storage[&U256::ZERO].present_value)
    };
    assert_eq!(stored(BEACON_ROOTS_ADDRESS), beacon_root.then_some(BEACON_ROOT.into()));
    assert_eq!(stored(HISTORY_STORAGE_ADDRESS), history.then_some(PARENT_HASH.into()));
    // The calls change nothing else: no caller account and no fee.
    assert_eq!(bundle.state.len(), usize::from(beacon_root) + usize::from(history));
}

#[test]
fn beacon_root_is_required_from_ecotone() {
    let without_root = |fork| {
        Block { parent_beacon_block_root: None, ..Block::at(fork, PostExecMode::Disabled) }
            .executor(db())
    };

    let err = run(without_root(OpHardfork::Ecotone), &[]).unwrap_err();
    assert!(matches!(
        err.as_validation(),
        Some(BlockValidationError::MissingParentBeaconBlockRoot)
    ));
    assert!(!is_invalid_payload_error(&err));

    assert!(run(without_root(OpHardfork::Canyon), &[]).is_ok());
}

/// The genesis block makes no system call and has a zero parent beacon block root.
#[test]
fn genesis_block_makes_no_system_call() {
    let genesis = |parent_beacon_block_root| Block {
        number: 0,
        timestamp: 0,
        parent_beacon_block_root: Some(parent_beacon_block_root),
        ..Block::at(OpHardfork::Isthmus, PostExecMode::Disabled)
    };
    let mut db = db();
    db.insert_account_info(&BEACON_ROOTS_ADDRESS, account(0, &STORE_CALLDATA_CODE));
    db.insert_account_info(&HISTORY_STORAGE_ADDRESS, account(0, &STORE_CALLDATA_CODE));

    assert!(run(genesis(B256::ZERO).executor(db.clone()), &[]).unwrap().state.state.is_empty());

    let err = run(genesis(BEACON_ROOT).executor(db), &[]).unwrap_err();
    assert!(matches!(
        err.as_validation(),
        Some(&BlockValidationError::CancunGenesisParentBeaconBlockRootNotZero {
            parent_beacon_block_root
        }) if parent_beacon_block_root == BEACON_ROOT
    ));
}

/// A fee vault that does not exist, and that a transaction credits nothing, is no change of the
/// transaction: the state hook sees no update of it.
#[test]
fn state_hook_sees_no_update_of_an_absent_vault_that_is_credited_nothing() {
    let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Disabled);
    let updates = alloc::sync::Arc::new(std::sync::Mutex::new(Vec::<StateUpdate>::new()));
    let sink = updates.clone();
    assert!(executor.set_state_hook(move |update| sink.lock().unwrap().push(update)));

    run(executor, &[call(0)]).unwrap();

    let updates = updates.lock().unwrap();
    assert!(updates.iter().any(|update| update.account(&BASE_FEE_RECIPIENT).is_some()));
    // The state before the block has no fee parameters: the L1 fee and the operator fee are zero.
    for vault in [L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT] {
        assert!(updates.iter().all(|update| update.account(&vault).is_none()), "{updates:?}");
    }
}

/// The block access list methods have no OP rule behind them and must not fail.
#[test]
fn block_access_list_is_absent() {
    let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Disabled);
    executor.apply_pre_execution_changes().unwrap();
    executor.execute_transaction(&deposit()).unwrap();

    let (output, block_access_list) = executor.finish_with_block_access_list().unwrap();

    assert_eq!(output.result.receipts.len(), 1);
    assert!(block_access_list.is_none());
}

/// The result of a transaction and the context of a block move to another thread.
#[test]
fn result_and_context_are_send() {
    fn assert_send<T: Send>() {}
    fn assert_context<T: core::fmt::Debug + Clone + Send>() {}
    assert_send::<OpTransactionResultWithState>();
    assert_context::<OpBlockExecutionCtx>();
}

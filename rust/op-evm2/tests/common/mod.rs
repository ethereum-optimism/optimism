//! Runs one transaction on `op-revm` and on `op-evm2` from the same description, and reduces both
//! results to a form that compares.
#![allow(dead_code, unreachable_pub)]

use alloy_consensus::{Transaction as _, transaction::Recovered};
use alloy_primitives::{Address, B256, Bytes, Log, TxKind, U256, keccak256};
use evm2::{
    AccountInfo as Evm2AccountInfo, EvmFeatures, bytecode::Bytecode as Evm2Bytecode,
    env::BlockEnv as Evm2BlockEnv, evm::InMemoryDB, interpreter::InstrStop, registry::HandlerError,
};
use op_evm2::{
    OpEvmTypes, OpSpecId, OpTx, OpTxResult, OpTypedTx, OpVersion, PaymentOverflow,
    constants::L1_BLOCK_CONTRACT, op_evm, op_precompiles,
};
use op_revm::{
    DefaultOp, OpBuilder, OpHaltReason, OpSpecId as RevmOpSpecId, OpTransaction,
    transaction::{deposit::DepositTransactionParts, error::OpTransactionError},
};
use revm::{
    Context, DatabaseCommit, ExecuteEvm,
    context::{BlockEnv, CfgEnv, TxEnv},
    context_interface::{
        block::BlobExcessGasAndPrice,
        either::Either,
        result::{EVMError, ExecutionResult, InvalidTransaction, Output, ResultAndState},
        transaction::{RecoveredAuthority, RecoveredAuthorization},
    },
    database::{AccountState, CacheDB, EmptyDB},
    state::{AccountInfo, Bytecode},
};
use std::collections::BTreeMap;

/// The `op-revm` spec of `spec`.
pub const fn revm_spec(spec: OpSpecId) -> RevmOpSpecId {
    match spec {
        OpSpecId::BEDROCK => RevmOpSpecId::BEDROCK,
        OpSpecId::REGOLITH => RevmOpSpecId::REGOLITH,
        OpSpecId::CANYON => RevmOpSpecId::CANYON,
        OpSpecId::ECOTONE => RevmOpSpecId::ECOTONE,
        OpSpecId::FJORD => RevmOpSpecId::FJORD,
        OpSpecId::GRANITE => RevmOpSpecId::GRANITE,
        OpSpecId::HOLOCENE => RevmOpSpecId::HOLOCENE,
        OpSpecId::ISTHMUS => RevmOpSpecId::ISTHMUS,
        OpSpecId::JOVIAN => RevmOpSpecId::JOVIAN,
        OpSpecId::KARST => RevmOpSpecId::KARST,
        OpSpecId::LAGOON => RevmOpSpecId::LAGOON,
    }
}

/// An account of the state before or after a transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Account {
    pub balance: U256,
    pub nonce: u64,
    pub code: Bytes,
    pub storage: BTreeMap<U256, U256>,
}

impl Account {
    pub fn with_balance(balance: U256) -> Self {
        Self { balance, ..Default::default() }
    }

    pub fn with_code(code: impl Into<Bytes>) -> Self {
        Self { code: code.into(), ..Default::default() }
    }

    /// Whether the account is empty (EIP-161): a transaction that touches it deletes it.
    pub fn is_empty(&self) -> bool {
        self.balance.is_zero() && self.nonce == 0 && self.code.is_empty()
    }
}

pub type State = BTreeMap<Address, Account>;

/// The block that the transaction executes in.
#[derive(Clone, Debug)]
pub struct Block {
    pub number: u64,
    pub timestamp: u64,
    pub beneficiary: Address,
    pub basefee: u64,
    pub gas_limit: u64,
    pub prevrandao: B256,
}

impl Default for Block {
    fn default() -> Self {
        Self {
            number: 100,
            timestamp: 1_700_000_000,
            beneficiary: Address::repeat_byte(0xC0),
            basefee: 0,
            gas_limit: 30_000_000,
            prevrandao: B256::repeat_byte(0x77),
        }
    }
}

/// The transaction validity checks, each on by default.
#[derive(Clone, Copy, Debug)]
pub struct Checks {
    /// Off: the sender need not fund the transaction, and is topped up to its value.
    pub balance: bool,
    /// Off: no fee is charged and the sender is not topped up, as in an `eth_call`. Only
    /// meaningful with `balance` off: without a fee charge `op-revm` ignores the balance check,
    /// and `evm2` does not.
    pub fee_charge: bool,
    /// The top-up feature of `evm2`, which `op-revm` does not have and `op-evm2` does not read.
    pub balance_top_up: bool,
    pub nonce: bool,
    pub base_fee: bool,
    pub block_gas_limit: bool,
    pub eip3607: bool,
}

impl Default for Checks {
    fn default() -> Self {
        Self {
            balance: true,
            fee_charge: true,
            balance_top_up: true,
            nonce: true,
            base_fee: true,
            block_gas_limit: true,
            eip3607: true,
        }
    }
}

/// One transaction and everything that its execution depends on.
#[derive(Clone, Debug)]
pub struct Scenario {
    pub spec: OpSpecId,
    pub chain_id: u64,
    pub block: Block,
    pub state: State,
    pub caller: Address,
    pub tx: OpTypedTx,
    /// The EIP-2718 encoding that the L1 data fee and the operator fee are computed from.
    pub encoded: Bytes,
    pub checks: Checks,
}

impl Scenario {
    pub fn new(spec: OpSpecId, caller: Address, tx: OpTypedTx) -> Self {
        Self {
            spec,
            chain_id: 10,
            block: Block::default(),
            state: State::new(),
            caller,
            tx,
            encoded: Bytes::new(),
            checks: Checks::default(),
        }
    }

    /// Sets a storage slot of the `L1Block` contract.
    pub fn set_l1_block_slot(&mut self, slot: U256, value: U256) {
        self.state.entry(L1_BLOCK_CONTRACT).or_default().storage.insert(slot, value);
    }

    /// The transactions of a run that executes `earlier` before the scenario's own, in order.
    fn txs<'a>(&'a self, earlier: &'a [EarlierTx]) -> Vec<(Address, &'a OpTypedTx, &'a Bytes)> {
        earlier
            .iter()
            .map(|tx| (tx.caller, &tx.tx, &tx.encoded))
            .chain([(self.caller, &self.tx, &self.encoded)])
            .collect()
    }
}

/// A transaction that executes before the scenario's own, in the same EVM and block.
#[derive(Clone, Debug)]
pub struct EarlierTx {
    pub caller: Address,
    pub tx: OpTypedTx,
    /// The EIP-2718 encoding that the L1 data fee and the operator fee are computed from.
    pub encoded: Bytes,
}

/// Why a transaction is invalid, as far as both engines distinguish it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invalid {
    Nonce,
    Funds,
    PaymentOverflow,
    IntrinsicGas,
    GasLimit,
    ChainId,
    Fee,
    SenderHasCode,
    InitCodeSize,
    TxType,
    AuthorizationList,
    Other(String),
}

/// How an executed transaction ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Success,
    Revert,
    Halt,
    FailedDeposit,
}

/// The result of an executed transaction and the state after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Executed {
    pub status: Status,
    /// The gas that the receipt reports.
    pub gas_used: u64,
    /// The gas spent before refunds.
    pub gas_spent: u64,
    pub gas_refunded: u64,
    pub logs: Vec<Log>,
    pub output: Bytes,
    pub created: Option<Address>,
    pub state: State,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Invalid(Invalid),
    Executed(Box<Executed>),
}

impl Outcome {
    #[track_caller]
    pub fn executed(&self) -> &Executed {
        match self {
            Self::Executed(executed) => executed,
            Self::Invalid(invalid) => panic!("transaction is invalid: {invalid:?}"),
        }
    }

    #[track_caller]
    pub fn invalid(&self) -> &Invalid {
        match self {
            Self::Invalid(invalid) => invalid,
            Self::Executed(executed) => panic!("transaction executed: {executed:?}"),
        }
    }
}

/// Drops the zero slots, which the state trie does not hold. An empty account that exists stays:
/// the state trie holds it until a transaction touches it.
fn normalize(mut state: State) -> State {
    for account in state.values_mut() {
        account.storage.retain(|_, value| !value.is_zero());
    }
    state
}

/// Runs the scenario on `op-revm`.
pub fn run_revm(scenario: &Scenario) -> Outcome {
    run_revm_after(scenario, &[]).pop().expect("the scenario's transaction runs")
}

/// Runs `earlier` and then the scenario's transaction in one `op-revm` EVM. Returns the outcome
/// of each transaction, in order, with the state after it.
pub fn run_revm_after(scenario: &Scenario, earlier: &[EarlierTx]) -> Vec<Outcome> {
    let mut db = CacheDB::new(EmptyDB::default());
    for (address, account) in &scenario.state {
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

    let mut cfg = CfgEnv::new_with_spec(revm_spec(scenario.spec));
    cfg.chain_id = scenario.chain_id;
    cfg.disable_balance_check = !scenario.checks.balance;
    cfg.disable_fee_charge = !scenario.checks.fee_charge;
    cfg.disable_nonce_check = !scenario.checks.nonce;
    cfg.disable_base_fee = !scenario.checks.base_fee;
    cfg.disable_block_gas_limit = !scenario.checks.block_gas_limit;
    cfg.disable_eip3607 = !scenario.checks.eip3607;

    let block = BlockEnv {
        number: U256::from(scenario.block.number),
        beneficiary: scenario.block.beneficiary,
        timestamp: U256::from(scenario.block.timestamp),
        gas_limit: scenario.block.gas_limit,
        basefee: scenario.block.basefee,
        difficulty: U256::ZERO,
        prevrandao: Some(scenario.block.prevrandao),
        // OP Stack blocks have no blobs: the blob base fee is always 1.
        blob_excess_gas_and_price: Some(BlobExcessGasAndPrice {
            excess_blob_gas: 0,
            blob_gasprice: 1,
        }),
        ..Default::default()
    };

    let mut evm = Context::op().with_db(db).with_cfg(cfg).with_block(block).build_op();
    let transact = |(caller, tx, encoded): (Address, &OpTypedTx, &Bytes)| {
        let result = evm.transact(revm_tx(caller, tx, encoded));
        let result = match result {
            Ok(result) => result,
            Err(EVMError::Transaction(error)) => return Outcome::Invalid(revm_invalid(error)),
            Err(error) => panic!("op-revm failed: {error:?}"),
        };
        revm_executed(&mut evm.0.ctx.journaled_state.database, result)
    };
    scenario.txs(earlier).into_iter().map(transact).collect()
}

/// Commits an executed transaction to `db`, and reads its outcome and the state after it.
fn revm_executed(db: &mut CacheDB<EmptyDB>, result: ResultAndState<OpHaltReason>) -> Outcome {
    // `CacheDB` keeps a touched empty account. The state of a node (`revm_database::State`)
    // deletes it with its storage (EIP-161), as every OP fork requires.
    let cleared: Vec<Address> = result
        .state
        .iter()
        .filter(|(_, account)| account.is_touched() && account.is_empty())
        .map(|(address, _)| *address)
        .collect();
    db.commit(result.state);
    for address in cleared {
        db.cache.accounts.remove(&address);
    }
    let state = db
        .cache
        .accounts
        .iter()
        .filter(|(_, account)| account.account_state != AccountState::NotExisting)
        .map(|(address, account)| {
            let code = account
                .info
                .code
                .as_ref()
                .or_else(|| db.cache.contracts.get(&account.info.code_hash))
                .map(|code| code.original_bytes())
                .unwrap_or_default();
            let account = Account {
                balance: account.info.balance,
                nonce: account.info.nonce,
                code,
                storage: account.storage.iter().map(|(slot, value)| (*slot, *value)).collect(),
            };
            (*address, account)
        })
        .collect();

    let created = result.result.created_address();
    let gas = *result.result.gas();
    let (status, logs, output) = match result.result {
        ExecutionResult::Success { logs, output, .. } => {
            let output = match output {
                Output::Call(output) | Output::Create(output, _) => output,
            };
            (Status::Success, logs, output)
        }
        ExecutionResult::Revert { logs, output, .. } => (Status::Revert, logs, output),
        ExecutionResult::Halt { reason, logs, .. } => {
            let status = match reason {
                OpHaltReason::FailedDeposit => Status::FailedDeposit,
                OpHaltReason::Base(_) => Status::Halt,
            };
            (status, logs, Bytes::new())
        }
    };
    Outcome::Executed(Box::new(Executed {
        status,
        gas_used: gas.tx_gas_used(),
        gas_spent: gas.total_gas_spent(),
        gas_refunded: gas.inner_refunded(),
        logs,
        output,
        created,
        state: normalize(state),
    }))
}

fn revm_tx(caller: Address, typed: &OpTypedTx, encoded: &Bytes) -> OpTransaction<TxEnv> {
    let tx = OpTx::unencoded(typed.clone());
    let mut base = TxEnv {
        tx_type: alloy_eips::Typed2718::ty(&tx),
        caller,
        gas_limit: tx.gas_limit(),
        gas_price: tx.max_fee_per_gas(),
        kind: tx.kind(),
        value: tx.value(),
        data: tx.input().clone(),
        nonce: tx.nonce(),
        chain_id: tx.chain_id(),
        access_list: tx.access_list().cloned().unwrap_or_default(),
        gas_priority_fee: tx.max_priority_fee_per_gas(),
        ..Default::default()
    };
    let mut deposit = DepositTransactionParts::default();
    match typed {
        OpTypedTx::Eip7702(tx) => {
            base.authorization_list = tx
                .authorizations()
                .map(|authorization| {
                    let authority = authorization
                        .authority()
                        .map_or(RecoveredAuthority::Invalid, RecoveredAuthority::Valid);
                    Either::Right(RecoveredAuthorization::new_unchecked(
                        authorization.inner().clone(),
                        authority,
                    ))
                })
                .collect();
        }
        OpTypedTx::Deposit(tx) => {
            deposit = DepositTransactionParts::new(
                tx.source_hash,
                Some(tx.mint),
                tx.is_system_transaction,
            );
        }
        _ => {}
    }
    let enveloped_tx = (!matches!(typed, OpTypedTx::Deposit(_))).then(|| encoded.clone());
    OpTransaction { base, enveloped_tx, deposit }
}

pub fn revm_invalid(error: OpTransactionError) -> Invalid {
    use InvalidTransaction as E;
    let OpTransactionError::Base(error) = error else {
        return Invalid::Other(format!("{error:?}"));
    };
    match error {
        E::NonceTooHigh { .. } | E::NonceTooLow { .. } | E::NonceOverflowInTransaction => {
            Invalid::Nonce
        }
        E::LackOfFundForMaxFee { .. } => Invalid::Funds,
        E::OverflowPaymentInTransaction => Invalid::PaymentOverflow,
        E::CallGasCostMoreThanGasLimit { .. } | E::GasFloorMoreThanGasLimit { .. } => {
            Invalid::IntrinsicGas
        }
        E::CallerGasLimitMoreThanBlock | E::TxGasLimitGreaterThanCap { .. } => Invalid::GasLimit,
        E::InvalidChainId | E::MissingChainId => Invalid::ChainId,
        E::GasPriceLessThanBasefee | E::PriorityFeeGreaterThanMaxFee => Invalid::Fee,
        E::RejectCallerWithCode => Invalid::SenderHasCode,
        E::CreateInitCodeSizeLimit => Invalid::InitCodeSize,
        E::Eip2930NotSupported |
        E::Eip1559NotSupported |
        E::Eip4844NotSupported |
        E::Eip7702NotSupported |
        E::Eip7873NotSupported => Invalid::TxType,
        E::EmptyAuthorizationList => Invalid::AuthorizationList,
        other => Invalid::Other(format!("{other:?}")),
    }
}

/// What an `op-evm2` transaction records about an account that it loaded. The state after the
/// transaction does not show all of it: an account that is absent before and after may have been
/// touched only, or created as an empty account and deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    /// Whether the account existed before the transaction.
    pub existed: bool,
    /// Whether the account exists after the transaction.
    pub exists: bool,
    pub touched: bool,
    /// Whether the transaction changes the account or its storage. A deletion is a change.
    pub changed: bool,
    /// Whether the transaction deletes the storage of the account.
    pub wiped: bool,
}

/// The parts of an `op-evm2` run that tests read besides the [`Outcome`].
#[derive(Debug)]
pub struct Evm2Run {
    pub outcome: Outcome,
    /// The record of each account that the transaction loaded, if it executed.
    pub records: BTreeMap<Address, Record>,
    /// The result, if the transaction executed.
    pub result: Option<OpTxResult>,
    /// The error, if the transaction is invalid.
    pub error: Option<HandlerError>,
}

/// Runs the scenario on `op-evm2`.
pub fn run_evm2(scenario: &Scenario) -> Outcome {
    run_evm2_full(scenario).outcome
}

/// Runs the scenario on `op-evm2` and keeps the engine's own result.
pub fn run_evm2_full(scenario: &Scenario) -> Evm2Run {
    run_evm2_after(scenario, &[]).pop().expect("the scenario's transaction runs")
}

/// Runs `earlier` and then the scenario's transaction in one `op-evm2` EVM. Returns the run of
/// each transaction, in order, with the state after it.
pub fn run_evm2_after(scenario: &Scenario, earlier: &[EarlierTx]) -> Vec<Evm2Run> {
    let mut db = InMemoryDB::default();
    for (address, account) in &scenario.state {
        let code = Evm2Bytecode::new_raw(account.code.clone());
        db.insert_account_info(
            address,
            Evm2AccountInfo {
                balance: account.balance,
                nonce: account.nonce,
                code_hash: keccak256(&account.code),
                code: Some(code),
                ..Default::default()
            },
        );
        for (slot, value) in &account.storage {
            db.insert_account_storage(address, slot, value);
        }
    }

    let mut version = OpVersion::new(scenario.spec, scenario.chain_id);
    let checks = scenario.checks;
    let features = &mut version.version_mut().features;
    features.set(EvmFeatures::BALANCE_CHECK, checks.balance);
    features.set(EvmFeatures::BALANCE_TOP_UP, checks.balance_top_up);
    features.set(EvmFeatures::FEE_CHARGE, checks.fee_charge);
    features.set(EvmFeatures::NONCE_CHECK, checks.nonce);
    features.set(EvmFeatures::BASE_FEE_CHECK, checks.base_fee);
    features.set(EvmFeatures::BLOCK_GAS_LIMIT_CHECK, checks.block_gas_limit);
    features.set(EvmFeatures::EIP3607, checks.eip3607);

    let block = Evm2BlockEnv::<OpEvmTypes> {
        number: U256::from(scenario.block.number),
        beneficiary: scenario.block.beneficiary,
        timestamp: U256::from(scenario.block.timestamp),
        gas_limit: U256::from(scenario.block.gas_limit),
        basefee: U256::from(scenario.block.basefee),
        difficulty: U256::ZERO,
        prevrandao: scenario.block.prevrandao.into(),
        blob_basefee: U256::from(1),
        ..Default::default()
    };

    // The EVM reads from its own copy of the pre-state, and `db` receives the changes of each
    // transaction in turn.
    let mut evm_db = db.clone();
    let mut evm = op_evm(version, block, &mut evm_db, op_precompiles);
    let transact = |(caller, typed, encoded): (Address, &OpTypedTx, &Bytes)| {
        let tx = Recovered::new_unchecked(OpTx::new(typed.clone(), encoded.clone()), caller);
        let detached = match evm.transact(&tx) {
            Ok(executed) => executed.detach(),
            Err(error @ (HandlerError::Database(_) | HandlerError::Fatal(_))) => {
                panic!("op-evm2 failed: {error:?}")
            }
            Err(error) => {
                return Evm2Run {
                    outcome: Outcome::Invalid(evm2_invalid(&error)),
                    records: BTreeMap::new(),
                    result: None,
                    error: Some(error),
                };
            }
        };
        let records = detached
            .pending_state
            .account_changes()
            .map(|account| {
                let record = Record {
                    existed: account.original.is_some(),
                    exists: account.current.is_some(),
                    touched: account.touched,
                    changed: account.is_changed(),
                    wiped: account.storage.wiped,
                };
                (account.address, record)
            })
            .collect();
        // `op-revm` does not report the nonce that the receipt of a deposit carries, so it is
        // checked against the state before the transaction.
        let nonce_before =
            db.cache.accounts.get(&caller).and_then(Option::as_ref).map_or(0, |info| info.nonce);
        let deposit_nonce = matches!(typed, OpTypedTx::Deposit(_)).then_some(nonce_before);
        assert_eq!(detached.result.ext.deposit_nonce, deposit_nonce, "deposit nonce of {typed:?}");
        db.commit_pending(&detached.pending_state);
        evm.state_mut().set_pending_state(detached.pending_state);
        evm.state_mut().commit_transaction();
        evm2_executed(&db, detached.result, records)
    };
    scenario.txs(earlier).into_iter().map(transact).collect()
}

/// Reads the outcome of an executed transaction and the state of `db` after it.
fn evm2_executed(
    db: &InMemoryDB,
    result: OpTxResult,
    records: BTreeMap<Address, Record>,
) -> Evm2Run {
    let state = db
        .cache
        .accounts
        .iter()
        .filter_map(|(address, info)| Some((address, info.as_ref()?)))
        .map(|(address, info)| {
            let code = db
                .cache
                .contracts
                .get(&info.code_hash)
                .map(|code| code.original_bytes())
                .unwrap_or_default();
            let storage = db.cache.storage.get(address).map_or_else(BTreeMap::new, |storage| {
                storage.slots.iter().map(|(slot, value)| (*slot, *value)).collect()
            });
            (*address, Account { balance: info.balance, nonce: info.nonce, code, storage })
        })
        .collect();

    let status = if result.ext.failed_deposit.is_some() {
        Status::FailedDeposit
    } else if result.status {
        Status::Success
    } else if result.stop == InstrStop::Revert {
        Status::Revert
    } else {
        Status::Halt
    };
    let outcome = Outcome::Executed(Box::new(Executed {
        status,
        gas_used: result.tx_gas_used(),
        gas_spent: result.total_gas_spent,
        gas_refunded: result.refunded,
        logs: result.logs.clone(),
        output: result.output.clone(),
        created: result.created_address,
        state: normalize(state),
    }));
    Evm2Run { outcome, records, result: Some(result), error: None }
}

pub fn evm2_invalid(error: &HandlerError) -> Invalid {
    use HandlerError as E;
    match error {
        E::InvalidNonce { .. } | E::NonceOverflow => Invalid::Nonce,
        E::InsufficientFunds { .. } => Invalid::Funds,
        E::External(_) if error.external_ref::<PaymentOverflow>().is_some() => {
            Invalid::PaymentOverflow
        }
        E::IntrinsicGasTooLow { .. } | E::GasLimitBelowFloor { .. } => Invalid::IntrinsicGas,
        E::GasLimitMoreThanBlock { .. } |
        E::TxGasLimitGreaterThanCap { .. } |
        E::IntrinsicGasGreaterThanCap { .. } => Invalid::GasLimit,
        E::InvalidChainId { .. } | E::MissingChainId => Invalid::ChainId,
        E::FeeCapLessThanBaseFee { .. } | E::PriorityFeeGreaterThanMaxFee => Invalid::Fee,
        E::RejectCallerWithCode => Invalid::SenderHasCode,
        E::CreateInitCodeSizeLimit { .. } => Invalid::InitCodeSize,
        E::UnsupportedTransactionType(_) => Invalid::TxType,
        E::EmptyAuthorizationList => Invalid::AuthorizationList,
        other => Invalid::Other(format!("{other:?}")),
    }
}

/// Lists what differs between the outcome of `op-evm2` and the outcome of `op-revm`.
pub fn diff(evm2: &Outcome, revm: &Outcome) -> String {
    let (evm2, revm) = match (evm2, revm) {
        (Outcome::Executed(evm2), Outcome::Executed(revm)) => (evm2, revm),
        _ => return format!("op-evm2: {evm2:?}\nop-revm: {revm:?}"),
    };
    let mut lines = Vec::new();
    macro_rules! field {
        ($name:ident) => {
            if evm2.$name != revm.$name {
                lines.push(format!(
                    "{}: op-evm2 {:?}, op-revm {:?}",
                    stringify!($name),
                    evm2.$name,
                    revm.$name
                ));
            }
        };
    }
    field!(status);
    field!(gas_used);
    field!(gas_spent);
    field!(gas_refunded);
    field!(logs);
    field!(output);
    field!(created);
    let addresses: std::collections::BTreeSet<_> =
        evm2.state.keys().chain(revm.state.keys()).collect();
    for address in addresses {
        let (evm2, revm) = (evm2.state.get(address), revm.state.get(address));
        if evm2 != revm {
            lines.push(format!("account {address}: op-evm2 {evm2:?}, op-revm {revm:?}"));
        }
    }
    lines.join("\n")
}

/// Runs the scenario on both engines and asserts that they agree. Returns the common outcome.
#[track_caller]
pub fn assert_parity(scenario: &Scenario) -> Outcome {
    assert_parity_run(scenario).outcome
}

/// Asserts that the engines agree on the scenario, like [`assert_parity`], and returns the run of
/// `op-evm2` with its own result.
#[track_caller]
pub fn assert_parity_run(scenario: &Scenario) -> Evm2Run {
    let revm = run_revm(scenario);
    let evm2 = run_evm2_full(scenario);
    assert!(
        evm2.outcome == revm,
        "engines differ:\n{}\non {scenario:#?}",
        diff(&evm2.outcome, &revm)
    );
    evm2
}

/// Runs `earlier` and then the scenario's transaction in one EVM of each engine, and asserts that
/// the engines agree on each transaction. Returns the common outcomes, in order.
#[track_caller]
pub fn assert_parity_after(scenario: &Scenario, earlier: &[EarlierTx]) -> Vec<Outcome> {
    let revm = run_revm_after(scenario, earlier);
    let evm2: Vec<Outcome> =
        run_evm2_after(scenario, earlier).into_iter().map(|run| run.outcome).collect();
    assert_eq!(evm2.len(), revm.len(), "the engines run different numbers of transactions");
    for (index, (evm2, revm)) in evm2.iter().zip(&revm).enumerate() {
        assert!(
            evm2 == revm,
            "engines differ on transaction {index}:\n{}\non {scenario:#?}\nafter {earlier:#?}",
            diff(evm2, revm)
        );
    }
    evm2
}

/// A deposit of `gas_limit` from `from` that mints `mint`.
pub const fn deposit(
    from: Address,
    to: TxKind,
    mint: U256,
    value: U256,
    gas_limit: u64,
) -> OpTypedTx {
    OpTypedTx::Deposit(op_alloy_consensus::TxDeposit {
        source_hash: B256::repeat_byte(1),
        from,
        to,
        mint,
        value,
        gas_limit,
        is_system_transaction: false,
        input: Bytes::new(),
    })
}

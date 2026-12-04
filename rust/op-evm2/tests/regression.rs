//! Regression tests of OP Stack transaction rules. Each asserts the behaviour of `op-revm`, by
//! running the same transaction on both engines, and pins the values that the rule is about.
mod common;

use alloy_consensus::{TxEip1559, TxEip7702, TxLegacy, transaction::Recovered};
use alloy_eips::{eip2930::AccessListItem, eip7702::Authorization};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, bytes};
use common::{
    Account, Block, EarlierTx, Evm2Run, Invalid, Outcome, Record, Scenario, State, Status,
    assert_parity, assert_parity_after, assert_parity_run, deposit, run_evm2_full, run_revm,
};
use evm2::{
    AccountInfo, bytecode::Bytecode, env::BlockEnv, ethereum::LazyTxEip7702, evm::InMemoryDB,
    registry::HandlerError,
};
use op_alloy_consensus::{POST_EXEC_TX_TYPE_ID, SDMGasEntry, TxDeposit, build_post_exec_tx};
use op_evm2::{
    DepositFailure, L1BlockInfo, OpEvmTypes, OpSpecId, OpTx, OpTypedTx, OpVersion, PaymentOverflow,
    constants::{BASE_FEE_RECIPIENT, L1_BLOCK_CONTRACT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT},
    op_evm, op_precompiles,
    transaction::encoded_tx_da_footprint,
};
use std::convert::Infallible;

const CALLER: Address = Address::repeat_byte(0xA1);
const AUTHORITY: Address = Address::repeat_byte(0xA2);
const TARGET: Address = Address::repeat_byte(0xB2);
const CONTRACT: Address = Address::repeat_byte(0xC3);
const OTHER_CALLER: Address = Address::repeat_byte(0xA3);

const FUNDS: U256 = U256::from_limbs([0, 1 << 20, 0, 0]);

/// An encoding of 100 bytes that is not a deposit's.
fn encoded() -> Bytes {
    [&[0x02][..], &[0xab; 99]].concat().into()
}

fn specs_from(fork: OpSpecId) -> impl Iterator<Item = OpSpecId> {
    OpSpecId::ALL.into_iter().filter(move |spec| spec.is_enabled_in(fork))
}

fn specs_before(fork: OpSpecId) -> impl Iterator<Item = OpSpecId> {
    OpSpecId::ALL.into_iter().filter(move |spec| !spec.is_enabled_in(fork))
}

fn eip1559(to: TxKind, gas_limit: u64, value: U256) -> OpTypedTx {
    OpTypedTx::Eip1559(TxEip1559 {
        chain_id: 10,
        gas_limit,
        max_fee_per_gas: 10,
        max_priority_fee_per_gas: 2,
        to,
        value,
        ..Default::default()
    })
}

/// A scenario for `tx` from [`CALLER`], who has [`FUNDS`], at a base fee of 7.
fn funded(spec: OpSpecId, tx: OpTypedTx) -> Scenario {
    let mut scenario = Scenario::new(spec, CALLER, tx);
    scenario.block.basefee = 7;
    scenario.state.insert(CALLER, Account::with_balance(FUNDS));
    scenario
}

const fn failed_deposit(run: &Evm2Run) -> Option<DepositFailure> {
    run.result.as_ref().expect("deposits always execute").ext.failed_deposit
}

/// The L1 fee parameters that `scenario` has in the `L1Block` contract.
fn l1_block_info(scenario: &Scenario) -> L1BlockInfo {
    let storage = &scenario.state[&L1_BLOCK_CONTRACT].storage;
    L1BlockInfo::try_fetch(
        |slot| Ok::<_, Infallible>(storage.get(&slot).copied().unwrap_or_default()),
        U256::from(scenario.block.number),
        scenario.spec,
    )
    .unwrap()
}

fn balance(outcome: &Outcome, address: Address) -> U256 {
    outcome.executed().state.get(&address).map_or(U256::ZERO, |account| account.balance)
}

#[test]
fn deposit_with_unfundable_value_is_a_failed_deposit_with_mint_and_nonce() {
    for spec in specs_from(OpSpecId::REGOLITH) {
        for to in [TxKind::Call(TARGET), TxKind::Create] {
            let tx = deposit(CALLER, to, U256::from(10), U256::from(100), 100_000);
            let mut scenario = Scenario::new(spec, CALLER, tx);
            scenario
                .state
                .insert(CALLER, Account { balance: U256::from(5), nonce: 7, ..Default::default() });

            let run = assert_parity_run(&scenario);
            let outcome = &run.outcome;
            let executed = outcome.executed();
            assert_eq!(executed.status, Status::FailedDeposit, "{spec:?} {to:?}");
            assert_eq!(executed.gas_used, 100_000);
            let sender = Account { balance: U256::from(15), nonce: 8, ..Default::default() };
            assert_eq!(executed.state, State::from([(CALLER, sender)]));
            assert_eq!(failed_deposit(&run), Some(DepositFailure::Halted));
        }
    }
}

/// `op-revm`, the oracle, leaves the nonce of such a creation unchanged, where the specification
/// text increments the sender's nonce after any failure to transfer the value:
/// <https://specs.optimism.io/protocol/deposits.html#execution>.
#[test]
fn pre_regolith_deposit_with_unfundable_value_halts_with_mint() {
    // A call bumps the nonce before the value transfer fails, a creation does not.
    for (to, nonce) in [(TxKind::Call(TARGET), 8), (TxKind::Create, 7)] {
        let tx = deposit(CALLER, to, U256::from(10), U256::from(100), 100_000);
        let mut scenario = Scenario::new(OpSpecId::BEDROCK, CALLER, tx);
        scenario
            .state
            .insert(CALLER, Account { balance: U256::from(5), nonce: 7, ..Default::default() });

        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::Halt, "{to:?}");
        assert_eq!(executed.gas_used, 100_000);
        let sender = Account { balance: U256::from(15), nonce, ..Default::default() };
        assert_eq!(executed.state, State::from([(CALLER, sender)]));
        assert_eq!(failed_deposit(&run), None);
    }
}

#[test]
fn halted_deposit_reports_the_failed_deposit_result() {
    // LOG0, then INVALID.
    let code = bytes!("60006000a0fe");
    for spec in specs_from(OpSpecId::REGOLITH) {
        let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::from(10), U256::from(3), 100_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.state.insert(CONTRACT, Account::with_code(code.clone()));

        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::FailedDeposit, "{spec:?}");
        assert_eq!(executed.gas_used, 100_000);
        assert_eq!(executed.gas_refunded, 0);
        assert!(executed.logs.is_empty());
        assert!(executed.output.is_empty());
        let sender = Account { balance: U256::from(10), nonce: 1, ..Default::default() };
        assert_eq!(executed.state[&CALLER], sender);
        assert_eq!(executed.state[&CONTRACT].balance, U256::ZERO);
        assert_eq!(failed_deposit(&run), Some(DepositFailure::Halted));
    }
}

#[test]
fn reverted_deposit_is_not_a_failed_deposit() {
    // REVERT with one word of data.
    let code = bytes!("60aa60005260206000fd");
    for spec in OpSpecId::ALL {
        let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::from(10), U256::from(3), 100_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.state.insert(CONTRACT, Account::with_code(code.clone()));

        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::Revert, "{spec:?}");
        assert_eq!(executed.output, Bytes::from(U256::from(0xaa).to_be_bytes::<32>()));
        assert_eq!(executed.state[&CALLER].balance, U256::from(10));
        assert_eq!(failed_deposit(&run), None);
        // Before Regolith a deposit uses its whole gas limit.
        let uses_all_gas = !spec.is_enabled_in(OpSpecId::REGOLITH);
        assert_eq!(executed.gas_used == 100_000, uses_all_gas, "{spec:?}");
    }
}

#[test]
fn deposit_above_the_eip7825_gas_cap_is_accepted() {
    // Return the gas left.
    let code = bytes!("5a60005260206000f3");
    for spec in specs_from(OpSpecId::KARST) {
        let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::ZERO, U256::ZERO, 25_000_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.state.insert(CONTRACT, Account::with_code(code.clone()));

        let outcome = assert_parity(&scenario);
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::Success, "{spec:?}");
        // The whole limit is available to execution, not only the capped 2^24.
        let gas_left = U256::from_be_slice(&executed.output);
        assert_eq!(gas_left, U256::from(25_000_000 - 21_000 - 2));

        let mut scenario = funded(spec, eip1559(TxKind::Call(CONTRACT), 25_000_000, U256::ZERO));
        scenario.state.insert(CONTRACT, Account::with_code(code.clone()));
        assert_eq!(assert_parity(&scenario).invalid(), &Invalid::GasLimit, "{spec:?}");
    }
}

/// A transaction signed for another chain is rejected for its chain ID, while a legacy
/// transaction without a chain ID executes.
#[test]
fn transaction_of_another_chain_is_rejected() {
    let legacy = |chain_id| {
        OpTypedTx::Legacy(TxLegacy {
            chain_id,
            gas_price: 10,
            gas_limit: 21_000,
            to: TxKind::Call(TARGET),
            ..Default::default()
        })
    };
    for spec in OpSpecId::ALL {
        let OpTypedTx::Eip1559(mut other_chain) = eip1559(TxKind::Call(TARGET), 21_000, U256::ZERO)
        else {
            unreachable!("`eip1559` builds a type 2 transaction")
        };
        other_chain.chain_id = 11;
        for tx in [legacy(Some(11)), OpTypedTx::Eip1559(other_chain)] {
            let mut scenario = funded(spec, tx);
            scenario.encoded = encoded();
            assert_eq!(assert_parity(&scenario).invalid(), &Invalid::ChainId, "{spec:?}");
        }

        let mut scenario = funded(spec, legacy(None));
        scenario.encoded = encoded();
        assert_eq!(assert_parity(&scenario).executed().status, Status::Success, "{spec:?}");
    }
}

#[test]
fn deposit_above_the_block_gas_limit_is_accepted() {
    for spec in OpSpecId::ALL {
        let tx = deposit(CALLER, TxKind::Call(TARGET), U256::ZERO, U256::ZERO, 2_000_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.block.gas_limit = 1_000_000;
        assert_eq!(assert_parity(&scenario).executed().status, Status::Success, "{spec:?}");
    }
}

/// `op-revm` applies the calldata floor of EIP-7623 to deposits like to any transaction.
#[test]
fn calldata_floor_applies_to_a_deposit() {
    let deposit_with_calldata = |gas_limit| {
        OpTypedTx::Deposit(TxDeposit {
            from: CALLER,
            to: TxKind::Call(TARGET),
            gas_limit,
            input: vec![1; 1000].into(),
            ..Default::default()
        })
    };
    const INTRINSIC: u64 = 21_000 + 1000 * 16;
    const FLOOR: u64 = 21_000 + 1000 * 4 * 10;

    for spec in specs_from(OpSpecId::REGOLITH) {
        let has_floor = spec.is_enabled_in(OpSpecId::ISTHMUS);

        let scenario = Scenario::new(spec, CALLER, deposit_with_calldata(100_000));
        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        assert_eq!(outcome.executed().gas_used, if has_floor { FLOOR } else { INTRINSIC });

        // A gas limit between the intrinsic gas and the floor.
        let scenario = Scenario::new(spec, CALLER, deposit_with_calldata(50_000));
        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        if has_floor {
            assert_eq!(outcome.executed().status, Status::FailedDeposit, "{spec:?}");
            assert_eq!(outcome.executed().gas_used, 50_000);
            assert_eq!(failed_deposit(&run), Some(DepositFailure::GasLimitTooLow));
        } else {
            assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
            assert_eq!(outcome.executed().gas_used, INTRINSIC);
        }
    }
}

#[test]
fn deposit_below_intrinsic_gas_is_a_failed_deposit() {
    for spec in specs_from(OpSpecId::REGOLITH) {
        let tx = deposit(CALLER, TxKind::Call(TARGET), U256::from(10), U256::ZERO, 20_999);
        let scenario = Scenario::new(spec, CALLER, tx);
        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        assert_eq!(outcome.executed().status, Status::FailedDeposit, "{spec:?}");
        assert_eq!(outcome.executed().gas_used, 20_999);
        let sender = Account { balance: U256::from(10), nonce: 1, ..Default::default() };
        assert_eq!(outcome.executed().state, State::from([(CALLER, sender)]));
        assert_eq!(failed_deposit(&run), Some(DepositFailure::GasLimitTooLow));
    }
}

/// A failed deposit bumps the nonce of a sender that does not exist, and so creates it, also
/// without a mint.
#[test]
fn failed_deposit_creates_an_absent_sender() {
    for spec in OpSpecId::ALL {
        let is_regolith = spec.is_enabled_in(OpSpecId::REGOLITH);
        // Below the intrinsic gas, and a call of INVALID.
        for (gas_limit, halted) in [(20_999, false), (100_000, true)] {
            let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::ZERO, U256::ZERO, gas_limit);
            let mut scenario = Scenario::new(spec, CALLER, tx);
            scenario.state.insert(CONTRACT, Account::with_code(bytes!("fe")));

            let outcome = assert_parity(&scenario);
            let executed = outcome.executed();
            // Before Regolith a deposit that halts is no failed deposit, but it bumps the nonce
            // as well.
            let status = if halted && !is_regolith { Status::Halt } else { Status::FailedDeposit };
            assert_eq!(executed.status, status, "{spec:?} {gas_limit}");
            assert_eq!(executed.gas_used, gas_limit, "{spec:?}");
            let sender = Account { nonce: 1, ..Default::default() };
            assert_eq!(executed.state.get(&CALLER), Some(&sender), "{spec:?} {gas_limit}");
        }
    }
}

/// What a transaction records about an account that does not exist and that it only touches.
const ONLY_TOUCHED: Record =
    Record { existed: false, exists: false, touched: true, changed: false, wiped: false };

/// The accounts that a test of an account's [`Record`] starts from, each with the record of a
/// transaction that touches the account and writes nothing to it: an account that does not exist
/// stays out of the changes, an empty account is deleted (EIP-161), and any other is unchanged.
fn touched_accounts() -> [(Option<Account>, Record); 3] {
    let deleted = Record { existed: true, changed: true, wiped: true, ..ONLY_TOUCHED };
    let unchanged = Record { existed: true, exists: true, ..ONLY_TOUCHED };
    [
        (None, ONLY_TOUCHED),
        (Some(Account::default()), deleted),
        (Some(Account::with_balance(U256::from(1))), unchanged),
    ]
}

/// A deposit that mints nothing touches its sender and writes no balance. Before Regolith, a
/// creation whose value the sender cannot fund leaves the nonce as well, so that a sender that
/// does not exist is not created, and no deletion of it is recorded.
#[test]
fn deposit_without_mint_only_touches_a_sender_that_it_does_not_change() {
    let tx = deposit(CALLER, TxKind::Create, U256::ZERO, U256::from(5), 100_000);
    for spec in OpSpecId::ALL {
        for (sender, record) in touched_accounts() {
            let mut scenario = Scenario::new(spec, CALLER, tx.clone());
            scenario.state.extend(sender.clone().map(|sender| (CALLER, sender)));

            let outcome = assert_parity(&scenario);
            let executed = outcome.executed();
            let records = run_evm2_full(&scenario).records;
            if spec.is_enabled_in(OpSpecId::REGOLITH) {
                // The failed deposit bumps the nonce, which creates a sender that does not exist.
                assert_eq!(executed.status, Status::FailedDeposit, "{spec:?}");
                let after = Account { nonce: 1, ..sender.clone().unwrap_or_default() };
                assert_eq!(executed.state.get(&CALLER), Some(&after), "{spec:?}");
                let bumped = Record { exists: true, changed: true, wiped: false, ..record };
                assert_eq!(records[&CALLER], bumped, "{spec:?} {sender:?}");
            } else {
                assert_eq!(executed.status, Status::Halt, "{spec:?}");
                let after = sender.as_ref().filter(|sender| !sender.is_empty());
                assert_eq!(executed.state.get(&CALLER), after, "{spec:?}");
                assert_eq!(records[&CALLER], record, "{spec:?} {sender:?}");
            }
        }
    }
}

const SHA256: Address = Address::with_last_byte(2);
const RIPEMD160: Address = Address::with_last_byte(3);

const STOP: u8 = 0x00;
const INVALID: u8 = 0xfe;

/// An account that exists and is empty (EIP-161). Its storage slot is deleted with it.
fn empty_account() -> Account {
    Account { storage: [(U256::from(1), U256::from(1))].into(), ..Default::default() }
}

/// Code that calls `address` without value or input, and drops the result.
fn call_code(address: Address) -> Vec<u8> {
    // Five zero arguments, the address, the gas, CALL and POP.
    [&bytes!("6000600060006000600073")[..], address.as_slice(), &bytes!("61fffff150")].concat()
}

/// Code that calls `address` and then ends in the opcode `end`.
fn call_then(address: Address, end: u8) -> Bytes {
    [&call_code(address)[..], &[end]].concat().into()
}

/// A scenario for `tx` from [`CALLER`] in which `touched` is an empty account and [`CONTRACT`]
/// calls it and then ends in the opcode `end`.
fn touching_scenario(spec: OpSpecId, tx: OpTypedTx, touched: Address, end: u8) -> Scenario {
    let mut scenario = funded(spec, tx);
    scenario.state.insert(touched, empty_account());
    scenario.state.insert(CONTRACT, Account::with_code(call_then(touched, end)));
    scenario
}

/// A deposit that runs the precompile `to` out of gas, and one that has [`CONTRACT`] call an
/// account.
fn touching_deposits(to: Address) -> [OpTypedTx; 2] {
    [
        deposit(CALLER, TxKind::Call(to), U256::from(10), U256::ZERO, 21_050),
        deposit(CALLER, TxKind::Call(CONTRACT), U256::from(10), U256::ZERO, 200_000),
    ]
}

/// A call touches the RIPEMD-160 precompile for the rest of the transaction, also when the call
/// or a frame around it is reverted: Ethereum keeps this from a transaction of 2016 after which
/// the precompile's empty account was deleted although the call had run out of gas. A failed
/// deposit reverts every change of the deposit, and keeps this touch like any revert, so that an
/// empty account at the address is deleted.
#[test]
fn failed_deposit_keeps_the_touch_of_ripemd160() {
    for spec in specs_from(OpSpecId::REGOLITH) {
        for tx in touching_deposits(RIPEMD160) {
            let scenario = touching_scenario(spec, tx, RIPEMD160, INVALID);
            let outcome = assert_parity(&scenario);
            let executed = outcome.executed();
            assert_eq!(executed.status, Status::FailedDeposit, "{spec:?}");
            assert!(!executed.state.contains_key(&RIPEMD160), "{spec:?}");
            let sender =
                Account { balance: FUNDS + U256::from(10), nonce: 1, ..Default::default() };
            assert_eq!(executed.state[&CALLER], sender, "{spec:?}");
        }

        // The value that the precompile got before it ran out of gas is reverted, and the
        // account still empty.
        let tx = deposit(CALLER, TxKind::Call(RIPEMD160), U256::ZERO, U256::from(5), 21_050);
        let outcome = assert_parity(&touching_scenario(spec, tx, RIPEMD160, INVALID));
        assert_eq!(outcome.executed().status, Status::FailedDeposit, "{spec:?}");
        assert!(!outcome.executed().state.contains_key(&RIPEMD160), "{spec:?}");
        assert_eq!(balance(&outcome, CALLER), FUNDS, "{spec:?}");
    }
}

/// A failed deposit reverts the touch of any other account, so that an empty one stays.
#[test]
fn failed_deposit_drops_the_touch_of_other_accounts() {
    for spec in specs_from(OpSpecId::REGOLITH) {
        let [out_of_gas, halts] = touching_deposits(SHA256);
        for (tx, touched) in [(out_of_gas, SHA256), (halts.clone(), SHA256), (halts, TARGET)] {
            let outcome = assert_parity(&touching_scenario(spec, tx, touched, INVALID));
            let executed = outcome.executed();
            assert_eq!(executed.status, Status::FailedDeposit, "{spec:?} {touched}");
            assert_eq!(executed.state.get(&touched), Some(&empty_account()), "{spec:?} {touched}");
        }
    }
}

/// The touch of the RIPEMD-160 precompile outlasts the halt of any transaction, and no other
/// touch does.
#[test]
fn halted_transaction_keeps_the_touch_of_ripemd160_only() {
    let transactions = |to: Address| {
        [
            eip1559(TxKind::Call(to), 21_050, U256::ZERO),
            eip1559(TxKind::Call(CONTRACT), 200_000, U256::ZERO),
        ]
    };
    for spec in OpSpecId::ALL {
        for touched in [RIPEMD160, SHA256] {
            let mut txs = transactions(touched).to_vec();
            // Before Regolith a deposit that halts is no failed deposit.
            if !spec.is_enabled_in(OpSpecId::REGOLITH) {
                txs.extend(touching_deposits(touched));
            }
            for tx in txs {
                let outcome = assert_parity(&touching_scenario(spec, tx, touched, INVALID));
                let executed = outcome.executed();
                assert_eq!(executed.status, Status::Halt, "{spec:?} {touched}");
                let kept = (touched != RIPEMD160).then(empty_account);
                assert_eq!(executed.state.get(&touched), kept.as_ref(), "{spec:?} {touched}");
            }
        }
    }
}

/// A deposit that succeeds deletes every empty account that it touched.
#[test]
fn successful_deposit_deletes_the_empty_accounts_that_it_touched() {
    for spec in OpSpecId::ALL {
        for touched in [RIPEMD160, SHA256, TARGET] {
            let [_, calls] = touching_deposits(touched);
            let outcome = assert_parity(&touching_scenario(spec, calls, touched, STOP));
            assert_eq!(outcome.executed().status, Status::Success, "{spec:?} {touched}");
            assert!(!outcome.executed().state.contains_key(&touched), "{spec:?} {touched}");
        }
    }
}

/// A failed deposit of a sender at a precompile address ends like that of any sender: with the
/// mint and the nonce bump, which keep the account and its storage.
#[test]
fn failed_deposit_of_a_precompile_sender_keeps_its_mint_and_nonce() {
    for spec in specs_from(OpSpecId::REGOLITH) {
        for sender in [RIPEMD160, SHA256] {
            // Below the intrinsic gas, the sender's own precompile out of gas, and a call of
            // INVALID after a call of the sender.
            for (to, gas_limit) in [(TARGET, 20_999), (sender, 21_050), (CONTRACT, 200_000)] {
                for mint in [U256::ZERO, U256::from(10)] {
                    let tx = deposit(sender, TxKind::Call(to), mint, U256::ZERO, gas_limit);
                    let mut scenario = touching_scenario(spec, tx, sender, INVALID);
                    scenario.caller = sender;
                    let outcome = assert_parity(&scenario);
                    let executed = outcome.executed();
                    assert_eq!(executed.status, Status::FailedDeposit, "{spec:?} {sender} {to}");
                    let after = Account { balance: mint, nonce: 1, ..empty_account() };
                    assert_eq!(executed.state[&sender], after, "{spec:?} {sender} {to}");
                }
            }
        }
    }
}

/// A failed deposit reverts the creations and the self-destructs of the deposit with their value
/// transfers.
#[test]
fn failed_deposit_reverts_creations_and_selfdestructs() {
    let destructor = Address::repeat_byte(0xD4);
    // SELFDESTRUCT to `TARGET`.
    let destructor_code: Bytes = [&[0x73][..], TARGET.as_slice(), &[0xff]].concat().into();
    let code = |end: u8| -> Bytes {
        // After the call, CREATE with a value of 1 and no init code, and POP.
        [&call_code(destructor)[..], &bytes!("600060006001f050"), &[end]].concat().into()
    };
    for spec in specs_from(OpSpecId::REGOLITH) {
        let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::from(10), U256::from(3), 300_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        let destructor_account =
            Account { balance: U256::from(5), code: destructor_code.clone(), ..Default::default() };
        scenario.state.insert(destructor, destructor_account.clone());

        // The deposit that succeeds moves the balances, and creates an account.
        scenario.state.insert(CONTRACT, Account::with_code(code(STOP)));
        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        assert_eq!(balance(&outcome, TARGET), U256::from(5), "{spec:?}");
        assert_eq!(balance(&outcome, CONTRACT.create(0)), U256::from(1), "{spec:?}");

        scenario.state.insert(CONTRACT, Account::with_code(code(INVALID)));
        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::FailedDeposit, "{spec:?}");
        let sender = Account { balance: U256::from(10), nonce: 1, ..Default::default() };
        let state = State::from([
            (CALLER, sender),
            (CONTRACT, Account::with_code(code(INVALID))),
            (destructor, destructor_account),
        ]);
        assert_eq!(outcome.executed().state, state, "{spec:?}");
    }
}

/// The state of a failed deposit names the accounts that the deposit loaded, each with what it
/// was before the deposit: the sender, an account that the deposit read and did not change, and
/// the RIPEMD-160 precompile that it touched.
#[test]
fn failed_deposit_state_holds_the_accounts_that_it_loaded() {
    let nonce_and_balance =
        |info: Option<&AccountInfo>| info.map(|info| (info.nonce, info.balance));
    for spec in specs_from(OpSpecId::REGOLITH) {
        // Below the intrinsic gas, and a call of INVALID after a call of the precompile.
        for (gas_limit, executes) in [(20_999, false), (200_000, true)] {
            let mut db = InMemoryDB::default();
            let sender = AccountInfo { nonce: 7, balance: U256::from(5), ..Default::default() };
            db.insert_account_info(&CALLER, sender);
            db.insert_account_info(&RIPEMD160, AccountInfo::default());
            let code = Bytecode::new_raw(call_then(RIPEMD160, INVALID));
            let contract =
                AccountInfo { code_hash: code.hash_slow(), code: Some(code), ..Default::default() };
            db.insert_account_info(&CONTRACT, contract);

            let tx = TxDeposit {
                from: CALLER,
                to: TxKind::Call(CONTRACT),
                mint: U256::from(10),
                gas_limit,
                ..Default::default()
            };
            let block =
                BlockEnv::<OpEvmTypes> { gas_limit: U256::from(30_000_000), ..Default::default() };
            let mut evm = op_evm(OpVersion::new(spec, 10), block, &mut db, op_precompiles);
            let tx = Recovered::new_unchecked(OpTx::from(tx), CALLER);
            let executed = evm.transact(&tx).unwrap().detach();
            assert!(executed.result.ext.failed_deposit.is_some(), "{spec:?}");

            let state = &executed.pending_state;
            let sender = state.account_changes_for(&CALLER).unwrap();
            assert_eq!(nonce_and_balance(sender.original), Some((7, U256::from(5))), "{spec:?}");
            assert_eq!(nonce_and_balance(sender.current), Some((8, U256::from(15))), "{spec:?}");

            let contract = state.account_changes_for(&CONTRACT);
            let precompile = state.account_changes_for(&RIPEMD160);
            if !executes {
                assert!(contract.is_none() && precompile.is_none(), "{spec:?}");
                continue;
            }
            assert!(!contract.unwrap().is_changed(), "{spec:?}");
            let precompile = precompile.unwrap();
            assert!(precompile.touched && precompile.current.is_none(), "{spec:?}");
        }
    }
}

/// A deposit creates its contract at the address of the sender and its nonce before the deposit.
#[test]
fn creation_deposit_address_derives_from_the_sender_nonce() {
    // Return the code 0x01.
    let init_code = bytes!("600160005360016000f3");
    for spec in OpSpecId::ALL {
        let tx = OpTypedTx::Deposit(TxDeposit {
            from: CALLER,
            to: TxKind::Create,
            mint: U256::from(10),
            gas_limit: 100_000,
            input: init_code.clone(),
            ..Default::default()
        });
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.state.insert(CALLER, Account { nonce: 7, ..Default::default() });

        let outcome = assert_parity(&scenario);
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::Success, "{spec:?}");
        let created = CALLER.create(7);
        assert_eq!(executed.created, Some(created), "{spec:?}");
        let sender = Account { balance: U256::from(10), nonce: 8, ..Default::default() };
        let contract = Account { nonce: 1, code: bytes!("01"), ..Default::default() };
        assert_eq!(executed.state, State::from([(CALLER, sender), (created, contract)]));
    }
}

/// No init code size check is performed on a deposit: L1 constrains its size. The init code is
/// still metered.
///
/// <https://specs.optimism.io/protocol/deposits.html#execution>
#[test]
fn deposit_creation_is_exempt_from_the_init_code_size_limit() {
    const INIT_CODE_SIZE: u64 = 49_153;
    for spec in specs_from(OpSpecId::CANYON) {
        let tx = OpTypedTx::Deposit(TxDeposit {
            from: CALLER,
            to: TxKind::Create,
            mint: U256::from(10),
            gas_limit: 2_000_000,
            // One byte over the limit. The init code stops at once.
            input: vec![0; INIT_CODE_SIZE as usize].into(),
            ..Default::default()
        });
        let scenario = Scenario::new(spec, CALLER, tx);

        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::Success, "{spec:?}");
        let created = executed.created.expect("the deposit creates a contract");
        assert_eq!(executed.state[&created].nonce, 1);
        assert_eq!(failed_deposit(&run), None);
        let gas_used = if spec.is_enabled_in(OpSpecId::ISTHMUS) {
            // The calldata floor.
            21_000 + INIT_CODE_SIZE * 10
        } else {
            53_000 + INIT_CODE_SIZE * 4 + INIT_CODE_SIZE.div_ceil(32) * 2
        };
        assert_eq!(executed.gas_used, gas_used, "{spec:?}");

        // Any other transaction with this init code is invalid.
        let mut tx = eip1559(TxKind::Create, 2_000_000, U256::ZERO);
        let OpTypedTx::Eip1559(inner) = &mut tx else { unreachable!() };
        inner.input = vec![0; INIT_CODE_SIZE as usize].into();
        assert_eq!(assert_parity(&funded(spec, tx)).invalid(), &Invalid::InitCodeSize, "{spec:?}");
    }
}

#[test]
fn pre_regolith_system_deposit_below_intrinsic_gas_uses_no_gas() {
    let tx = OpTypedTx::Deposit(TxDeposit {
        from: CALLER,
        to: TxKind::Call(TARGET),
        mint: U256::from(10),
        gas_limit: 20_999,
        is_system_transaction: true,
        ..Default::default()
    });
    let scenario = Scenario::new(OpSpecId::BEDROCK, CALLER, tx);
    let outcome = assert_parity(&scenario);
    assert_eq!(outcome.executed().status, Status::FailedDeposit);
    assert_eq!(outcome.executed().gas_used, 0);
    let sender = Account { balance: U256::from(10), nonce: 1, ..Default::default() };
    assert_eq!(outcome.executed().state, State::from([(CALLER, sender)]));
}

#[test]
fn deposit_sender_is_warm() {
    // BALANCE of the origin, then return the gas left.
    let code = bytes!("3231505a60005260206000f3");
    for spec in OpSpecId::ALL {
        let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::ZERO, U256::ZERO, 100_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.state.insert(CONTRACT, Account::with_code(code.clone()));
        let outcome = assert_parity(&scenario);
        let gas_left = U256::from_be_slice(&outcome.executed().output);
        // ORIGIN, a warm BALANCE, POP and GAS.
        assert_eq!(gas_left, U256::from(100_000 - 21_000 - 2 - 100 - 2 - 2), "{spec:?}");
    }
}

const WARM_BALANCE: u64 = 100;
const COLD_BALANCE: u64 = 2600;

/// Code that returns the gas cost of a BALANCE of `address`, with the PUSH20, POP and GAS around
/// it.
fn balance_cost_code(address: Address) -> Bytes {
    [&bytes!("5a73")[..], address.as_slice(), &bytes!("31505a900360005260206000f3")].concat().into()
}

/// The gas cost of a BALANCE of `address` in a deposit to a contract.
fn balance_cost_in_deposit(spec: OpSpecId, address: Address) -> u64 {
    let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::ZERO, U256::ZERO, 100_000);
    let mut scenario = Scenario::new(spec, CALLER, tx);
    scenario.state.insert(CONTRACT, Account::with_code(balance_cost_code(address)));
    let outcome = assert_parity(&scenario);
    assert_eq!(outcome.executed().status, Status::Success, "{spec:?} {address}");
    // PUSH20, POP and GAS.
    u64::try_from(U256::from_be_slice(&outcome.executed().output)).unwrap() - 3 - 2 - 2
}

/// The coinbase is warm from Canyon (EIP-3651), in a deposit too.
#[test]
fn deposit_coinbase_is_warm_from_canyon() {
    let coinbase = Block::default().beneficiary;
    for spec in OpSpecId::ALL {
        let cost = if spec.is_enabled_in(OpSpecId::CANYON) { WARM_BALANCE } else { COLD_BALANCE };
        assert_eq!(balance_cost_in_deposit(spec, coinbase), cost, "{spec:?}");
    }
}

#[test]
fn deposit_target_is_warm() {
    for spec in OpSpecId::ALL {
        assert_eq!(balance_cost_in_deposit(spec, CONTRACT), WARM_BALANCE, "{spec:?}");

        // The init code of a creation deposit returns the cost of a BALANCE of its own address,
        // with the ADDRESS, POP and GAS around it, as the contract code.
        let init_code = bytes!("5a3031505a900360005260206000f3");
        let tx = OpTypedTx::Deposit(TxDeposit {
            from: CALLER,
            to: TxKind::Create,
            gas_limit: 200_000,
            input: init_code,
            ..Default::default()
        });
        let outcome = assert_parity(&Scenario::new(spec, CALLER, tx));
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::Success, "{spec:?}");
        let code = &executed.state[&executed.created.unwrap()].code;
        let cost = U256::from_be_slice(code);
        assert_eq!(cost, U256::from(2 + WARM_BALANCE + 2 + 2), "{spec:?}");
    }
}

/// The precompiles of a fork are warm in a deposit, and an address that is not one is cold.
#[test]
fn deposit_precompiles_are_warm() {
    let precompile = |number: u64| Address::from_word(B256::from(U256::from(number)));
    // Each address with the first fork that has a precompile at it.
    let precompiles = [
        (precompile(0x01), Some(OpSpecId::BEDROCK)),
        // Point evaluation.
        (precompile(0x0a), Some(OpSpecId::ECOTONE)),
        // The first and the last BLS12-381 precompile.
        (precompile(0x0b), Some(OpSpecId::ISTHMUS)),
        (precompile(0x11), Some(OpSpecId::ISTHMUS)),
        (precompile(0x12), None),
        // P256VERIFY.
        (precompile(0x100), Some(OpSpecId::FJORD)),
    ];
    for spec in OpSpecId::ALL {
        for (address, fork) in precompiles {
            let is_precompile = fork.is_some_and(|fork| spec.is_enabled_in(fork));
            let cost = if is_precompile { WARM_BALANCE } else { COLD_BALANCE };
            assert_eq!(balance_cost_in_deposit(spec, address), cost, "{spec:?} {address}");
        }
    }
}

/// Without the balance check a deposit's sender is topped up to the value, like any sender.
#[test]
fn without_balance_check_a_deposit_sender_is_topped_up_to_the_value() {
    for spec in OpSpecId::ALL {
        let tx = deposit(CALLER, TxKind::Call(TARGET), U256::from(10), U256::from(100), 100_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.checks.balance = false;
        // Also without the fee charge, where no other sender is topped up.
        for fee_charge in [true, false] {
            scenario.checks.fee_charge = fee_charge;
            let outcome = assert_parity(&scenario);
            assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
            assert_eq!(balance(&outcome, TARGET), U256::from(100));
            assert_eq!(balance(&outcome, CALLER), U256::ZERO);
        }
    }
}

#[test]
fn eip7702_is_rejected_before_isthmus_and_accepted_from_it() {
    let tx = || {
        let authorization = Authorization { chain_id: U256::from(10), address: CONTRACT, nonce: 0 };
        let signature = Signature::new(U256::from(1), U256::from(1), false);
        let tx = TxEip7702 {
            chain_id: 10,
            gas_limit: 100_000,
            max_fee_per_gas: 10,
            to: TARGET,
            authorization_list: vec![authorization.into_signed(signature)],
            ..Default::default()
        };
        OpTypedTx::Eip7702(LazyTxEip7702::from_cached_recovered_authorizations(
            tx,
            vec![Some(AUTHORITY)],
        ))
    };

    for spec in specs_before(OpSpecId::ISTHMUS) {
        assert_eq!(assert_parity(&funded(spec, tx())).invalid(), &Invalid::TxType, "{spec:?}");
    }
    for spec in specs_from(OpSpecId::ISTHMUS) {
        let outcome = assert_parity(&funded(spec, tx()));
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        let delegation = [&[0xef, 0x01, 0x00][..], CONTRACT.as_slice()].concat();
        let authority = Account { nonce: 1, code: delegation.into(), ..Default::default() };
        assert_eq!(outcome.executed().state[&AUTHORITY], authority);
    }
}

/// From Regolith `op-revm` does not reject a system deposit: it is a failed deposit.
#[test]
fn system_deposit_from_regolith_is_a_failed_deposit() {
    let tx = || {
        OpTypedTx::Deposit(TxDeposit {
            from: CALLER,
            to: TxKind::Call(TARGET),
            mint: U256::from(10),
            gas_limit: 100_000,
            is_system_transaction: true,
            ..Default::default()
        })
    };
    for spec in specs_from(OpSpecId::REGOLITH) {
        let scenario = Scenario::new(spec, CALLER, tx());
        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        assert_eq!(outcome.executed().status, Status::FailedDeposit, "{spec:?}");
        assert_eq!(outcome.executed().gas_used, 100_000);
        let sender = Account { balance: U256::from(10), nonce: 1, ..Default::default() };
        assert_eq!(outcome.executed().state, State::from([(CALLER, sender)]));
        assert_eq!(failed_deposit(&run), Some(DepositFailure::SystemTxPostRegolith));
    }
}

/// `op-revm`, the oracle, reports the gas limit of a system transaction that fails, where the
/// specification text has a system transaction before Regolith always report 0 gas:
/// <https://specs.optimism.io/protocol/deposits.html#execution>.
#[test]
fn pre_regolith_deposit_gas_accounting() {
    // Clear slot 1, which is refunded.
    let clear = bytes!("6000600155");
    let revert = bytes!("60006000fd");
    let contract = |code: &Bytes| Account {
        code: code.clone(),
        storage: [(U256::from(1), U256::from(1))].into(),
        ..Default::default()
    };
    let run = |spec, code: &Bytes, is_system_transaction| {
        let tx = OpTypedTx::Deposit(TxDeposit {
            from: CALLER,
            to: TxKind::Call(CONTRACT),
            gas_limit: 100_000,
            is_system_transaction,
            ..Default::default()
        });
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.state.insert(CONTRACT, contract(code));
        assert_parity(&scenario)
    };

    // A deposit uses its whole gas limit and gets no refund.
    let outcome = run(OpSpecId::BEDROCK, &clear, false);
    assert_eq!(outcome.executed().status, Status::Success);
    assert_eq!((outcome.executed().gas_used, outcome.executed().gas_refunded), (100_000, 0));
    let outcome = run(OpSpecId::BEDROCK, &revert, false);
    assert_eq!(outcome.executed().status, Status::Revert);
    assert_eq!(outcome.executed().gas_used, 100_000);

    // A system transaction uses no gas, unless it fails.
    let outcome = run(OpSpecId::BEDROCK, &clear, true);
    assert_eq!(outcome.executed().status, Status::Success);
    assert_eq!((outcome.executed().gas_used, outcome.executed().gas_refunded), (0, 0));
    let outcome = run(OpSpecId::BEDROCK, &revert, true);
    assert_eq!(outcome.executed().status, Status::Revert);
    assert_eq!(outcome.executed().gas_used, 100_000);

    // From Regolith a deposit uses gas like any transaction.
    let outcome = run(OpSpecId::REGOLITH, &clear, false);
    assert_eq!(outcome.executed().status, Status::Success);
    assert_eq!(outcome.executed().gas_refunded, 4800);
    assert_eq!(outcome.executed().gas_used, 21_000 + 5006 - 4800);
}

/// Before Regolith a system transaction that halts is no failed deposit: it keeps the mint and
/// the nonce bump of its execution, and reports its gas limit, like one that reverts.
#[test]
fn pre_regolith_system_deposit_that_halts_uses_its_gas_limit() {
    // INVALID, and a loop that runs out of gas.
    for code in [bytes!("fe"), bytes!("5b600056")] {
        let tx = OpTypedTx::Deposit(TxDeposit {
            from: CALLER,
            to: TxKind::Call(CONTRACT),
            mint: U256::from(10),
            gas_limit: 100_000,
            is_system_transaction: true,
            ..Default::default()
        });
        let mut scenario = Scenario::new(OpSpecId::BEDROCK, CALLER, tx);
        scenario.state.insert(CONTRACT, Account::with_code(code.clone()));

        let run = assert_parity_run(&scenario);
        let outcome = &run.outcome;
        let executed = outcome.executed();
        assert_eq!(executed.status, Status::Halt, "{code}");
        assert_eq!((executed.gas_used, executed.gas_refunded), (100_000, 0), "{code}");
        let sender = Account { balance: U256::from(10), nonce: 1, ..Default::default() };
        let contract = Account::with_code(code.clone());
        assert_eq!(executed.state, State::from([(CALLER, sender), (CONTRACT, contract)]));
        assert_eq!(failed_deposit(&run), None);
    }
}

/// Sets the operator fee scalar and constant of the `L1Block` contract.
fn set_operator_fee(scenario: &mut Scenario, scalar: u32, constant: u64) {
    let slot = (U256::from(scalar) << 64) | U256::from(constant);
    scenario.set_l1_block_slot(U256::from(8), slot);
}

#[test]
fn operator_fee_is_charged_for_the_gas_used() {
    const GAS_LIMIT: u64 = 100_000;
    const GAS_USED: u64 = 21_000;
    for spec in specs_from(OpSpecId::ISTHMUS) {
        let operator_fee = |gas: u64| {
            if spec.is_enabled_in(OpSpecId::JOVIAN) {
                U256::from(gas * 2_000_000 * 100 + 500)
            } else {
                U256::from(gas * 2_000_000 / 1_000_000 + 500)
            }
        };
        let mut scenario = funded(spec, eip1559(TxKind::Call(TARGET), GAS_LIMIT, U256::ZERO));
        scenario.encoded = encoded();
        set_operator_fee(&mut scenario, 2_000_000, 500);

        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().gas_used, GAS_USED, "{spec:?}");
        // The gas price is the base fee of 7 plus the tip of 2.
        let gas_fee = U256::from(GAS_USED * 9);
        assert_eq!(balance(&outcome, CALLER), FUNDS - gas_fee - operator_fee(GAS_USED));
        assert_eq!(balance(&outcome, OPERATOR_FEE_RECIPIENT), operator_fee(GAS_USED));
        assert_eq!(balance(&outcome, BASE_FEE_RECIPIENT), U256::from(GAS_USED * 7));
        assert_eq!(balance(&outcome, scenario.block.beneficiary), U256::from(GAS_USED * 2));

        let result = run_evm2_full(&scenario).result.unwrap();
        assert_eq!(result.ext.operator_fee, operator_fee(GAS_USED));
        assert_eq!(result.ext.l1_fee, U256::ZERO);

        // A sender who can pay for the gas used but not for the gas limit is rejected.
        let max_gas_fee = U256::from(GAS_LIMIT * 10);
        scenario.state.insert(
            CALLER,
            Account::with_balance(max_gas_fee + operator_fee(GAS_LIMIT) - U256::from(1)),
        );
        assert_eq!(assert_parity(&scenario).invalid(), &Invalid::Funds, "{spec:?}");
    }
}

/// A transaction without an encoding is not charged an operator fee, but `op-revm` still
/// refunds it the fee of its unused gas: <https://github.com/ethereum-optimism/optimism/issues/23213>.
#[test]
fn operator_fee_refund_of_an_empty_encoding() {
    const GAS_LIMIT: u64 = 100_000;
    const GAS_USED: u64 = 21_000;
    for spec in specs_from(OpSpecId::ISTHMUS) {
        let multiplier = if spec.is_enabled_in(OpSpecId::JOVIAN) { 200_000_000 } else { 2 };
        let mut scenario = funded(spec, eip1559(TxKind::Call(TARGET), GAS_LIMIT, U256::ZERO));
        set_operator_fee(&mut scenario, 2_000_000, 500);

        let outcome = assert_parity(&scenario);
        let gas_fee = U256::from(GAS_USED * 9);
        let refund = U256::from((GAS_LIMIT - GAS_USED) * multiplier);
        assert_eq!(balance(&outcome, CALLER), FUNDS - gas_fee + refund, "{spec:?}");
        assert_eq!(balance(&outcome, OPERATOR_FEE_RECIPIENT), U256::ZERO);
    }
}

#[test]
fn sender_who_can_pay_gas_but_not_the_l1_fee_is_rejected() {
    const GAS_LIMIT: u64 = 50_000;
    for spec in OpSpecId::ALL {
        let value = U256::from(1000);
        let mut scenario = funded(spec, eip1559(TxKind::Call(TARGET), GAS_LIMIT, value));
        scenario.encoded = encoded();
        // The base fee, and the Bedrock and Ecotone scalars.
        scenario.set_l1_block_slot(U256::from(1), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(6), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(3), U256::from(1_000_000) << 96);
        let l1_fee = l1_block_info(&scenario).calculate_tx_l1_cost(&scenario.encoded, spec);
        assert!(!l1_fee.is_zero(), "{spec:?}");
        let max_gas_fee = U256::from(GAS_LIMIT * 10);

        // Enough for the gas and the value, not for the L1 fee on top.
        for shortfall in [l1_fee, U256::from(1)] {
            let funds = max_gas_fee + value + l1_fee - shortfall;
            scenario.state.insert(CALLER, Account::with_balance(funds));
            assert_eq!(assert_parity(&scenario).invalid(), &Invalid::Funds, "{spec:?}");
            let error = run_evm2_full(&scenario).error.unwrap();
            assert!(matches!(error, HandlerError::InsufficientFunds { .. }), "{error:?}");
        }

        let funds = max_gas_fee + value + l1_fee;
        scenario.state.insert(CALLER, Account::with_balance(funds));
        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        assert_eq!(balance(&outcome, L1_FEE_RECIPIENT), l1_fee);
        let gas_fee = U256::from(outcome.executed().gas_used * 9);
        assert_eq!(balance(&outcome, CALLER), funds - value - l1_fee - gas_fee);
        assert_eq!(run_evm2_full(&scenario).result.unwrap().ext.l1_fee, l1_fee);
    }
}

#[test]
fn l1_fee_of_the_bedrock_formula() {
    let mut scenario =
        funded(OpSpecId::REGOLITH, eip1559(TxKind::Call(TARGET), 50_000, U256::ZERO));
    // Ten non-zero bytes: 160 data gas.
    scenario.encoded = vec![2; 10].into();
    scenario.set_l1_block_slot(U256::from(1), U256::from(1_000_000));
    scenario.set_l1_block_slot(U256::from(5), U256::from(100));
    scenario.set_l1_block_slot(U256::from(6), U256::from(1_000_000));
    let outcome = assert_parity(&scenario);
    assert_eq!(balance(&outcome, L1_FEE_RECIPIENT), U256::from((160 + 100) * 1_000_000));
}

#[test]
fn deposit_pays_no_fees() {
    for spec in OpSpecId::ALL {
        let tx = deposit(CALLER, TxKind::Call(TARGET), U256::from(10), U256::from(4), 100_000);
        let mut scenario = Scenario::new(spec, CALLER, tx);
        scenario.block.basefee = 1000;
        scenario.encoded = encoded();
        scenario.set_l1_block_slot(U256::from(1), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(6), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(3), U256::from(1_000_000) << 96);
        set_operator_fee(&mut scenario, 2_000_000, 500);

        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        assert_eq!(balance(&outcome, CALLER), U256::from(6));
        assert_eq!(balance(&outcome, TARGET), U256::from(4));
        for vault in [L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT] {
            assert!(!outcome.executed().state.contains_key(&vault), "{spec:?}");
        }
        let ext = run_evm2_full(&scenario).result.unwrap().ext;
        assert_eq!((ext.l1_fee, ext.operator_fee), (U256::ZERO, U256::ZERO), "{spec:?}");

        // Nor does a failed deposit.
        let OpTypedTx::Deposit(tx) = &mut scenario.tx else { unreachable!() };
        tx.gas_limit = 20_999;
        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::FailedDeposit, "{spec:?}");
        for vault in [L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT] {
            assert!(!outcome.executed().state.contains_key(&vault), "{spec:?}");
        }
        let ext = run_evm2_full(&scenario).result.unwrap().ext;
        assert_eq!((ext.l1_fee, ext.operator_fee), (U256::ZERO, U256::ZERO), "{spec:?}");
    }
}

/// The `L1Block` contract is read without the transaction's access to it: it stays cold.
#[test]
fn l1_block_read_does_not_warm_the_contract() {
    // BALANCE of the `L1Block` contract, then return the gas left.
    let code =
        [&[0x73][..], L1_BLOCK_CONTRACT.as_slice(), &bytes!("31505a60005260206000f3")].concat();
    for spec in OpSpecId::ALL {
        let mut scenario = funded(spec, eip1559(TxKind::Call(CONTRACT), 100_000, U256::ZERO));
        scenario.encoded = encoded();
        scenario.state.insert(CONTRACT, Account::with_code(code.clone()));
        scenario.set_l1_block_slot(U256::from(1), U256::from(1_000_000));

        let outcome = assert_parity(&scenario);
        let gas_left = U256::from_be_slice(&outcome.executed().output);
        // PUSH20, a cold BALANCE, POP and GAS.
        assert_eq!(gas_left, U256::from(100_000 - 21_000 - 3 - 2600 - 2 - 2), "{spec:?}");
    }
}

/// A fee vault whose balance would overflow keeps its balance.
#[test]
fn fee_vault_credit_that_overflows_is_dropped() {
    let mut scenario = funded(OpSpecId::JOVIAN, eip1559(TxKind::Call(TARGET), 50_000, U256::ZERO));
    scenario.state.insert(BASE_FEE_RECIPIENT, Account::with_balance(U256::MAX));
    let outcome = assert_parity(&scenario);
    assert_eq!(outcome.executed().status, Status::Success);
    assert_eq!(balance(&outcome, BASE_FEE_RECIPIENT), U256::MAX);
}

/// A credit of nothing touches its recipient and writes no balance, so that a recipient that does
/// not exist is not created, and no deletion of it is recorded.
#[test]
fn credit_of_nothing_only_touches_the_recipient() {
    let beneficiary = Block::default().beneficiary;
    let recipients = [beneficiary, L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT];
    // Without a base fee, a tip and L1 fee parameters, every fee is zero.
    let tx = OpTypedTx::Eip1559(TxEip1559 {
        chain_id: 10,
        gas_limit: 50_000,
        to: TxKind::Call(TARGET),
        ..Default::default()
    });
    for spec in OpSpecId::ALL {
        for (recipient, record) in touched_accounts() {
            let mut scenario = Scenario::new(spec, CALLER, tx.clone());
            for address in recipients {
                scenario.state.extend(recipient.clone().map(|recipient| (address, recipient)));
            }

            let outcome = assert_parity(&scenario);
            let executed = outcome.executed();
            assert_eq!(executed.status, Status::Success, "{spec:?}");
            let records = run_evm2_full(&scenario).records;
            let after = recipient.as_ref().filter(|recipient| !recipient.is_empty());
            for address in recipients {
                assert_eq!(executed.state.get(&address), after, "{spec:?} {address}");
                assert_eq!(records[&address], record, "{spec:?} {address} {recipient:?}");
            }
        }
    }
}

#[test]
fn unfunded_sender_executes_without_fee_charge() {
    for spec in OpSpecId::ALL {
        let mut scenario =
            Scenario::new(spec, CALLER, eip1559(TxKind::Call(TARGET), 50_000, U256::ZERO));
        scenario.block.basefee = 7;
        scenario.encoded = encoded();
        scenario.set_l1_block_slot(U256::from(1), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(6), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(3), U256::from(1_000_000) << 96);
        scenario.checks.balance = false;
        scenario.checks.fee_charge = false;

        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        assert_eq!(balance(&outcome, CALLER), U256::ZERO);
        // The vaults are credited although the sender paid nothing.
        assert_eq!(balance(&outcome, BASE_FEE_RECIPIENT), U256::from(21_000 * 7));
        assert!(!balance(&outcome, L1_FEE_RECIPIENT).is_zero());
    }
}

#[test]
fn without_balance_check_the_sender_is_topped_up_to_the_value_but_must_pay_op_fees() {
    for spec in OpSpecId::ALL {
        let value = U256::from(1000);
        let mut scenario =
            Scenario::new(spec, CALLER, eip1559(TxKind::Call(TARGET), 50_000, value));
        scenario.block.basefee = 7;
        scenario.checks.balance = false;

        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        assert_eq!(balance(&outcome, TARGET), value);

        scenario.encoded = encoded();
        scenario.set_l1_block_slot(U256::from(1), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(6), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(3), U256::from(1_000_000) << 96);
        assert_eq!(assert_parity(&scenario).invalid(), &Invalid::Funds, "{spec:?}");
    }
}

/// A post-exec transaction succeeds without executing anything, so that a replay of the
/// transactions of a block does not stop at it. `op-revm` has no rule for its type but that it
/// has no DA footprint, and rejects the transaction that its gas limit of zero makes:
/// `alloy-op-evm` answers for the transaction before `op-revm` sees it.
#[test]
fn post_exec_transaction_executes_nothing() {
    let tx = build_post_exec_tx(100, vec![SDMGasEntry { index: 1, gas_refund: 77 }]);
    let encoded = alloy_eips::Encodable2718::encoded_2718(&tx);
    assert_eq!(encoded[0], POST_EXEC_TX_TYPE_ID);
    assert_eq!(encoded_tx_da_footprint(&encoded, 400), 0);
    assert_eq!(op_revm::transaction::encoded_tx_da_footprint(&encoded, 400), 0);

    for spec in OpSpecId::ALL {
        let mut scenario = funded(spec, OpTypedTx::PostExec(tx.clone()));
        scenario.caller = Address::ZERO;
        scenario.encoded = encoded.clone().into();

        let run = run_evm2_full(&scenario);

        let executed = run.outcome.executed();
        assert_eq!(executed.status, Status::Success, "{spec:?}");
        assert_eq!((executed.gas_used, executed.gas_spent), (0, 0), "{spec:?}");
        assert!(executed.logs.is_empty() && executed.output.is_empty(), "{spec:?}");
        assert_eq!(executed.state, scenario.state, "{spec:?}");
        assert_eq!(run.result.unwrap().ext, Default::default(), "{spec:?}");
        assert!(matches!(run_revm(&scenario), Outcome::Invalid(_)), "{spec:?}");
    }
}

/// A transfer of `value` with a gas limit of 2^20 and the fee cap `max_fee_per_gas`.
fn transfer_with_fee_cap(legacy: bool, max_fee_per_gas: u128, value: U256) -> OpTypedTx {
    let (to, gas_limit) = (TxKind::Call(TARGET), 1 << 20);
    if legacy {
        let chain_id = Some(10);
        let gas_price = max_fee_per_gas;
        return OpTypedTx::Legacy(TxLegacy {
            chain_id,
            gas_limit,
            gas_price,
            to,
            value,
            ..Default::default()
        });
    }
    OpTypedTx::Eip1559(TxEip1559 {
        chain_id: 10,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas: 2,
        to,
        value,
        ..Default::default()
    })
}

/// A transaction whose gas limit times its fee cap does not fit in 128 bits is invalid, whatever
/// its sender holds: `op-revm` computes that product in 128 bits.
#[test]
fn payment_above_128_bits_is_invalid() {
    for spec in OpSpecId::ALL {
        for legacy in [false, true] {
            // The largest fee cap whose product with the gas limit fits.
            let fee_cap = (1 << 108) - 1;
            let mut scenario = funded(spec, transfer_with_fee_cap(legacy, fee_cap, U256::ZERO));
            scenario.state.insert(CALLER, Account::with_balance(U256::MAX >> 1));
            let outcome = assert_parity(&scenario);
            assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");

            scenario.tx = transfer_with_fee_cap(legacy, fee_cap + 1, U256::ZERO);
            assert_eq!(assert_parity(&scenario).invalid(), &Invalid::PaymentOverflow, "{spec:?}");
        }
    }
}

/// A transaction whose gas fee and value together do not fit in 256 bits is invalid, also for a
/// sender with the largest balance.
#[test]
fn payment_and_value_above_256_bits_is_invalid() {
    for spec in OpSpecId::ALL {
        let mut scenario = funded(spec, transfer_with_fee_cap(false, 10, U256::MAX));
        scenario.state.insert(CALLER, Account::with_balance(U256::MAX));

        assert_eq!(assert_parity(&scenario).invalid(), &Invalid::PaymentOverflow, "{spec:?}");
    }
}

/// Without the balance check the payment is the gas limit times the gas price that the
/// transaction pays, not times its fee cap. `op-revm` panics on a payment that does not fit in
/// 128 bits then, where `op-evm2` rejects the transaction.
#[test]
fn payment_without_balance_check_counts_the_gas_price() {
    for spec in OpSpecId::ALL {
        // The gas price is the base fee of 7 plus the tip of 2.
        let mut scenario = funded(spec, transfer_with_fee_cap(false, 1 << 108, U256::ZERO));
        scenario.checks.balance = false;
        let outcome = assert_parity(&scenario);
        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");

        scenario.tx = transfer_with_fee_cap(true, 1 << 108, U256::ZERO);
        let error = run_evm2_full(&scenario).error.expect("the transaction is invalid");
        assert!(error.external_ref::<PaymentOverflow>().is_some(), "{spec:?}: {error:?}");
        let revm = std::panic::catch_unwind(|| run_revm(&scenario));
        assert!(revm.is_err(), "{spec:?}: {revm:?}");
    }
}

/// A fee that would take the balance of its recipient above 256 bits is not credited.
#[test]
fn fee_above_256_bits_is_not_credited() {
    for spec in OpSpecId::ALL {
        let mut scenario = funded(spec, eip1559(TxKind::Call(TARGET), 100_000, U256::ZERO));
        let recipients = [scenario.block.beneficiary, BASE_FEE_RECIPIENT];
        for recipient in recipients {
            scenario.state.insert(recipient, Account::with_balance(U256::MAX));
        }

        let outcome = assert_parity(&scenario);

        assert_eq!(outcome.executed().status, Status::Success, "{spec:?}");
        for recipient in recipients {
            assert_eq!(balance(&outcome, recipient), U256::MAX, "{spec:?}");
        }
    }
}

/// Known difference: a transfer that would take the balance of its recipient above 256 bits
/// halts the call in `op-revm`, while `evm2` caps the balance and goes on. It takes more wei
/// in the state than fit in 256 bits.
#[test]
fn transfer_above_256_bits_caps_the_balance() {
    for spec in OpSpecId::ALL {
        let value = U256::from(5);
        let mut scenario = funded(spec, eip1559(TxKind::Call(TARGET), 100_000, value));
        scenario.state.insert(TARGET, Account::with_balance(U256::MAX - U256::from(2)));

        let revm = run_revm(&scenario);
        let evm2 = run_evm2_full(&scenario).outcome;

        assert_eq!(revm.executed().status, Status::Halt, "{spec:?}");
        assert_eq!(balance(&revm, TARGET), U256::MAX - U256::from(2), "{spec:?}");
        assert_eq!(evm2.executed().status, Status::Success, "{spec:?}");
        assert_eq!(balance(&evm2, TARGET), U256::MAX, "{spec:?}");
    }
}

/// Known difference: a creation whose endowment would take the balance of the new account above
/// 256 bits halts in `op-revm`, while in `evm2` the balance wraps around. It takes more wei in
/// the state than fit in 256 bits.
#[test]
fn endowment_above_256_bits_wraps_the_balance() {
    for spec in OpSpecId::ALL {
        let value = U256::from(5);
        let mut scenario = funded(spec, eip1559(TxKind::Create, 100_000, value));
        let created = assert_parity(&scenario).executed().created.expect("the creation succeeds");
        scenario.state.insert(created, Account::with_balance(U256::MAX - U256::from(2)));

        let revm = run_revm(&scenario);
        let evm2 = run_evm2_full(&scenario).outcome;

        assert_eq!(revm.executed().status, Status::Halt, "{spec:?}");
        assert_eq!(balance(&revm, created), U256::MAX - U256::from(2), "{spec:?}");
        assert_eq!(evm2.executed().status, Status::Success, "{spec:?}");
        assert_eq!(balance(&evm2, created), U256::from(2), "{spec:?}");
    }
}

/// The L1 fee parameters are reloaded when the block number changes, after the deposit that
/// updates them, and not within a block.
#[test]
fn l1_block_info_follows_the_block() {
    let spec = OpSpecId::REGOLITH;
    // Store the first calldata word in slot 1, the L1 base fee.
    let l1_block_code = bytes!("600035600155");
    let mut db = InMemoryDB::default();
    db.insert_account_info(&CALLER, AccountInfo { balance: FUNDS, ..Default::default() });
    let code = Bytecode::new_raw(l1_block_code);
    db.insert_account_info(
        &L1_BLOCK_CONTRACT,
        AccountInfo {
            nonce: 1,
            code_hash: code.hash_slow(),
            code: Some(code),
            ..Default::default()
        },
    );
    db.insert_account_storage(&L1_BLOCK_CONTRACT, &U256::from(1), &U256::from(1_000_000));
    db.insert_account_storage(&L1_BLOCK_CONTRACT, &U256::from(6), &U256::from(1_000_000));

    let block = |number: u64| BlockEnv::<OpEvmTypes> {
        number: U256::from(number),
        gas_limit: U256::from(30_000_000),
        ..Default::default()
    };
    let transfer = |nonce| {
        let tx = TxEip1559 {
            chain_id: 10,
            nonce,
            gas_limit: 50_000,
            to: TxKind::Call(TARGET),
            ..Default::default()
        };
        Recovered::new_unchecked(OpTx::new(OpTypedTx::Eip1559(tx), vec![2; 10].into()), CALLER)
    };
    let set_l1_base_fee = |base_fee: u64| {
        let tx = TxDeposit {
            source_hash: B256::ZERO,
            from: AUTHORITY,
            to: TxKind::Call(L1_BLOCK_CONTRACT),
            gas_limit: 100_000,
            input: U256::from(base_fee).to_be_bytes_vec().into(),
            ..Default::default()
        };
        Recovered::new_unchecked(OpTx::from(tx), AUTHORITY)
    };

    let mut evm = op_evm(OpVersion::new(spec, 10), block(1), &mut db, op_precompiles);
    // 160 data gas at an L1 base fee of 1e6 and a scalar of 1.
    let executed = evm.transact(&transfer(0)).unwrap().detach();
    assert_eq!(executed.result.ext.l1_fee, U256::from(160_000_000));
    // The read of the parameters did not load the `L1Block` contract into the state of the
    // transaction, which is what an access list is built from.
    assert!(executed.pending_state.account_info(&CALLER).is_some());
    assert!(executed.pending_state.account_info(&L1_BLOCK_CONTRACT).is_none());
    evm.state_mut().set_pending_state(executed.pending_state);
    evm.state_mut().commit_transaction();

    // The parameters of a block do not change within it.
    assert!(evm.transact(&set_l1_base_fee(2_000_000)).unwrap().commit().status);
    let result = evm.transact(&transfer(1)).unwrap().commit();
    assert_eq!(result.ext.l1_fee, U256::from(160_000_000));

    // The next block starts with the deposit that sets its parameters.
    evm.set_block(block(2));
    assert!(evm.transact(&set_l1_base_fee(3_000_000)).unwrap().commit().status);
    let result = evm.transact(&transfer(2)).unwrap().commit();
    assert_eq!(result.ext.l1_fee, U256::from(480_000_000));
    assert_eq!(evm.ext().l1_block_info.l2_block, Some(U256::from(2)));

    // Each transaction was charged on top of the ones before it.
    let balance = evm.state_mut().account(&CALLER).unwrap().balance();
    assert_eq!(balance, FUNDS - U256::from(160_000_000 + 160_000_000 + 480_000_000));
}

/// Code that, called with calldata, leaves what a transaction must not pass on to the next one,
/// and then halts: a transient slot, a storage write, a log and a warm [`TARGET`]. Called without
/// calldata, it returns what it sees of these: the transient slot, the storage slot, and the gas
/// cost of a BALANCE of [`TARGET`] with the PUSH20, POP and GAS around it.
fn leftovers_code() -> Bytes {
    let balance_of_target = [&[0x73][..], TARGET.as_slice(), &[0x31, 0x50]].concat();
    let read = [
        // MSTORE(0, TLOAD(1)), MSTORE(32, SLOAD(0)), GAS.
        &bytes!("60015c6000526000546020525a")[..],
        &balance_of_target,
        // GAS, SUB, MSTORE(64, cost), RETURN(0, 96).
        &bytes!("5a900360405260606000f3"),
    ]
    .concat();
    let write = [
        // JUMPDEST, TSTORE(1, 5), SSTORE(0, 1), LOG0.
        &bytes!("5b600560015d600160005560006000a0")[..],
        &balance_of_target,
        // INVALID.
        &[0xfe],
    ]
    .concat();
    // Jump to the writes if there is calldata.
    let jump = [0x36, 0x60, u8::try_from(4 + read.len()).unwrap(), 0x57];
    [&jump[..], &read, &write].concat().into()
}

/// A deposit from [`CALLER`] that reads what earlier transactions left in [`CONTRACT`].
fn leftovers_scenario(spec: OpSpecId) -> Scenario {
    let tx = deposit(CALLER, TxKind::Call(CONTRACT), U256::from(10), U256::ZERO, 200_000);
    let mut scenario = Scenario::new(spec, CALLER, tx);
    scenario.state.insert(CONTRACT, Account::with_code(leftovers_code()));
    scenario
}

/// Asserts that the deposit of [`leftovers_scenario`] saw nothing that an earlier transaction
/// left.
#[track_caller]
fn assert_no_leftovers(spec: OpSpecId, executed: &common::Executed) {
    assert_eq!(executed.status, Status::Success, "{spec:?}");
    let cost = U256::from(3 + COLD_BALANCE + 2 + 2);
    let output = [[0; 32], [0; 32], cost.to_be_bytes::<32>()].concat();
    assert_eq!(executed.output, Bytes::from(output), "{spec:?}");
    assert!(executed.logs.is_empty(), "{spec:?}");
}

/// A deposit after a failed deposit in the same EVM starts from the state after the failed
/// deposit, and from no transaction state of it.
#[test]
fn deposit_after_a_failed_deposit_starts_clean() {
    for spec in specs_from(OpSpecId::ECOTONE) {
        let scenario = leftovers_scenario(spec);
        let failed = EarlierTx {
            caller: OTHER_CALLER,
            tx: OpTypedTx::Deposit(TxDeposit {
                from: OTHER_CALLER,
                to: TxKind::Call(CONTRACT),
                mint: U256::from(10),
                gas_limit: 200_000,
                input: bytes!("01"),
                ..Default::default()
            }),
            encoded: Bytes::new(),
        };

        let outcomes = assert_parity_after(&scenario, &[failed]);
        assert_eq!(outcomes[0].executed().status, Status::FailedDeposit, "{spec:?}");
        let executed = outcomes[1].executed();
        assert_no_leftovers(spec, executed);

        // The same as alone, but for the sender of the failed deposit.
        let mut alone = assert_parity(&scenario).executed().clone();
        let other = Account { balance: U256::from(10), nonce: 1, ..Default::default() };
        alone.state.insert(OTHER_CALLER, other);
        assert_eq!(executed, &alone, "{spec:?}");
    }
}

/// A deposit after a transaction that the EVM rejects, in the same EVM, runs as if alone.
#[test]
fn deposit_after_an_invalid_transaction_starts_clean() {
    for spec in specs_from(OpSpecId::ECOTONE) {
        let mut scenario = leftovers_scenario(spec);
        scenario.set_l1_block_slot(U256::from(1), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(6), U256::from(1_000_000));
        scenario.set_l1_block_slot(U256::from(3), U256::from(1_000_000) << 96);
        // The sender cannot pay for the gas. The access list would warm what the deposit reads.
        let invalid = EarlierTx {
            caller: CALLER,
            tx: OpTypedTx::Eip1559(TxEip1559 {
                chain_id: 10,
                gas_limit: 200_000,
                max_fee_per_gas: 10,
                to: TxKind::Call(CONTRACT),
                access_list: vec![
                    AccessListItem { address: TARGET, storage_keys: vec![] },
                    AccessListItem { address: CONTRACT, storage_keys: vec![B256::ZERO] },
                ]
                .into(),
                input: bytes!("01"),
                ..Default::default()
            }),
            encoded: encoded(),
        };

        let outcomes = assert_parity_after(&scenario, &[invalid]);
        assert_eq!(outcomes[0].invalid(), &Invalid::Funds, "{spec:?}");
        let executed = outcomes[1].executed();
        assert_no_leftovers(spec, executed);
        assert_eq!(executed, assert_parity(&scenario).executed(), "{spec:?}");
    }
}

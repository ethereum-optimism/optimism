//! The recorded `op-revm` cases of `revm-ee-tests`, run on `op-evm2`.
//!
//! Each test rebuilds the scenario of the `op-revm` test of the same name and compares the
//! `op-evm2` result with the `op-revm` result recorded in `tests/op_revm_testdata`.
//!
//! The recorded results in `tests/op_revm_testdata` are a copy of those of `rust/revm-ee-tests`,
//! so that these tests outlive that crate.
mod common;

use alloy_consensus::{Transaction as _, TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, B256, Bytes, Log, TxKind, U256, address, bytes, keccak256};
use common::{
    Account, Block, Scenario, State, Status, assert_parity, deposit, revm_spec, run_evm2_full,
};
use evm2::{
    AccountInfo as Evm2AccountInfo, EvmTypesHost, Inspector,
    bytecode::Bytecode as Evm2Bytecode,
    env::BlockEnv as Evm2BlockEnv,
    evm::{InMemoryDB, SYSTEM_ADDRESS, SystemTx},
    interpreter::InstrStop,
};
use op_evm2::{OpEvmTypes, OpSpecId, OpTx, OpTypedTx, OpVersion, op_evm, op_precompiles};
use op_revm::precompiles::bn254_pair::GRANITE_MAX_INPUT_SIZE;
use revm::{
    bytecode::opcode,
    database::{BENCH_CALLER, BENCH_CALLER_BALANCE, BENCH_TARGET, BENCH_TARGET_BALANCE},
    interpreter::gas::calculate_initial_tx_gas,
    precompile::{bls12_381_const, bls12_381_utils, bn254, secp256r1, u64_to_address},
    primitives::eip7825::TX_GAS_LIMIT_CAP,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

/// The block of revm's `BlockEnv::default()`.
const fn revm_default_block() -> Block {
    Block {
        number: 0,
        timestamp: 1,
        beneficiary: Address::ZERO,
        basefee: 0,
        gas_limit: u64::MAX,
        prevrandao: B256::ZERO,
    }
}

/// A call of an `op-revm` test on `Context::op()`: chain 1, revm's default block and an empty
/// database. The transaction is what `OpTransaction::builder().build_fill()` makes of a `TxEnv`
/// without type, fee or nonce: a legacy transaction on chain 1 with no gas price, nonce 0 and the
/// encoding `0x00`.
fn op_context(
    spec: OpSpecId,
    caller: Address,
    to: Address,
    input: Bytes,
    value: U256,
    gas_limit: u64,
) -> Scenario {
    let tx = OpTypedTx::Legacy(TxLegacy {
        chain_id: Some(1),
        nonce: 0,
        gas_price: 0,
        gas_limit,
        to: TxKind::Call(to),
        value,
        input,
    });
    let mut scenario = Scenario::new(spec, caller, tx);
    scenario.chain_id = 1;
    scenario.block = revm_default_block();
    scenario.encoded = bytes!("00");
    scenario
}

/// A call of a precompile from the zero address, the default caller of `TxEnv`.
fn precompile_call(spec: OpSpecId, precompile: Address, input: Bytes, gas_limit: u64) -> Scenario {
    op_context(spec, Address::ZERO, precompile, input, U256::ZERO, gas_limit)
}

/// An Isthmus call of a BLS12-381 precompile. The recordings zero the operator fee parameters,
/// which an empty `L1Block` contract holds.
fn bls12_381_call(precompile: Address, input: &[u8], gas_limit: u64) -> Scenario {
    precompile_call(OpSpecId::ISTHMUS, precompile, Bytes::copy_from_slice(input), gas_limit)
}

/// A deposit on `Context::op()` with the default gas limit of `TxEnv`.
fn deposit_context(spec: OpSpecId, caller: Address, to: Address, mint: U256) -> Scenario {
    let tx = deposit(caller, TxKind::Call(to), mint, U256::ZERO, TX_GAS_LIMIT_CAP);
    let mut scenario = Scenario::new(spec, caller, tx);
    scenario.chain_id = 1;
    scenario.block = revm_default_block();
    scenario
}

/// The accounts of `BenchmarkDB` with `code` at the target.
fn bench_state(code: Bytes) -> State {
    let target = Account { balance: BENCH_TARGET_BALANCE, nonce: 1, ..Account::with_code(code) };
    State::from([
        (BENCH_CALLER, Account::with_balance(BENCH_CALLER_BALANCE)),
        (BENCH_TARGET, target),
    ])
}

/// The intrinsic gas of a call with `input` and no access list, as the `op-revm` tests compute it.
fn initial_gas(spec: OpSpecId, input: &[u8]) -> u64 {
    calculate_initial_tx_gas(revm_spec(spec).into(), input, false, 0, 0, 0, None)
        .initial_total_gas()
}

fn parse<T: FromStr>(value: &str) -> T
where
    T::Err: std::fmt::Debug,
{
    value.parse().unwrap_or_else(|error| panic!("cannot parse {value}: {error:?}"))
}

fn parse_value<T: FromStr>(value: &Value) -> T
where
    T::Err: std::fmt::Debug,
{
    parse(value.as_str().unwrap_or_else(|| panic!("{value} is not a string")))
}

/// The stop of a successful `op-evm2` transaction that corresponds to a recorded `SuccessReason`.
fn success_stop(reason: &Value) -> InstrStop {
    match reason.as_str() {
        Some("Stop") => InstrStop::Stop,
        Some("Return") => InstrStop::Return,
        Some("SelfDestruct") => InstrStop::SelfDestruct,
        _ => panic!("no stop for the success reason {reason}"),
    }
}

/// The stop of a halted `op-evm2` transaction that corresponds to a recorded `HaltReason`.
/// `op-evm2` keeps no precompile error message.
fn halt_stop(reason: &Value) -> InstrStop {
    let (kind, detail) = reason.as_object().and_then(|reason| reason.iter().next()).unwrap();
    match (kind.as_str(), detail.as_str()) {
        ("OutOfGas", Some("Precompile")) => InstrStop::PrecompileOOG,
        ("PrecompileErrorWithContext", _) => InstrStop::PrecompileError,
        _ => panic!("no stop for the halt reason {reason}"),
    }
}

fn recorded_log(log: &Value) -> Log {
    let topics = log["topics"].as_array().unwrap().iter().map(parse_value).collect();
    Log::new_unchecked(parse_value(&log["address"]), topics, parse_value(&log["data"]))
}

/// Drops what the state trie does not hold: absent accounts and zero slots.
fn trie_state(state: &State) -> State {
    let mut state = state.clone();
    for account in state.values_mut() {
        account.storage.retain(|_, value| !value.is_zero());
    }
    state.retain(|_, account| {
        !account.balance.is_zero() ||
            account.nonce != 0 ||
            !account.code.is_empty() ||
            !account.storage.is_empty()
    });
    state
}

/// Runs `scenario` on `op-evm2`, asserts that it ends like the `op-revm` recording `file`, then
/// that live `op-revm` agrees.
#[track_caller]
fn assert_recorded(file: &str, scenario: &Scenario) {
    let path = format!("{}/tests/op_revm_testdata/{file}", env!("CARGO_MANIFEST_DIR"));
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let run = run_evm2_full(scenario);
    let Some(result) = run.result else {
        panic!("{file}: op-evm2 rejected the transaction: {:?}", run.error);
    };
    let mut diffs = Vec::new();
    let mut check = |what: &str, evm2: String, recorded: String| {
        if evm2 != recorded {
            diffs.push(format!("{what}: op-evm2 {evm2}, recorded {recorded}"));
        }
    };

    let (kind, outcome) = recorded["result"].as_object().unwrap().iter().next().unwrap();
    // The stop is `None` for a failed deposit, whose recording keeps no stop.
    let (stop, output, created) = match kind.as_str() {
        "Success" => {
            let output = outcome["output"].as_object().unwrap();
            let (output, created) = match (output.get("Call"), output.get("Create")) {
                (Some(output), _) => (parse_value(output), None),
                (_, Some(create)) => {
                    (parse_value(&create[0]), create[1].as_str().map(parse::<Address>))
                }
                _ => panic!("unknown output {output:?}"),
            };
            (Some(success_stop(&outcome["reason"])), output, created)
        }
        "Revert" => (Some(InstrStop::Revert), parse_value(&outcome["output"]), None),
        "Halt" if outcome["reason"] == "FailedDeposit" => (None, Bytes::new(), None),
        "Halt" => (Some(halt_stop(&outcome["reason"]["Base"])), Bytes::new(), None),
        _ => panic!("unknown result kind {kind}"),
    };
    check("status", result.status.to_string(), (kind == "Success").to_string());
    check(
        "failed deposit",
        format!("{:?}", result.ext.failed_deposit.is_some()),
        format!("{:?}", stop.is_none()),
    );
    if let Some(stop) = stop {
        check("stop", format!("{:?}", result.stop), format!("{stop:?}"));
    }
    check("output", result.output.to_string(), output.to_string());
    check("created", format!("{:?}", result.created_address), format!("{created:?}"));

    let gas = &outcome["gas"];
    if let Some(limit) = gas["limit"].as_u64() {
        let gas_limit = OpTx::unencoded(scenario.tx.clone()).gas_limit();
        assert_eq!(gas_limit, limit, "{file}: the scenario's gas limit is not the recorded one");
    }
    check("gas spent", result.total_gas_spent.to_string(), gas["gas_spent"].to_string());
    check("gas refunded", result.refunded.to_string(), gas["gas_refunded"].to_string());
    check("floor gas", result.floor_gas.to_string(), gas["floor_gas"].to_string());

    let logs: Vec<Log> = outcome["logs"].as_array().unwrap().iter().map(recorded_log).collect();
    check("logs", format!("{:?}", result.logs), format!("{logs:?}"));

    let recorded_state: BTreeMap<Address, &Value> = recorded["state"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(address, account)| (parse(address), account))
        .collect();
    let pre = trie_state(&scenario.state);
    let post = &run.outcome.executed().state;
    for (address, account) in &recorded_state {
        let before = pre.get(address).cloned().unwrap_or_default();
        let after = post.get(address).cloned().unwrap_or_default();
        let info = &account["info"];
        let balance: U256 = parse_value(&info["balance"]);
        check(&format!("balance of {address}"), after.balance.to_string(), balance.to_string());
        check(&format!("nonce of {address}"), after.nonce.to_string(), info["nonce"].to_string());
        let code_hash = keccak256(&after.code).to_string();
        let recorded_code_hash: B256 = parse_value(&info["code_hash"]);
        check(&format!("code hash of {address}"), code_hash, recorded_code_hash.to_string());

        let slots: BTreeMap<U256, U256> = account["storage"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(slot, value)| (parse(slot), parse_value(&value["present_value"])))
            .collect();
        for (slot, value) in &slots {
            let after_value = after.storage.get(slot).copied().unwrap_or_default();
            check(&format!("slot {slot} of {address}"), after_value.to_string(), value.to_string());
        }
        for slot in before.storage.keys().chain(after.storage.keys()) {
            if before.storage.get(slot) != after.storage.get(slot) && !slots.contains_key(slot) {
                let value = after.storage.get(slot).copied().unwrap_or_default().to_string();
                check(&format!("unrecorded slot {slot} of {address}"), value, "unchanged".into());
            }
        }
    }
    let changed: BTreeSet<&Address> = pre
        .keys()
        .chain(post.keys())
        .filter(|&address| pre.get(address) != post.get(address))
        .collect();
    for address in changed {
        if !recorded_state.contains_key(address) {
            diffs.push(format!(
                "op-evm2 changed the unrecorded account {address}: {:?} -> {:?}",
                pre.get(address),
                post.get(address)
            ));
        }
    }

    assert!(diffs.is_empty(), "{file}: op-evm2 differs from the recording:\n{}", diffs.join("\n"));
    assert_parity(scenario);
}

#[test]
fn test_deposit_tx() {
    let scenario =
        deposit_context(OpSpecId::HOLOCENE, Address::ZERO, Address::ZERO, U256::from(100));
    assert_recorded("test_deposit_tx.json", &scenario);
}

#[test]
fn test_halted_deposit_tx() {
    let mut scenario =
        deposit_context(OpSpecId::HOLOCENE, BENCH_CALLER, BENCH_TARGET, U256::from(100));
    // POP on an empty stack halts.
    scenario.state = bench_state(Bytes::from([opcode::POP]));
    assert_recorded("test_halted_deposit_tx.json", &scenario);
}

#[test]
fn test_tx_call_p256verify() {
    let spec = OpSpecId::FJORD;
    let gas_limit = initial_gas(spec, &[]) + secp256r1::P256VERIFY_BASE_GAS_FEE;
    let precompile = u64_to_address(secp256r1::P256VERIFY_ADDRESS);
    let scenario = precompile_call(spec, precompile, Bytes::new(), gas_limit);
    assert_recorded("test_tx_call_p256verify.json", &scenario);
}

#[test]
fn test_halted_tx_call_p256verify() {
    let spec = OpSpecId::FJORD;
    let gas_limit = initial_gas(spec, &[]) + secp256r1::P256VERIFY_BASE_GAS_FEE - 1;
    let precompile = u64_to_address(secp256r1::P256VERIFY_ADDRESS);
    let scenario = precompile_call(spec, precompile, Bytes::new(), gas_limit);
    assert_recorded("test_halted_tx_call_p256verify.json", &scenario);
}

fn bn254_pair(spec: OpSpecId) -> Scenario {
    let input = Bytes::from([1; GRANITE_MAX_INPUT_SIZE + 2]);
    let gas_limit = initial_gas(spec, &input);
    precompile_call(spec, bn254::pair::ADDRESS, input, gas_limit)
}

#[test]
fn test_halted_tx_call_bn254_pair_fjord() {
    assert_recorded("test_halted_tx_call_bn254_pair_fjord.json", &bn254_pair(OpSpecId::FJORD));
}

#[test]
fn test_halted_tx_call_bn254_pair_granite() {
    assert_recorded("test_halted_tx_call_bn254_pair_granite.json", &bn254_pair(OpSpecId::GRANITE));
}

fn g1_msm_gas() -> u64 {
    bls12_381_utils::msm_required_gas(
        1,
        &bls12_381_const::DISCOUNT_TABLE_G1_MSM,
        bls12_381_const::G1_MSM_BASE_GAS_FEE,
    )
}

fn g2_msm_gas() -> u64 {
    bls12_381_utils::msm_required_gas(
        1,
        &bls12_381_const::DISCOUNT_TABLE_G2_MSM,
        bls12_381_const::G2_MSM_BASE_GAS_FEE,
    )
}

const PAIRING_GAS: u64 =
    bls12_381_const::PAIRING_MULTIPLIER_BASE + bls12_381_const::PAIRING_OFFSET_BASE;

#[test]
fn test_halted_tx_call_bls12_381_g1_add_out_of_gas() {
    let gas_limit = 21_000 + bls12_381_const::G1_ADD_BASE_GAS_FEE - 1;
    let scenario = bls12_381_call(bls12_381_const::G1_ADD_ADDRESS, &[], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g1_add_out_of_gas.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g1_add_input_wrong_size() {
    let gas_limit = 21_000 + bls12_381_const::G1_ADD_BASE_GAS_FEE;
    let scenario = bls12_381_call(bls12_381_const::G1_ADD_ADDRESS, &[], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g1_add_input_wrong_size.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g1_msm_input_wrong_size() {
    let input = [1; bls12_381_const::G1_MSM_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + g1_msm_gas();
    let scenario = bls12_381_call(bls12_381_const::G1_MSM_ADDRESS, &input[1..], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g1_msm_input_wrong_size.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g1_msm_out_of_gas() {
    let input = [1; bls12_381_const::G1_MSM_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + g1_msm_gas() - 1;
    let scenario = bls12_381_call(bls12_381_const::G1_MSM_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g1_msm_out_of_gas.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g1_msm_wrong_input_layout() {
    let input = [1; bls12_381_const::G1_MSM_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + g1_msm_gas();
    let scenario = bls12_381_call(bls12_381_const::G1_MSM_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g1_msm_wrong_input_layout.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g2_add_out_of_gas() {
    let gas_limit = 21_000 + bls12_381_const::G2_ADD_BASE_GAS_FEE - 1;
    let scenario = bls12_381_call(bls12_381_const::G2_ADD_ADDRESS, &[], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g2_add_out_of_gas.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g2_add_input_wrong_size() {
    let gas_limit = 21_000 + bls12_381_const::G2_ADD_BASE_GAS_FEE;
    let scenario = bls12_381_call(bls12_381_const::G2_ADD_ADDRESS, &[], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g2_add_input_wrong_size.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g2_msm_input_wrong_size() {
    let input = [1; bls12_381_const::G2_MSM_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + g2_msm_gas();
    let scenario = bls12_381_call(bls12_381_const::G2_MSM_ADDRESS, &input[1..], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g2_msm_input_wrong_size.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g2_msm_out_of_gas() {
    let input = [1; bls12_381_const::G2_MSM_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + g2_msm_gas() - 1;
    let scenario = bls12_381_call(bls12_381_const::G2_MSM_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g2_msm_out_of_gas.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_g2_msm_wrong_input_layout() {
    let input = [1; bls12_381_const::G2_MSM_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + g2_msm_gas();
    let scenario = bls12_381_call(bls12_381_const::G2_MSM_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_g2_msm_wrong_input_layout.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_pairing_input_wrong_size() {
    let input = [1; bls12_381_const::PAIRING_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + PAIRING_GAS;
    let scenario = bls12_381_call(bls12_381_const::PAIRING_ADDRESS, &input[1..], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_pairing_input_wrong_size.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_pairing_out_of_gas() {
    let input = [1; bls12_381_const::PAIRING_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + PAIRING_GAS - 1;
    let scenario = bls12_381_call(bls12_381_const::PAIRING_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_pairing_out_of_gas.json", &scenario);
}

#[test]
fn test_tx_call_bls12_381_pairing_wrong_input_layout() {
    let input = [1; bls12_381_const::PAIRING_INPUT_LENGTH];
    let gas_limit = initial_gas(OpSpecId::ISTHMUS, &input) + PAIRING_GAS;
    let scenario = bls12_381_call(bls12_381_const::PAIRING_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_pairing_wrong_input_layout.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_map_fp_to_g1_out_of_gas() {
    let input = [1; bls12_381_const::PADDED_FP_LENGTH];
    let gas_limit =
        initial_gas(OpSpecId::ISTHMUS, &input) + bls12_381_const::MAP_FP_TO_G1_BASE_GAS_FEE - 1;
    let scenario = bls12_381_call(bls12_381_const::MAP_FP_TO_G1_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_map_fp_to_g1_out_of_gas.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_map_fp_to_g1_input_wrong_size() {
    let input = [1; bls12_381_const::PADDED_FP_LENGTH];
    let gas_limit =
        initial_gas(OpSpecId::ISTHMUS, &input) + bls12_381_const::MAP_FP_TO_G1_BASE_GAS_FEE;
    let scenario = bls12_381_call(bls12_381_const::MAP_FP_TO_G1_ADDRESS, &input[1..], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_map_fp_to_g1_input_wrong_size.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_map_fp2_to_g2_out_of_gas() {
    let input = [1; bls12_381_const::PADDED_FP2_LENGTH];
    let gas_limit =
        initial_gas(OpSpecId::ISTHMUS, &input) + bls12_381_const::MAP_FP2_TO_G2_BASE_GAS_FEE - 1;
    let scenario = bls12_381_call(bls12_381_const::MAP_FP2_TO_G2_ADDRESS, &input, gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_map_fp2_to_g2_out_of_gas.json", &scenario);
}

#[test]
fn test_halted_tx_call_bls12_381_map_fp2_to_g2_input_wrong_size() {
    let input = [1; bls12_381_const::PADDED_FP2_LENGTH];
    let gas_limit =
        initial_gas(OpSpecId::ISTHMUS, &input) + bls12_381_const::MAP_FP2_TO_G2_BASE_GAS_FEE;
    let scenario = bls12_381_call(bls12_381_const::MAP_FP2_TO_G2_ADDRESS, &input[1..], gas_limit);
    assert_recorded("test_halted_tx_call_bls12_381_map_fp2_to_g2_input_wrong_size.json", &scenario);
}

#[test]
fn test_l1block_load_for_pre_regolith() {
    let target = address!("0x0000000000000000000000000000000000100000");
    let mut scenario =
        op_context(OpSpecId::REGOLITH, BENCH_CALLER, target, Bytes::new(), U256::from(1), 100_000);
    // `BenchmarkDB::default()`, whose target has no code.
    scenario.state = bench_state(Bytes::new());
    assert_recorded("test_l1block_load_for_pre_regolith.json", &scenario);
}

#[test]
fn test_disable_balance_check() {
    const RETURN_CALLER_BALANCE_BYTECODE: [u8; 10] = [
        opcode::CALLER,
        opcode::BALANCE,
        opcode::PUSH1,
        0x00,
        opcode::MSTORE,
        opcode::PUSH1,
        0x20,
        opcode::PUSH1,
        0x00,
        opcode::RETURN,
    ];
    // The value and the gas fee together exceed the balance; the value alone does not.
    let value = BENCH_CALLER_BALANCE - U256::from(1);
    let mut scenario =
        op_context(OpSpecId::BEDROCK, BENCH_CALLER, BENCH_TARGET, Bytes::new(), value, 100_000);
    let OpTypedTx::Legacy(tx) = &mut scenario.tx else { unreachable!() };
    tx.gas_price = 1;
    scenario.state = bench_state(Bytes::from(RETURN_CALLER_BALANCE_BYTECODE));
    scenario.checks.balance = false;

    let outcome = assert_parity(&scenario);
    let executed = outcome.executed();
    assert_eq!(executed.status, Status::Success);
    assert_eq!(U256::from_be_slice(&executed.output), U256::ZERO);
}

#[derive(Debug, Default)]
struct LogInspector {
    logs: Vec<Log>,
}

impl<T: EvmTypesHost> Inspector<T> for LogInspector {
    fn log(&mut self, log: &Log, _host: &mut T::Host<'_>) {
        self.logs.push(log.clone());
    }
}

fn evm2_block(block: &Block) -> Evm2BlockEnv<OpEvmTypes> {
    Evm2BlockEnv::<OpEvmTypes> {
        number: U256::from(block.number),
        beneficiary: block.beneficiary,
        timestamp: U256::from(block.timestamp),
        gas_limit: U256::from(block.gas_limit),
        basefee: U256::from(block.basefee),
        difficulty: U256::ZERO,
        prevrandao: block.prevrandao.into(),
        blob_basefee: U256::from(1),
        ..Default::default()
    }
}

fn evm2_db(state: &State) -> InMemoryDB {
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

#[test]
fn test_log_inspector() {
    // A contract that runs `log0(0, 0)`.
    let code = Bytes::from([opcode::PUSH1, 0x00, opcode::DUP1, opcode::LOG0, opcode::STOP]);
    let mut scenario = op_context(
        OpSpecId::BEDROCK,
        BENCH_CALLER,
        BENCH_TARGET,
        Bytes::new(),
        U256::ZERO,
        TX_GAS_LIMIT_CAP,
    );
    scenario.state = bench_state(code);
    assert_recorded("test_log_inspector.json", &scenario);

    let mut db = evm2_db(&scenario.state);
    let mut evm = op_evm(
        OpVersion::new(scenario.spec, scenario.chain_id),
        evm2_block(&scenario.block),
        &mut db,
        op_precompiles,
    );
    let tx = Recovered::new_unchecked(
        OpTx::new(scenario.tx.clone(), scenario.encoded.clone()),
        scenario.caller,
    );
    let mut inspector = LogInspector::default();
    let inspected = evm.transact_with_inspector(&tx, &mut inspector).unwrap().discard();
    assert!(!inspector.logs.is_empty());
    assert_eq!(inspector.logs, inspected.logs);
    assert_eq!(Some(inspected), run_evm2_full(&scenario).result);
}

#[test]
fn test_system_call_inspection() {
    let mut db = InMemoryDB::default();
    let mut evm = op_evm(
        OpVersion::new(OpSpecId::BEDROCK, 1),
        evm2_block(&revm_default_block()),
        &mut db,
        op_precompiles,
    );
    evm.set_inspect_system_calls(true);
    evm.set_inspector(LogInspector::default());

    let result = evm.system_call(SystemTx::new(BENCH_TARGET, Bytes::new())).unwrap().discard();
    assert!(result.is_success());

    let custom_caller = Address::repeat_byte(0x12);
    let tx = SystemTx::new(BENCH_TARGET, Bytes::new()).with_caller(custom_caller);
    let result = evm.system_call(tx).unwrap().discard();
    assert!(result.is_success());

    evm.set_inspector(LogInspector::default());
    let result = evm.system_call(SystemTx::new(BENCH_TARGET, Bytes::new())).unwrap().discard();
    assert!(result.is_success());
}

#[test]
fn test_system_call() {
    let mut db = InMemoryDB::default();
    let mut evm = op_evm(
        OpVersion::new(OpSpecId::BEDROCK, 1),
        evm2_block(&revm_default_block()),
        &mut db,
        op_precompiles,
    );
    let executed = evm.system_call(SystemTx::new(BENCH_TARGET, bytes!("0001"))).unwrap();
    let touched: BTreeMap<Address, bool> =
        executed.account_changes().map(|account| (account.address, account.touched)).collect();
    assert!(!touched.contains_key(&SYSTEM_ADDRESS), "{touched:?}");
    assert_eq!(touched.get(&BENCH_TARGET), Some(&true), "{touched:?}");
}

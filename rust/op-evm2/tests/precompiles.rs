//! Precompile parity between `op-evm2` and `op-revm` at every fork: the precompile sets, the
//! behaviour of every precompile address through transactions, the OP Stack input size limits,
//! and the limited runners that `op_evm2::precompiles` exports.
mod common;

use alloy_consensus::TxLegacy;
use alloy_primitives::{Address, Bytes, TxKind, U256, address, hex};
use common::{
    Account, Executed, Outcome, Scenario, Status, deposit, revm_spec, run_evm2, run_revm,
};
use evm2::interpreter::GasTracker;
use op_evm2::{
    OpSpecId, OpTypedTx,
    precompiles::{bls12_381, bn254_pair, op_precompile_map},
};
use op_revm::precompiles::OpPrecompiles;
use proptest::prelude::*;
use revm::precompile::{EthPrecompileResult, PrecompileStatus};
use std::collections::BTreeSet;

const ECRECOVER: Address = address!("0x0000000000000000000000000000000000000001");
const SHA256: Address = address!("0x0000000000000000000000000000000000000002");
const RIPEMD160: Address = address!("0x0000000000000000000000000000000000000003");
const IDENTITY: Address = address!("0x0000000000000000000000000000000000000004");
const MODEXP: Address = address!("0x0000000000000000000000000000000000000005");
const BN254_ADD: Address = address!("0x0000000000000000000000000000000000000006");
const BN254_MUL: Address = address!("0x0000000000000000000000000000000000000007");
const BN254_PAIR: Address = address!("0x0000000000000000000000000000000000000008");
const BLAKE2F: Address = address!("0x0000000000000000000000000000000000000009");
const KZG: Address = address!("0x000000000000000000000000000000000000000a");
const BLS_G1_ADD: Address = address!("0x000000000000000000000000000000000000000b");
const BLS_G1_MSM: Address = address!("0x000000000000000000000000000000000000000c");
const BLS_G2_ADD: Address = address!("0x000000000000000000000000000000000000000d");
const BLS_G2_MSM: Address = address!("0x000000000000000000000000000000000000000e");
const BLS_PAIRING: Address = address!("0x000000000000000000000000000000000000000f");
const BLS_MAP_FP_TO_G1: Address = address!("0x0000000000000000000000000000000000000010");
const BLS_MAP_FP2_TO_G2: Address = address!("0x0000000000000000000000000000000000000011");
const P256VERIFY: Address = address!("0x0000000000000000000000000000000000000100");

const CALLER: Address = Address::repeat_byte(0xCA);
const PROXY: Address = Address::repeat_byte(0x9C);

/// Copies `calldata[64..]` to memory, `STATICCALL`s the address in the word `calldata[0..32]`
/// with the gas in the word `calldata[32..64]`, and returns the success flag as a word followed
/// by the return data.
const PROXY_CODE: [u8; 42] = hex!(
    "604036036040600037" // CALLDATACOPY(0, 64, CALLDATASIZE - 64)
    "60006000604036036000600035602035fa" // STATICCALL(gas, target, 0, len, 0, 0)
    "600052" // MSTORE(0, success)
    "3d60006020" "3e" // RETURNDATACOPY(32, 0, RETURNDATASIZE)
    "3d602001" "6000f3" // RETURN(0, RETURNDATASIZE + 32)
);

/// The gas limit of the non-deposit transactions: below the EIP-7825 cap of Karst.
const CALL_GAS_LIMIT: u64 = 10_000_000;
/// The gas limit of the deposits, which the EIP-7825 cap does not apply to.
const DEPOSIT_GAS_LIMIT: u64 = 40_000_000;

/// One input to the precompile at `address`.
#[derive(Clone, Debug)]
struct Case {
    address: Address,
    name: String,
    input: Vec<u8>,
    /// The output of a successful call, for vectors whose output is known.
    expected: Option<Vec<u8>>,
}

#[derive(Default)]
struct Cases(Vec<Case>);

impl Cases {
    fn add(&mut self, address: Address, name: impl Into<String>, input: impl Into<Vec<u8>>) {
        self.0.push(Case { address, name: name.into(), input: input.into(), expected: None });
    }

    fn add_known(
        &mut self,
        address: Address,
        name: impl Into<String>,
        input: impl Into<Vec<u8>>,
        expected: impl Into<Vec<u8>>,
    ) {
        self.0.push(Case {
            address,
            name: name.into(),
            input: input.into(),
            expected: Some(expected.into()),
        });
    }

    /// Adds `input`, and `input` one byte shorter and one byte longer.
    fn add_with_length_variants(&mut self, address: Address, name: &str, input: &[u8]) {
        self.add(address, name, input);
        if !input.is_empty() {
            self.add(address, format!("{name} minus one byte"), &input[..input.len() - 1]);
        }
        self.add(address, format!("{name} plus one byte"), [input, &[0]].concat());
    }

    fn for_address(&self, address: Address) -> impl Iterator<Item = &Case> {
        self.0.iter().filter(move |case| case.address == address)
    }
}

/// The result of the `op-revm` precompile at `address` at `spec` with `gas_limit`: `None` if
/// there is none, the gas used and the output if it succeeds, and the status if it fails.
fn reference(
    spec: OpSpecId,
    address: Address,
    input: &[u8],
    gas_limit: u64,
) -> Option<Result<(u64, Bytes), String>> {
    let precompiles = OpPrecompiles::new_with_spec(revm_spec(spec));
    let precompile = precompiles.precompiles().get(&address)?;
    let output = precompile.execute(input, gas_limit, 0).expect("not a fatal precompile error");
    Some(match output.status {
        PrecompileStatus::Success => Ok((output.gas_used, output.bytes)),
        status => Err(format!("{status:?}")),
    })
}

fn legacy_call(spec: OpSpecId, to: Address, input: Vec<u8>) -> Scenario {
    let tx = OpTypedTx::Legacy(TxLegacy {
        chain_id: Some(10),
        nonce: 0,
        gas_price: 1,
        gas_limit: CALL_GAS_LIMIT,
        to: TxKind::Call(to),
        value: U256::ZERO,
        input: input.into(),
    });
    let mut scenario = Scenario::new(spec, CALLER, tx);
    scenario.state.insert(CALLER, Account::with_balance(U256::from(10u64.pow(18))));
    scenario.state.insert(PROXY, Account::with_code(PROXY_CODE));
    scenario
}

fn deposit_call(spec: OpSpecId, to: Address, input: Vec<u8>) -> Scenario {
    let OpTypedTx::Deposit(mut tx) =
        deposit(CALLER, TxKind::Call(to), U256::ZERO, U256::ZERO, DEPOSIT_GAS_LIMIT)
    else {
        unreachable!("`deposit` builds a deposit")
    };
    tx.input = input.into();
    let mut scenario = Scenario::new(spec, CALLER, OpTypedTx::Deposit(tx));
    scenario.block.gas_limit = 100_000_000;
    scenario.state.insert(PROXY, Account::with_code(PROXY_CODE));
    scenario
}

fn proxy_calldata(target: Address, gas: U256, input: &[u8]) -> Vec<u8> {
    [target.into_word().as_slice(), &gas.to_be_bytes::<32>(), input].concat()
}

/// The output of the proxy for a call that succeeds or fails and returns `data`.
fn proxy_output(success: bool, data: &[u8]) -> Bytes {
    [U256::from(success).to_be_bytes::<32>().as_slice(), data].concat().into()
}

fn describe(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Invalid(invalid) => format!("invalid {invalid:?}"),
        Outcome::Executed(executed) => format!(
            "{:?} gas_used={} gas_spent={} gas_refunded={} logs={} output=0x{}",
            executed.status,
            executed.gas_used,
            executed.gas_spent,
            executed.gas_refunded,
            executed.logs.len(),
            hex::encode(&executed.output),
        ),
    }
}

/// Runs `scenario` on both engines. Records a difference in `failures`, and returns the common
/// result if the transaction executed on both.
fn compare(label: &str, scenario: &Scenario, failures: &mut Vec<String>) -> Option<Executed> {
    let revm = run_revm(scenario);
    let evm2 = run_evm2(scenario);
    if evm2 != revm {
        let state = match (&evm2, &revm) {
            (Outcome::Executed(evm2), Outcome::Executed(revm)) if evm2.state != revm.state => {
                format!(
                    "\n    op-evm2 state: {:?}\n    op-revm state: {:?}",
                    evm2.state, revm.state
                )
            }
            _ => String::new(),
        };
        failures.push(format!(
            "{label}:\n    op-evm2: {}\n    op-revm: {}{state}",
            describe(&evm2),
            describe(&revm)
        ));
        return None;
    }
    match evm2 {
        Outcome::Executed(executed) => Some(*executed),
        Outcome::Invalid(invalid) => {
            failures.push(format!("{label}: both engines reject the transaction: {invalid:?}"));
            None
        }
    }
}

/// Runs `scenario` on both engines and checks the output of the proxy.
fn check_proxied(label: &str, scenario: &Scenario, expected: &Bytes, failures: &mut Vec<String>) {
    if let Some(executed) = compare(label, scenario, failures) &&
        (executed.status != Status::Success || executed.output != *expected)
    {
        failures.push(format!(
            "{label}: unexpected proxy result {:?} 0x{}, expected 0x{}",
            executed.status,
            hex::encode(&executed.output),
            hex::encode(expected),
        ));
    }
}

/// Calls `case.address` at `spec` directly, and through the proxy with all gas, the exact gas
/// and one gas less than the exact gas.
fn check_case(spec: OpSpecId, case: &Case, failures: &mut Vec<String>) {
    let label = format!("{spec:?} {} {}", case.address, case.name);
    // The call gets less gas than the transaction, so a precompile that fails with this much gas
    // fails in the transaction.
    let reference = reference(spec, case.address, &case.input, CALL_GAS_LIMIT);

    if let (Some(expected), Some(result)) = (&case.expected, &reference) {
        match result {
            Ok((_, output)) if output.as_ref() == expected.as_slice() => {}
            result => failures.push(format!(
                "{label}: op-revm result {result:?} is not the known output 0x{}",
                hex::encode(expected)
            )),
        }
    }

    let direct = legacy_call(spec, case.address, case.input.clone());
    if let Some(executed) = compare(&format!("{label} direct"), &direct, failures) {
        let expected = match reference {
            None | Some(Ok(_)) => Status::Success,
            Some(Err(_)) => Status::Halt,
        };
        if executed.status != expected {
            failures.push(format!(
                "{label} direct: status {:?}, expected {expected:?}",
                executed.status
            ));
        }
    }

    let proxied =
        |gas: U256| legacy_call(spec, PROXY, proxy_calldata(case.address, gas, &case.input));
    let all_gas = match &reference {
        None => proxy_output(true, &[]),
        Some(Ok((_, output))) => proxy_output(true, output),
        Some(Err(_)) => proxy_output(false, &[]),
    };
    check_proxied(&format!("{label} proxied"), &proxied(U256::MAX), &all_gas, failures);

    if let Some(Ok((cost, output))) = &reference {
        let exact = proxied(U256::from(*cost));
        check_proxied(&format!("{label} exact gas"), &exact, &proxy_output(true, output), failures);
        if *cost > 0 {
            let below = proxied(U256::from(cost - 1));
            let label = format!("{label} one gas below exact");
            check_proxied(&label, &below, &proxy_output(false, &[]), failures);
        }
    }
}

/// Checks every case at every spec.
#[track_caller]
fn check_cases(cases: &Cases) {
    let mut failures = Vec::new();
    for spec in OpSpecId::ALL {
        for case in &cases.0 {
            check_case(spec, case, &mut failures);
        }
    }
    assert_no_failures(&failures);
}

#[track_caller]
fn assert_no_failures(failures: &[String]) {
    const SHOWN: usize = 60;
    assert!(
        failures.is_empty(),
        "{} failures (first {}):\n{}",
        failures.len(),
        SHOWN.min(failures.len()),
        failures[..SHOWN.min(failures.len())].join("\n")
    );
}

const fn word(value: U256) -> [u8; 32] {
    value.to_be_bytes()
}

/// secp256k1 group order.
const SECP256K1_N: [u8; 32] =
    hex!("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141");

/// go-ethereum's `ValidKey` vector.
const ECRECOVER_VALID: [u8; 128] = hex!(
    "18c547e4f7b0f325ad1e56f57e26c745b09a3e503d86e00e5255ff7f715d3d1c"
    "000000000000000000000000000000000000000000000000000000000000001c"
    "73b1693892219d736caba55bdb67216e485557ea6b6af75f37096c9aa6a5a75f"
    "eeb940b1d03b21e36b0e47e79769f095fe2ab855bd91e3a38756b7d75a9c4549"
);
const ECRECOVER_VALID_OUTPUT: [u8; 32] =
    hex!("000000000000000000000000a94f5374fce5edbc8e2a8697c15331677e6ebf0b");

/// The pattern of the hash precompile vectors of evm2's benchmark data.
const HASH_INPUT_256: [u8; 256] = hex!(
    "9d79b1a37f31801cd11a6706fb40d6bd57526846903bb13ede562439e9c1b823"
    "a96089bca71f3d1a6d2d3cadb3669cbd50e165e434249d8b829f411669842a97"
    "9911036cf3e822086ecaa0075a69fc178ba8f83718aa8f3bd1f65e8144e61d9a"
    "b30fcb06a6c1ad8f2906e732b10f4db789d35ea68c088ab3f648818ba4a6656b"
    "e0cb6e382a5dff72ac1dda96908137478bd536cf4b778ade1fe7a9010b3341c2"
    "bd2b4acec46edf287a43b9b21175306c76a81a57899322473081cd277bcd1e37"
    "63ea0bf5ee5974c3790f2b56ed732a1a1131be177dea42619767c2188e12e65b"
    "1364f5d8717b0d5803ca8d9aa6a3b7437ff59fce63911f0bd0b3cfba66de9c75"
);

/// The BN254 base field modulus.
const BN254_P: [u8; 32] = hex!("30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47");
/// The BN254 scalar field modulus.
const BN254_R: [u8; 32] = hex!("30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001");

const BN254_ADD_VALID: [u8; 128] = hex!(
    "18b18acfb4c2c30276db5411368e7185b311dd124691610c5d3b74034e093dc9"
    "063c909c4720840cb5134cb9f59fa749755796819658d32efc0d288198f37266"
    "07c2b7f58a84bd6145f00c9c2bc0bb1a187f20ff2c92963a88019e7c6a014eed"
    "06614e20c147e940f2d70da3f74c9a17df361706a4485c742bd6788478fa17d7"
);
const BN254_ADD_VALID_OUTPUT: [u8; 64] = hex!(
    "2243525c5efd4b9c3d3c45ac0ca3fe4dd85e830a4ce6b65fa1eeaee202839703"
    "301d1d33be6da8e509df21cc35964723180eed7532537db9ae5e7d48f195c915"
);
/// The G1 point `(1, p - 2)`, and twice that point.
const BN254_G1_NEG_GEN: [u8; 64] = hex!(
    "0000000000000000000000000000000000000000000000000000000000000001"
    "30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd45"
);
const BN254_G1_NEG_GEN_DOUBLE: [u8; 64] = hex!(
    "030644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd3"
    "1a76dae6d3272396d0cbe61fced2bc532edac647851e3ac53ce1cc9c7e645a83"
);
/// The G1 point `(p - 1, sqrt(2))`.
const BN254_G1_MAX_X: [u8; 64] = hex!(
    "30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd46"
    "279d7bc4e184e3a57f5fa684690c6df6b484a7f1daa1de608d266a2a4be6593f"
);
const BN254_MUL_VALID: [u8; 96] = hex!(
    "2bd3e6d0f3b142924f5ca7b49ce5b9d54c4703d7ae5648e61d02268b1a0a9fb7"
    "21611ce0a6af85915e2f1d70300909ce2e49dfad4a4619c8390cae66cefdb204"
    "00000000000000000000000000000000000000000000000011138ce750fa15c2"
);
const BN254_MUL_VALID_OUTPUT: [u8; 64] = hex!(
    "070a8d6a982153cae4be29d434e8faef8a47b274a053f5a4ee2a6c9c13c31e5c"
    "031b8ce914eba3a9ffb989f9cdd5b0f01943074bf4f0f315690ec3cec6981afc"
);
const BN254_MUL_ETHPANDAOPS: [u8; 96] = hex!(
    "089142debb13c461f61523586a60732d8b69c5b38a3380a74da7b2961d867dbf"
    "2d5fc7bbc013c16d7945f190b232eacc25da675c0eb093fe6b9f1b4b4e107b36"
    "25f8c89ea3437f44f8fc8b6bfbb6312074dc6f983809a5e809ff4e1d076dd585"
);
/// Two pairs whose pairing product is the identity.
const BN254_PAIR_VALID: [u8; 384] = hex!(
    "1c76476f4def4bb94541d57ebba1193381ffa7aa76ada664dd31c16024c43f59"
    "3034dd2920f673e204fee2811c678745fc819b55d3e9d294e45c9b03a76aef41"
    "209dd15ebff5d46c4bd888e51a93cf99a7329636c63514396b4a452003a35bf7"
    "04bf11ca01483bfa8b34b43561848d28905960114c8ac04049af4b6315a41678"
    "2bb8324af6cfc93537a2ad1a445cfd0ca2a71acd7ac41fadbf933c2a51be344d"
    "120a2a4cf30c1bf9845f20c6fe39e07ea2cce61f0c9bb048165fe5e4de877550"
    "111e129f1cf1097710d41c4ac70fcdfa5ba2023c6ff1cbeac322de49d1b6df7c"
    "2032c61a830e3c17286de9462bf242fca2883585b93870a73853face6a6bf411"
    "198e9393920d483a7260bfb731fb5d25f1aa493335a9e71297e485b7aef312c2"
    "1800deef121f1e76426a00665e5c4479674322d4f75edadd46debd5cd992f6ed"
    "090689d0585ff075ec9e99ad690c3395bc4b313370b38ef355acdadcd122975b"
    "12c85ea5db8c6deb4aab71808dcb408fe3d1e7690c43d37b4ce6cc0166fa7daa"
);
/// The EIP-197 vector of `op-revm`'s accelerated pairing tests: two pairs whose pairing product is
/// the identity.
const BN254_PAIR_IDENTITY: [u8; 384] = hex!(
    "2cf44499d5d27bb186308b7af7af02ac5bc9eeb6a3d147c186b21fb1b76e18da"
    "2c0f001f52110ccfe69108924926e45f0b0c868df0e7bde1fe16d3242dc715f6"
    "1fb19bb476f6b9e44e2a32234da8212f61cd63919354bc06aef31e3cfaff3ebc"
    "22606845ff186793914e03e21df544c34ffe2f2f3504de8a79d9159eca2d98d9"
    "2bd368e28381e8eccb5fa81fc26cf3f048eea9abfdd85d7ed3ab3698d63e4f90"
    "2fe02e47887507adf0ff1743cbac6ba291e66f59be6bd763950bb16041a0a85e"
    "0000000000000000000000000000000000000000000000000000000000000001"
    "30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd45"
    "1971ff0471b09fa93caaf13cbf443c1aede09cc4328f5a62aad45f40ec133eb4"
    "091058a3141822985733cbdddfed0fd8d6c104e9e9eff40bf5abfef9ab163bc7"
    "2a23af9a5ce2ba2796c1f4e453a370eb0af8c212d9dc9acd8fc02c2e907baea2"
    "23a8eb0b0996252cb548a4487da97b02422ebc0e834613f954de6c7e0afdc1fc"
);
/// A G2 point on the twist but not in the subgroup, after the G1 point `(1, 2)`.
const BN254_PAIR_G2_NOT_IN_SUBGROUP: [u8; 192] = hex!(
    "0000000000000000000000000000000000000000000000000000000000000001"
    "0000000000000000000000000000000000000000000000000000000000000002"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "0000000000000000000000000000000000000000000000000000000000000001"
    "0d1271953ed9ea0836846e70a1934187998c7f790cb4d7511b7f8da82de048a4"
    "2869111d5381f072f8e2728fdb825a51aadd70e52c9830e9ab4b871c0531f1bb"
);
/// A G2 subgroup point, and G2 points of the twist whose order involves the cofactor `2p - r`.
const BN254_G2_SUBGROUP: [u8; 128] = hex!(
    "09cc2377cd92f79de395306be74f05cfaeaed3991fa542fce5883ba8044c14e7"
    "2c60c657a11d6593a04248c80112e79c348a4d18af6c5087ecc3c5e28149c3ed"
    "05ae74f920dc46a6170e7d3c52e6327fc85c17bdf5cada2b9e41542f0311fd10"
    "24667477acf930cad522366478365c806828422b23d0bb5ff3da77e364406fd2"
);
const BN254_G2_TORSION: [[u8; 128]; 3] = [
    hex!(
        "213ff81b7dc63d686334374756bcc72559a94293a74ae4e6d81ed31d271ef261"
        "070f17cc5537848d6ab2d204a9a904d495005b666bb1c99b05058a066373c695"
        "2d1e1ce0cfe183e0b657ad0714c20e98772dae710c210d3c720b0c4c6513ab35"
        "2c32b900d54734063b8fe7d88c403468fcf1d6a2d3883e036650d7e4b48781da"
    ),
    hex!(
        "02910f1cd7433ab639c66ed45bb92d38ea934b571bd12db6cabf0d24cc756aac"
        "29dc6a249374c383c9b6297416f88ab0bfb6ff933014a266e2f2940ebd8d27bd"
        "0578f8545688a055a19ee79acd1808d61e78252bdd98281e4c2b4db0807e2945"
        "148c5480fedb5531e57ae91c8846e26b5244f60728163581f62a6410dee6cde1"
    ),
    hex!(
        "047062e2a3bca5ee01cd14dc29049f4c97f0fac6e4124e3e26f12a0a4a272c70"
        "1b7e74bfd226cbaa83a37e69e600698dfa9adcc5c359fcfa0943ad5ca68f83a5"
        "007c24e9e200f9fca90f4d0c4d86c32b4df7f06e4765fb308ed40ea8a133c07d"
        "18d8037fb8ccf781153cb8ca7287fb3be9015a6ed2ea0feba2c59ad40a35b378"
    ),
];

/// EIP-152 test vector 5: 12 rounds.
const BLAKE2F_12_ROUNDS: [u8; 213] = hex!(
    "0000000c48c9bdf267e6096a3ba7ca8485ae67bb2bf894fe72f36e3cf1361d5f3af54fa5d182e6ad7f520e511f6c3e2b8c68059b6bbd41fbabd9831f79217e1319cde05b"
    "6162630000000000000000000000000000000000000000000000000000000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "0300000000000000000000000000000001"
);
const BLAKE2F_12_ROUNDS_OUTPUT: [u8; 64] = hex!(
    "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d1"
    "7d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
);

/// The c-kzg-4844 `verify_kzg_proof_case_correct_proof_4_4` vector.
const KZG_VALID: [u8; 192] = hex!(
    "01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b"
    "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000"
    "1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9"
    "8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7"
    "a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
);
const KZG_ETHPANDAOPS: [u8; 192] = hex!(
    "01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b"
    "564c0a11a0f704f4fc3e8acfe0f8245f0ad1347b378fbf96e206da11a5d36306"
    "24d25032e67a7e6a4910df5834b8fe70e6bcfeeac0352434196bdf4b2485d5a1"
    "8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7"
    "873033e038326e87ed3e1276fd140253fa08e9fc25fb2d9a98527fc22a2c9612fbeafdad446cbc7bcdbdcd780af2c16a"
);
/// `FIELD_ELEMENTS_PER_BLOB ++ BLS_MODULUS`.
const KZG_OUTPUT: [u8; 64] = hex!(
    "0000000000000000000000000000000000000000000000000000000000001000"
    "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001"
);
/// The BLS12-381 scalar field modulus.
const BLS_R: [u8; 32] = hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001");
const KZG_INFINITY_COMMITMENT: [u8; 48] = hex!(
    "c00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
);
const KZG_INFINITY_VERSIONED_HASH: [u8; 32] =
    hex!("010657f37554c781402a22917dee2f75def7ab966d7b770905398eba3c444014");
/// `[5]G1`: the commitment of the constant polynomial 5.
const KZG_FIVE_COMMITMENT: [u8; 48] = hex!(
    "b0e7791fb972fe014159aa33a98622da3cdc98ff707965e536d8636b5fcc5ac7a91a8c46e59a00dca575af0f18fb13dc"
);
const KZG_FIVE_VERSIONED_HASH: [u8; 32] =
    hex!("01cdcb18824446fa3041b29d7d3b5abc4152b417cb6814d7fd1852fa2511a64e");
/// The compressed point with x = 0 and no infinity flag.
const KZG_X_ZERO_COMMITMENT: [u8; 48] = hex!(
    "800000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
);
const KZG_X_ZERO_VERSIONED_HASH: [u8; 32] =
    hex!("014732870ddbc05bc4139e0a6e09e88d9d7a020ca65cd3e11cf9f8df7d87afbc");
/// The compressed infinity with the sort flag set, which is not a valid encoding.
const KZG_BAD_FLAGS_COMMITMENT: [u8; 48] = hex!(
    "e00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
);
const KZG_BAD_FLAGS_VERSIONED_HASH: [u8; 32] =
    hex!("01d7b0f53eb74c51dffb427e2ead7fad7ea36e113aec7e9267c1502223c6a5c7");

/// The BLS12-381 base field modulus, padded to 64 bytes.
const BLS_P_PADDED: [u8; 64] = hex!(
    "00000000000000000000000000000000"
    "1a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaab"
);
/// The BLS12-381 G1 generator.
const BLS_G1: [u8; 128] = hex!(
    "0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
    "0000000000000000000000000000000008b3f481e3aaa0f1a09e30ed741d8ae4fcf5e095d5d00af600db18cb2c04b3edd03cc744a2888ae40caa232946c5e7e1"
);
const BLS_G1_NEG: [u8; 128] = hex!(
    "0000000000000000000000000000000017f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb"
    "00000000000000000000000000000000114d1d6855d545a8aa7d76c8cf2e21f267816aef1db507c96655b9d5caac42364e6f38ba0ecb751bad54dcd6b939c2ca"
);
const BLS_G1_NOT_IN_SUBGROUP: [u8; 128] = hex!(
    "0000000000000000000000000000000000a1ecb07124951270576b9b2638d20f4aedd5932106b682ddc5f84701ed844edb57bcc0499a6c02e9abbf2e12b06638"
    "0000000000000000000000000000000019c9baf3c9d0f00fbb9126e9039f177ff780fc5810f96558beb0c77e32d7b07c27c712c9a71e6f6417861e6ec0ba0778"
);
const BLS_G1_JSON_A: [u8; 128] = hex!(
    "000000000000000000000000000000000e8665724fa74bb34215b1d774a93d6958fbcee1bf34fdd20b2f71cf312bcd087c3880af08593ac95b4e85624d72794f"
    "000000000000000000000000000000000b550f3c34a9753c632cf641c25ff4d5cf4fafe576e6ed0c2ac3c984df4139d75e474f493578ebeeb4497c4e40b0fa9f"
);
const BLS_G1_JSON_B: [u8; 128] = hex!(
    "0000000000000000000000000000000004f387c4a4ea043717a073ece1fdad218dc4c619799d76cfe3910c9d64fb76e87105c6ad822872c5a23a446ee333705c"
    "00000000000000000000000000000000076d882de6cde580e6f4146b6a7dcf1030b5d523a5909ed80dc4ba79818faf5b60dd0ba010ed68a9b2ba2037f350b70a"
);
const BLS_G1_ETHPANDAOPS: [u8; 128] = hex!(
    "00000000000000000000000000000000112b98340eee2777cc3c14163dea3ec97977ac3dc5c70da32e6e87578f44912e902ccef9efe28d4a78b8999dfbca9426"
    "00000000000000000000000000000000186b28d92356c4dfec4b5201ad099dbdede3781f8998ddf929b4cd7756192185ca7b8f4ef7088f813270ac3d48868a21"
);
/// The BLS12-381 G2 generator.
const BLS_G2: [u8; 256] = hex!(
    "00000000000000000000000000000000024aa2b2f08f0a91260805272dc51051c6e47ad4fa403b02b4510b647ae3d1770bac0326a805bbefd48056c8c121bdb8"
    "0000000000000000000000000000000013e02b6052719f607dacd3a088274f65596bd0d09920b61ab5da61bbdc7f5049334cf11213945d57e5ac7d055d042b7e"
    "000000000000000000000000000000000ce5d527727d6e118cc9cdc6da2e351aadfd9baa8cbdd3a76d429a695160d12c923ac9cc3baca289e193548608b82801"
    "000000000000000000000000000000000606c4a02ea734cc32acd2b02bc28b99cb3e287e85a763af267492ab572e99ab3f370d275cec1da1aaa9075ff05f79be"
);
const BLS_G2_NOT_IN_SUBGROUP: [u8; 256] = hex!(
    "0000000000000000000000000000000000ffce78f4a649e224c7cfce1239c01c4333e1189a5ce291644e04c25e3ffb75478453b018dd5bccd5ace87581cc5fff"
    "0000000000000000000000000000000000a03d0d736533784843fe492a4eedfa7a0e44fe99775726e8e2a0edfa2ef4eee106d84f5f8bcfd8a397af86032ff20b"
    "0000000000000000000000000000000018fcaf35ae50aa9e61720833502a8f8bcfe044ffeaf0d77a3ed38ccf90d7d2c59d420df502701214c47d72256c451de9"
    "000000000000000000000000000000001833aee80e1ebf865ec2464f66ce2610489af66a2a936144f092de84f33c0a6d892d6958531efdfe39c79f8c9bc460a6"
);
const BLS_G2_JSON_A: [u8; 256] = hex!(
    "0000000000000000000000000000000005b1166f1722d0fb9c388448392fcbf632a2c650582a4f21ecef35618e7ebfa453376b2377988ef3a36b66cc47a1eaa1"
    "000000000000000000000000000000000a7c21ea5b200e164a4519f911cf54e0d6d3054a9f89c48aa59a8597971e35a8457b9c0b9beb4fdc51406de72687642c"
    "000000000000000000000000000000000506ef8726fdc1fb7ee3a877219790ea87b1d4596d6c4ab8bbb436a138249a97c13044f7af4dd637a752c010d8d29e25"
    "0000000000000000000000000000000001afbd552adb578442874b259d6960b24581f9df2b905408177c4997a2db5eb84cea9e4a83538d9adff9275456744313"
);
const BLS_G2_JSON_B: [u8; 256] = hex!(
    "0000000000000000000000000000000004293f55118edfc37765fb4f298c0b759288ec15388e9f3bddeffdb63cedcb89291c0251bda3a103e6f47177478ad928"
    "000000000000000000000000000000000c1dec9b04b00592ce57c1ca3e2b10eaa9d18b9e94bba6fd6c49306a0ebe55eac8097b5cbc921f7d006775cac8e82c8e"
    "000000000000000000000000000000000a710bfb8089097afd6c132ce7ca33dfdae2792b07aaae61523e16b2fdc494533dfa924727f78835e98b5ed26ee96af7"
    "0000000000000000000000000000000008add6d89674628edc0149b53c546f39ffd15789143491db1bd8e33b7c5bfeba79a4c9ea770cfaf2e16a4f08dd39e37e"
);
const BLS_G2_ETHPANDAOPS: [u8; 256] = hex!(
    "00000000000000000000000000000000103121a2ceaae586d240843a398967325f8eb5a93e8fea99b62b9f88d8556c80dd726a4b30e84a36eeabaf3592937f27"
    "00000000000000000000000000000000086b990f3da2aeac0a36143b7d7c824428215140db1bb859338764cb58458f081d92664f9053b50b3fbd2e4723121b68"
    "000000000000000000000000000000000f9e7ba9a86a8f7624aa2b42dcc8772e1af4ae115685e60abc2c9b90242167acef3d0be4050bf935eed7c3b6fc7ba77e"
    "000000000000000000000000000000000d22c3652d0dc6f0fc9316e14268477c2049ef772e852108d269d9c38dba1d4802e8dae479818184c08f9a569d878451"
);
const BLS_SCALAR_JSON_1: [u8; 32] =
    hex!("14d3a6acc4cdfd806b9eaecc8a8cb4ef316388cc2271e0d5de8d7637bf0d3c36");
const BLS_SCALAR_JSON_2: [u8; 32] =
    hex!("620da4f2cc40c303d0f361c1b8d7e6b8de13acaf4f309a3f97158c9418f4a90f");
const BLS_SCALAR_JSON_3: [u8; 32] =
    hex!("6018b24ba30421914909bb3bf8162c2f6b8f92bc2c269b3f60648e5426d25f74");
/// `r - 1`.
const BLS_SCALAR_ETHPANDAOPS: [u8; 32] =
    hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000");
/// The `pairing_1` and `pairing_2` vectors of evm2's benchmark data.
const BLS_PAIRING_1: [u8; 384] = hex!(
    "000000000000000000000000000000000e8665724fa74bb34215b1d774a93d6958fbcee1bf34fdd20b2f71cf312bcd087c3880af08593ac95b4e85624d72794f"
    "000000000000000000000000000000000b550f3c34a9753c632cf641c25ff4d5cf4fafe576e6ed0c2ac3c984df4139d75e474f493578ebeeb4497c4e40b0fa9f"
    "0000000000000000000000000000000007b21cf99f2219e1f5d6c4caf64f5c4a7dda3a2591134bfa197fe9cf13084a8a28b7fc3582dda0a9ff940a0b45e92af2"
    "0000000000000000000000000000000001c69ee51f189bd415725ba91b830afb324e645354915308c35e7b552367d4a13221787dbc245c16ea0ac12d50038888"
    "000000000000000000000000000000000d23e179c8ac6eff440336c6f1b0487bbe237507f6627d859be68a0c4484e846ac235251642bb7186e0a4ee0a0eb9c99"
    "0000000000000000000000000000000007b9455e670d9e55c5885e685e3814f8f47a180ec6e300819d87f5f8becc0250a6a995447ae8be9d1cc885ee8c166ca9"
);
const BLS_PAIRING_2: [u8; 768] = hex!(
    "000000000000000000000000000000000e8665724fa74bb34215b1d774a93d6958fbcee1bf34fdd20b2f71cf312bcd087c3880af08593ac95b4e85624d72794f"
    "000000000000000000000000000000000b550f3c34a9753c632cf641c25ff4d5cf4fafe576e6ed0c2ac3c984df4139d75e474f493578ebeeb4497c4e40b0fa9f"
    "0000000000000000000000000000000013f44c4443ea57907ae5b33ad70c9d301469409b8bef52dca68c6f3a3333385b1620bb5dc9babebcade34b0d0b70edf4"
    "000000000000000000000000000000000b8ad9d0411e18f612f4f10b338305ac06d065199226a6cc1322a3d2aa9305897c3f74e0767b7ab3a14cb294a968c624"
    "0000000000000000000000000000000017d01e240d20dce8d1a42587d935cc29f0a3de1fff49e4bbdfae14ed9b83519bbda4210c2252b2cb8a9de4420d341f54"
    "0000000000000000000000000000000011bf23673ab26ce1b70b61e20a97b6e1dcdc23e1e6a6ec22a85bc8ecfa8349764b562bd2a7095798a938a7c88fb0add6"
    "0000000000000000000000000000000004f387c4a4ea043717a073ece1fdad218dc4c619799d76cfe3910c9d64fb76e87105c6ad822872c5a23a446ee333705c"
    "00000000000000000000000000000000076d882de6cde580e6f4146b6a7dcf1030b5d523a5909ed80dc4ba79818faf5b60dd0ba010ed68a9b2ba2037f350b70a"
    "0000000000000000000000000000000002b757b2f61627af458048c4d9a6752f9809fc09e935aef3682a04f3d76ed03531aa29defb5a4fd938607417beb5b747"
    "0000000000000000000000000000000008c8a958443c146c28c366f6803c308ecdfbcc451b3880aa37f8a4de44c8c695f06849319d9fcce123eb58ffc686af4a"
    "000000000000000000000000000000000e14cd36e56f1109ed8640a345c387a8558a1cac4e5a72b7caade22f5d74d7431e420bbdf0b63d5643f154852113a2d2"
    "000000000000000000000000000000000bbeddf84fd6d6285992a40f49dd44827335c5bd929256cc6a7901b7798309b8ad181dc1338fbad56440c642fee40686"
);
const BLS_FP_JSON: [u8; 64] = hex!(
    "0000000000000000000000000000000016f6b59f8df4344269685680b9e2e3750321051ca0f8e064d480e2a57f07073e609993e1667326b477ddb78ac52b3e8a"
);
const BLS_FP2_JSON_C1: [u8; 64] = hex!(
    "000000000000000000000000000000000fe06fc6b10b4bd2b7f217c5a107c0edaa2c6fc87ab160fd6574d4fa3903871dd8d9f31f0d595bfeefc9b29a2d8ca0c3"
);
/// `p - 1`, padded.
const BLS_P_MINUS_ONE_PADDED: [u8; 64] = hex!(
    "000000000000000000000000000000001a0111ea397fe69a4b1ba7b6434bacd764774b84f38512bf6730d2a0f6b0f6241eabfffeb153ffffb9feffffffffaaaa"
);

/// The P-256 vectors of daimo-eth/p256-verifier that verify.
const P256_VALID: [[u8; 160]; 5] = [
    hex!(
        "4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4da73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d604aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff37618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e"
    ),
    hex!(
        "3fec5769b5cf4e310a7d150508e82fb8e3eda1c2c94c61492d3bd8aea99e06c9e22466e928fdccef0de49e3503d2657d00494a00e764fd437bdafa05f5922b1fbbb77c6817ccf50748419477e843d5bac67e6a70e97dde5a57e0c983b777e1ad31a80482dadf89de6302b1988c82c29544c9c07bb910596158f6062517eb089a2f54c9a0f348752950094d3228d3b940258c75fe2a413cb70baa21dc2e352fc5"
    ),
    hex!(
        "e775723953ead4a90411a02908fd1a629db584bc600664c609061f221ef6bf7c440066c8626b49daaa7bf2bcc0b74be4f7a1e3dcf0e869f1542fe821498cbf2de73ad398194129f635de4424a07ca715838aefe8fe69d1a391cfa70470795a80dd056866e6e1125aff94413921880c437c9e2570a28ced7267c8beef7e9b2d8d1547d76dfcf4bee592f5fefe10ddfb6aeb0991c5b9dbbee6ec80d11b17c0eb1a"
    ),
    hex!(
        "b5a77e7a90aa14e0bf5f337f06f597148676424fae26e175c6e5621c34351955289f319789da424845c9eac935245fcddd805950e2f02506d09be7e411199556d262144475b1fa46ad85250728c600c53dfd10f8b3f4adf140e27241aec3c2da3a81046703fccf468b48b145f939efdbb96c3786db712b3113bb2488ef286cdcef8afe82d200a5bb36b5462166e8ce77f2d831a52ef2135b2af188110beaefb1"
    ),
    hex!(
        "858b991cfd78f16537fe6d1f4afd10273384db08bdfc843562a22b0626766686f6aec8247599f40bfe01bec0e0ecf17b4319559022d4d9bf007fe929943004eb4866760dedf31b7c691f5ce665f8aae0bda895c23595c834fecc2390a5bcc203b04afcacbb4280713287a2d0c37e23f7513fab898f2c1fefa00ec09a924c335d9b629f1d4fb71901c3e59611afbfea354d101324e894c788d1c01f00b3c251b2"
    ),
];
const P256_JSON: [[u8; 160]; 2] = [
    hex!(
        "abababababababababababababababababababababababababababababababab474d0fa27e13db8e3cc654c6de6ebc97b812b63cefe3ca02debd8c8d3db5e2ad4fce5d4578e723626b5007cc54a2cafa2161ff123ab7af2a25c29c9c7405b3896ff03b949241ce1dadd43519e6960e0a85b41a69a05c328103aa2bce1594ca163c4f753a55bf01dc53f6c0b0c7eee78b40c6ff7d25a96e2282b989cef71c144a"
    ),
    hex!(
        "bb5a52f42f9c9261ed4361f59422a1e30036e7c32b270c8807a419feca6050232ba3a8be6b94d5ec80a6d9d1190a436effe50d85a1eee859b8cc6af9bd5c2e184cd60b855d442f5b3c7b11eb6c4e0ae7525fe710fab9aa7c77a67f79e6fadd762927b10512bae3eddcfe467828128bad2903269919f7086069c8c4df6c732838c7787964eaac00e5921fb1498a60f4606766b3d9685001558d1a974e7341513e"
    ),
];
/// The P-256 group order.
const P256_N: [u8; 32] = hex!("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
/// The P-256 base field modulus.
const P256_P: [u8; 32] = hex!("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff");

/// The moduli for which op-evm2's modexp computes `base^(p - 2) mod p` as a modular inverse.
const FERMAT_PRIMES: [[u8; 32]; 6] = [
    hex!("30644e72e131a029b85045b68181585d2833e84879b9709143e1f593f0000001"),
    hex!("30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47"),
    hex!("fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f"),
    hex!("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141"),
    hex!("ffffffff00000001000000000000000000000000ffffffffffffffffffffffff"),
    hex!("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551"),
];

fn ecrecover_cases() -> Cases {
    let mut cases = Cases::default();
    cases.add_known(ECRECOVER, "valid", ECRECOVER_VALID, ECRECOVER_VALID_OUTPUT);
    cases.add(
        ECRECOVER,
        "evm2 data",
        hex!(
            "d49526f5e96ad4786bb3450d1b7c7120bf27d3a03fe04ec70b2172137cf0a37e"
            "000000000000000000000000000000000000000000000000000000000000001c"
            "48db26fab78a5ebd57b9766e05d67d7378aa3d6a21dfcb367cef823556693671"
            "3812857c1115db79778526795242044d43c16313d7550ecd3ebecda53d88d34a"
        ),
    );
    cases.add(
        ECRECOVER,
        "ethpandaops",
        hex!(
            "38d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e"
            "000000000000000000000000000000000000000000000000000000000000001b"
            "38d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e"
            "789d1dd423d25f0772d2748d60f7e4b81bb14d086eba8e8e8efb6dcff8a4ae02"
        ),
    );
    cases.add_with_length_variants(ECRECOVER, "valid", &ECRECOVER_VALID);
    cases.add(ECRECOVER, "empty", Vec::new());
    let with = |offset: usize, bytes: &[u8]| {
        let mut input = ECRECOVER_VALID;
        input[offset..offset + bytes.len()].copy_from_slice(bytes);
        input
    };
    cases.add(ECRECOVER, "v = 27", with(63, &[27]));
    cases.add(ECRECOVER, "v = 29", with(63, &[29]));
    cases.add(ECRECOVER, "v = 0", with(63, &[0]));
    cases.add(ECRECOVER, "v with a high byte", with(32, &[1]));
    cases.add(ECRECOVER, "r = 0", with(64, &[0; 32]));
    cases.add(ECRECOVER, "s = 0", with(96, &[0; 32]));
    cases.add(ECRECOVER, "r = n", with(64, &SECP256K1_N));
    cases.add(ECRECOVER, "s = n", with(96, &SECP256K1_N));
    let n_minus_one = word(U256::from_be_bytes(SECP256K1_N) - U256::ONE);
    cases.add(ECRECOVER, "s = n - 1", with(96, &n_minus_one));
    cases.add(ECRECOVER, "hash = 0", with(0, &[0; 32]));
    cases.add(ECRECOVER, "all ones", [0xff; 128]);
    cases
}

fn hash_cases() -> Cases {
    let mut cases = Cases::default();
    let kilobyte: Vec<u8> = (0..1024u32).map(|i| (i * 7 + 3) as u8).collect();
    for address in [SHA256, RIPEMD160, IDENTITY] {
        for len in [0, 1, 31, 32, 33, 64, 256] {
            cases.add(address, format!("{len} bytes"), &HASH_INPUT_256[..len]);
        }
        cases.add(address, "1024 bytes", kilobyte.clone());
    }
    cases.add_known(
        SHA256,
        "empty, known",
        Vec::new(),
        hex!("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
    );
    cases.add_known(
        RIPEMD160,
        "empty, known",
        Vec::new(),
        hex!("0000000000000000000000009c1185a5c5e9fc54612808977ee8f548b2258d31"),
    );
    cases.add_known(IDENTITY, "256 bytes, known", HASH_INPUT_256, HASH_INPUT_256);
    cases
}

/// A modexp input with lengths and the payload that follows them.
fn modexp_raw(base_len: U256, exp_len: U256, mod_len: U256, payload: &[u8]) -> Vec<u8> {
    [&word(base_len)[..], &word(exp_len), &word(mod_len), payload].concat()
}

fn modexp(base: &[u8], exponent: &[u8], modulus: &[u8]) -> Vec<u8> {
    let len = |bytes: &[u8]| U256::from(bytes.len());
    modexp_raw(len(base), len(exponent), len(modulus), &[base, exponent, modulus].concat())
}

fn modexp_cases() -> Cases {
    let mut cases = Cases::default();
    let secp_p = FERMAT_PRIMES[2];
    let secp_p_minus_one = word(U256::from_be_bytes(secp_p) - U256::ONE);
    let one = word(U256::ONE);
    cases.add_known(MODEXP, "EIP-198 3^(p-1) mod p", modexp(&[3], &secp_p_minus_one, &secp_p), one);
    cases.add_known(
        MODEXP,
        "EIP-198 0^(p-1) mod p",
        modexp(&[], &secp_p_minus_one, &secp_p),
        [0; 32],
    );
    cases.add(MODEXP, "empty", Vec::new());
    cases.add(MODEXP, "zero lengths", modexp(&[], &[], &[]));
    cases.add(MODEXP, "zero modulus length", modexp(&[7; 100], &[9; 100], &[]));
    cases.add(MODEXP, "zero modulus", modexp(&[7], &[9], &[0; 32]));
    cases.add(MODEXP, "modulus one", modexp(&[7], &[9], &[1]));
    cases.add(MODEXP, "zero exponent", modexp(&[7], &[], &[13]));
    cases.add(
        MODEXP,
        "truncated payload",
        modexp_raw(U256::from(32), U256::from(32), U256::from(32), &[5; 40]),
    );
    cases.add(MODEXP, "truncated header", vec![0, 0, 0, 1]);
    cases.add(MODEXP, "exponent of 33 bytes", modexp(&[5; 32], &[0xff; 33], &[0xfd; 32]));
    cases.add(MODEXP, "exponent of 64 bytes", modexp(&[5; 32], &[0x80; 64], &[0xfd; 32]));
    cases.add(MODEXP, "exponent of 33 zero bytes", modexp(&[5; 32], &[0; 33], &[0xfd; 32]));
    cases.add(MODEXP, "even modulus", modexp(&[0xfe; 40], &[0x11; 8], &[0x10; 40]));
    for (name, input) in [
        (
            "marius_1_even",
            hex!(
                "0000000000000000000000000000000000000000000000000000000000000003"
                "00000000000000000000000000000000000000000000000000000000000000c1"
                "000000000000000000000000000000000000000000000000000000000000000c"
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe0"
                "00007d7d7d83828282348286877d7d827d407d797d7d7d7d7d7d7d7d7d7d7d5b"
                "0000000000000000000000000000000000000000000000000000000000000003"
                "0000000000000000000000000000000000000000000000000000000000000021"
                "000000000000000000000000000000000000000000000000000000000000000c"
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff40"
                "00007d7d7d83828282348286877d7d82"
            )
            .to_vec(),
        ),
        (
            "ethpandaops",
            hex!(
                "0000000000000000000000000000000000000000000000000000000000000020"
                "0000000000000000000000000000000000000000000000000000000000000020"
                "0000000000000000000000000000000000000000000000000000000000000020"
                "9d79b1a37f31801cd11a6706fb40d6bd57526846903bb13ede562439e9c1b823"
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff01"
            )
            .to_vec(),
        ),
        (
            "mod_even_32b_exp_256",
            modexp(&[0xff; 32], &[0xff; 32], &[[0xff; 31].as_slice(), &[0]].concat()),
        ),
        (
            "mod_odd_256b_exp_1024",
            modexp(&[0xff; 256], &[0xff; 128], &[[0xff; 255].as_slice(), &[1]].concat()),
        ),
    ] {
        cases.add(MODEXP, name, input);
    }

    // EIP-7823 limits each length to 1024 bytes from Osaka; EIP-7883 reprices.
    let small = [2u8, 3, 5];
    for (base_len, exp_len, mod_len) in [
        (1024, 1, 1),
        (1025, 1, 1),
        (1, 1024, 1),
        (1, 1025, 1),
        (1, 1, 1024),
        (1, 1, 1025),
        (1025, 0, 0),
        (0, 1025, 0),
        (0, 0, 1025),
    ] {
        let lengths = [base_len, exp_len, mod_len].map(U256::from);
        cases.add(
            MODEXP,
            format!("lengths {base_len}, {exp_len}, {mod_len}"),
            modexp_raw(lengths[0], lengths[1], lengths[2], &small),
        );
    }
    cases.add(MODEXP, "base and modulus of 1024 bytes", modexp(&[0xab; 1024], &[3], &[0xcd; 1024]));
    for (name, base_len, exp_len, mod_len) in [
        ("base length 2^64", U256::from(1) << 64, U256::ZERO, U256::ZERO),
        ("base length 2^64 - 1", U256::from(u64::MAX), U256::ZERO, U256::from(1)),
        ("modulus length 2^64", U256::ZERO, U256::ZERO, U256::from(1) << 64),
        ("modulus length 2^255", U256::from(1), U256::from(1), U256::from(1) << 255),
        ("exponent length 2^255, no base or modulus", U256::ZERO, U256::from(1) << 255, U256::ZERO),
        ("exponent length 2^64, modulus of 1 byte", U256::ZERO, U256::from(1) << 64, U256::from(1)),
        ("exponent length 2^32", U256::from(1), U256::from(1u64 << 32), U256::from(1)),
        ("all lengths maximal", U256::MAX, U256::MAX, U256::MAX),
    ] {
        cases.add(MODEXP, name, modexp_raw(base_len, exp_len, mod_len, &small));
    }

    // The inverse fast path of op-evm2: exponent p - 2 with a 32-byte modulus p.
    for (index, prime) in FERMAT_PRIMES.iter().enumerate() {
        let p = U256::from_be_bytes(*prime);
        let exponent = word(p - U256::from(2));
        let bases: [(&str, Vec<u8>); 9] = [
            ("0", word(U256::ZERO).to_vec()),
            ("1", word(U256::ONE).to_vec()),
            ("2", word(U256::from(2)).to_vec()),
            ("p - 1", word(p - U256::ONE).to_vec()),
            ("p", word(p).to_vec()),
            ("p + 1", word(p + U256::ONE).to_vec()),
            ("2^256 - 1", word(U256::MAX).to_vec()),
            ("one byte", vec![7]),
            ("empty", vec![]),
        ];
        for (name, base) in bases {
            let label = format!("inverse mod prime {index}, base {name}");
            cases.add(MODEXP, label, modexp(&base, &exponent, prime));
        }
        let padded_exponent = [&[0u8][..], &exponent].concat();
        cases.add(
            MODEXP,
            format!("inverse mod prime {index}, 33-byte exponent"),
            modexp(&word(U256::from(3)), &padded_exponent, prime),
        );
        let padded_modulus = [&[0u8][..], prime].concat();
        cases.add(
            MODEXP,
            format!("inverse mod prime {index}, 33-byte modulus"),
            modexp(&word(U256::from(3)), &exponent, &padded_modulus),
        );
        let base_33 = [&[1u8][..], &word(U256::from(3))].concat();
        cases.add(
            MODEXP,
            format!("inverse mod prime {index}, 33-byte base"),
            modexp(&base_33, &exponent, prime),
        );
        let exponent_minus_one = word(p - U256::from(3));
        cases.add(
            MODEXP,
            format!("prime {index}, exponent p - 3"),
            modexp(&word(U256::from(3)), &exponent_minus_one, prime),
        );
    }
    cases
}

fn bn254_cases() -> Cases {
    let mut cases = Cases::default();
    let g1_gen = [word(U256::ONE), word(U256::from(2))].concat();
    let infinity = [0u8; 64];

    cases.add_known(BN254_ADD, "valid", BN254_ADD_VALID, BN254_ADD_VALID_OUTPUT);
    cases.add_with_length_variants(BN254_ADD, "valid", &BN254_ADD_VALID);
    cases.add_known(
        BN254_ADD,
        "doubling",
        [BN254_G1_NEG_GEN, BN254_G1_NEG_GEN].concat(),
        BN254_G1_NEG_GEN_DOUBLE,
    );
    cases.add_known(BN254_ADD, "x = p - 1", [BN254_G1_MAX_X, infinity].concat(), BN254_G1_MAX_X);
    cases.add_known(
        BN254_ADD,
        "P + (-P)",
        [g1_gen.as_slice(), &BN254_G1_NEG_GEN].concat(),
        infinity,
    );
    cases.add_known(BN254_ADD, "empty", Vec::new(), infinity);
    cases.add_known(BN254_ADD, "zeros", [0; 128], infinity);
    cases.add(BN254_ADD, "not on curve", [0x11; 128]);
    cases.add(BN254_ADD, "x = p", BN254_P);
    cases.add(BN254_ADD, "short non-canonical", [0x40]);
    cases.add(BN254_ADD, "y = p", [word(U256::ONE), BN254_P].concat());

    cases.add_known(BN254_MUL, "valid", BN254_MUL_VALID, BN254_MUL_VALID_OUTPUT);
    cases.add_with_length_variants(BN254_MUL, "valid", &BN254_MUL_VALID);
    cases.add(
        BN254_MUL,
        "evm2 data",
        hex!(
            "18b18acfb4c2c30276db5411368e7185b311dd124691610c5d3b74034e093dc9"
            "063c909c4720840cb5134cb9f59fa749755796819658d32efc0d288198f37266"
            "06614e20c147e940f2d70da3f74c9a17df361706a4485c742bd6788478fa17d7"
        ),
    );
    cases.add(BN254_MUL, "ethpandaops", BN254_MUL_ETHPANDAOPS);
    cases.add_known(
        BN254_MUL,
        "times two",
        [BN254_G1_NEG_GEN.as_slice(), &word(U256::from(2))].concat(),
        BN254_G1_NEG_GEN_DOUBLE,
    );
    cases.add_known(BN254_MUL, "times r", [g1_gen.as_slice(), &BN254_R].concat(), infinity);
    cases.add(BN254_MUL, "times 2^256 - 1", [g1_gen.as_slice(), &word(U256::MAX)].concat());
    cases.add_known(BN254_MUL, "times zero", [g1_gen.as_slice(), &[0; 32]].concat(), infinity);
    cases.add_known(BN254_MUL, "empty", Vec::new(), infinity);
    cases.add(BN254_MUL, "not on curve", [[0x11; 64].as_slice(), &[0x0f; 32]].concat());
    cases.add(BN254_MUL, "short non-canonical", [0x40]);

    let one = word(U256::ONE);
    let g1_and = |g2: &[u8]| [g1_gen.as_slice(), g2].concat();
    let infinity_and = |g2: &[u8]| [infinity.as_slice(), g2].concat();
    cases.add_known(BN254_PAIR, "valid", BN254_PAIR_VALID, one);
    cases.add_known(BN254_PAIR, "EIP-197 identity", BN254_PAIR_IDENTITY, one);
    cases.add_with_length_variants(BN254_PAIR, "valid", &BN254_PAIR_VALID);
    cases.add(BN254_PAIR, "first pair of valid", &BN254_PAIR_VALID[..192]);
    cases.add_known(BN254_PAIR, "empty", Vec::new(), one);
    cases.add_known(BN254_PAIR, "one zero pair", [0; 192], one);
    cases.add_known(BN254_PAIR, "G1 at infinity", infinity_and(&BN254_PAIR_VALID[64..192]), one);
    cases.add_known(
        BN254_PAIR,
        "G2 at infinity",
        [&BN254_PAIR_VALID[..64], &[0; 128]].concat(),
        one,
    );
    cases.add(BN254_PAIR, "G2 not in subgroup", BN254_PAIR_G2_NOT_IN_SUBGROUP);
    cases.add_known(
        BN254_PAIR,
        "G1 at infinity, G2 in subgroup",
        infinity_and(&BN254_G2_SUBGROUP),
        one,
    );
    cases.add(BN254_PAIR, "G1 generator, G2 in subgroup", g1_and(&BN254_G2_SUBGROUP));
    for (index, torsion) in BN254_G2_TORSION.iter().enumerate() {
        cases.add(BN254_PAIR, format!("G1 at infinity, G2 torsion {index}"), infinity_and(torsion));
        cases.add(BN254_PAIR, format!("G1 generator, G2 torsion {index}"), g1_and(torsion));
    }
    cases.add(BN254_PAIR, "not on curve", [0x11; 192]);
    let mut non_canonical = [0u8; 192];
    non_canonical[0] = 0x40;
    cases.add(BN254_PAIR, "non-canonical G1", non_canonical);
    cases.add(
        BN254_PAIR,
        "G2 coordinate = p",
        infinity_and(&[BN254_P, [0; 32], [0; 32], [0; 32]].concat()),
    );
    cases.add(BN254_PAIR, "191 bytes", [0x11; 191]);
    cases.add(
        BN254_PAIR,
        "three valid pairs",
        [&BN254_PAIR_VALID[..], &BN254_PAIR_VALID[..192]].concat(),
    );
    cases
}

fn blake2f_cases() -> Cases {
    let mut cases = Cases::default();
    cases.add_known(BLAKE2F, "EIP-152 12 rounds", BLAKE2F_12_ROUNDS, BLAKE2F_12_ROUNDS_OUTPUT);
    cases.add_with_length_variants(BLAKE2F, "12 rounds", &BLAKE2F_12_ROUNDS);
    let with_rounds = |rounds: u32| {
        let mut input = BLAKE2F_12_ROUNDS;
        input[..4].copy_from_slice(&rounds.to_be_bytes());
        input
    };
    for rounds in [0, 1, 2, 1024, 100_000, u32::MAX] {
        cases.add(BLAKE2F, format!("{rounds} rounds"), with_rounds(rounds));
    }
    let mut not_final = BLAKE2F_12_ROUNDS;
    not_final[212] = 0;
    cases.add(BLAKE2F, "not final", not_final);
    let mut bad_flag = BLAKE2F_12_ROUNDS;
    bad_flag[212] = 2;
    cases.add(BLAKE2F, "final flag 2", bad_flag);
    cases.add(BLAKE2F, "empty", Vec::new());
    cases
}

fn kzg_input(
    versioned_hash: &[u8; 32],
    z: &[u8; 32],
    y: &[u8; 32],
    commitment: &[u8; 48],
) -> Vec<u8> {
    let proof = KZG_INFINITY_COMMITMENT;
    [versioned_hash.as_slice(), z, y, commitment, &proof].concat()
}

fn kzg_cases() -> Cases {
    let mut cases = Cases::default();
    cases.add_known(KZG, "c-kzg correct proof", KZG_VALID, KZG_OUTPUT);
    cases.add_known(KZG, "ethpandaops", KZG_ETHPANDAOPS, KZG_OUTPUT);
    cases.add_with_length_variants(KZG, "c-kzg correct proof", &KZG_VALID);
    cases.add(KZG, "empty", Vec::new());
    let r_minus_one = word(U256::from_be_bytes(BLS_R) - U256::ONE);
    cases.add_known(
        KZG,
        "infinity commitment and proof",
        kzg_input(&KZG_INFINITY_VERSIONED_HASH, &r_minus_one, &[0; 32], &KZG_INFINITY_COMMITMENT),
        KZG_OUTPUT,
    );
    cases.add_known(
        KZG,
        "constant polynomial 5",
        kzg_input(
            &KZG_FIVE_VERSIONED_HASH,
            &word(U256::from(3)),
            &word(U256::from(5)),
            &KZG_FIVE_COMMITMENT,
        ),
        KZG_OUTPUT,
    );
    cases.add(
        KZG,
        "constant polynomial 5, wrong y",
        kzg_input(
            &KZG_FIVE_VERSIONED_HASH,
            &word(U256::from(3)),
            &word(U256::from(6)),
            &KZG_FIVE_COMMITMENT,
        ),
    );
    cases.add(
        KZG,
        "z = r",
        kzg_input(&KZG_INFINITY_VERSIONED_HASH, &BLS_R, &[0; 32], &KZG_INFINITY_COMMITMENT),
    );
    cases.add(
        KZG,
        "y = r",
        kzg_input(&KZG_INFINITY_VERSIONED_HASH, &[0; 32], &BLS_R, &KZG_INFINITY_COMMITMENT),
    );
    cases.add(
        KZG,
        "commitment with x = 0",
        kzg_input(&KZG_X_ZERO_VERSIONED_HASH, &[0; 32], &[0; 32], &KZG_X_ZERO_COMMITMENT),
    );
    cases.add(
        KZG,
        "commitment with bad flags",
        kzg_input(&KZG_BAD_FLAGS_VERSIONED_HASH, &[0; 32], &[0; 32], &KZG_BAD_FLAGS_COMMITMENT),
    );
    let mut wrong_version = KZG_VALID;
    wrong_version[0] = 2;
    cases.add(KZG, "version 2", wrong_version);
    let mut wrong_hash = KZG_VALID;
    wrong_hash[31] ^= 1;
    cases.add(KZG, "hash mismatch", wrong_hash);
    let mut wrong_y = KZG_VALID;
    wrong_y[95] ^= 1;
    cases.add(KZG, "wrong y", wrong_y);
    let mut wrong_proof = KZG_VALID;
    wrong_proof[191] ^= 1;
    cases.add(KZG, "wrong proof", wrong_proof);
    cases
}

fn msm_element(point: &[u8], scalar: &[u8; 32]) -> Vec<u8> {
    [point, scalar].concat()
}

/// `point` with a nonzero top padding byte.
fn with_padding_byte(point: &[u8]) -> Vec<u8> {
    let mut point = point.to_vec();
    point[0] = 1;
    point
}

fn bls_cases() -> Cases {
    let mut cases = Cases::default();
    let g1_inf = [0u8; 128];
    let g2_inf = [0u8; 256];
    let mut g1_off_curve = [0u8; 128];
    g1_off_curve[127] = 1;
    let mut g2_off_curve = [0u8; 256];
    g2_off_curve[255] = 1;
    let g1_x_p: Vec<u8> = [BLS_P_PADDED.as_slice(), &BLS_G1[64..]].concat();
    let one = word(U256::ONE);
    let zero = word(U256::ZERO);
    let r = BLS_R;
    let max = word(U256::MAX);

    let g1_add = |a: &[u8], b: &[u8]| [a, b].concat();
    cases.add(BLS_G1_ADD, "evm2 data", g1_add(&BLS_G1_JSON_A, &BLS_G1_JSON_B));
    cases.add(BLS_G1_ADD, "ethpandaops", g1_add(&BLS_G1, &BLS_G1_ETHPANDAOPS));
    cases.add_with_length_variants(
        BLS_G1_ADD,
        "evm2 data",
        &g1_add(&BLS_G1_JSON_A, &BLS_G1_JSON_B),
    );
    cases.add_known(BLS_G1_ADD, "P + infinity", g1_add(&BLS_G1, &g1_inf), BLS_G1);
    cases.add_known(BLS_G1_ADD, "infinity + infinity", g1_add(&g1_inf, &g1_inf), g1_inf);
    cases.add_known(BLS_G1_ADD, "P + (-P)", g1_add(&BLS_G1, &BLS_G1_NEG), g1_inf);
    cases.add(BLS_G1_ADD, "P + P", g1_add(&BLS_G1, &BLS_G1));
    cases.add(BLS_G1_ADD, "not in subgroup", g1_add(&BLS_G1_NOT_IN_SUBGROUP, &BLS_G1));
    cases.add(BLS_G1_ADD, "not on curve", g1_add(&g1_off_curve, &BLS_G1));
    cases.add(BLS_G1_ADD, "padding byte", g1_add(&BLS_G1, &with_padding_byte(&BLS_G1)));
    cases.add(BLS_G1_ADD, "x = p", g1_add(&g1_x_p, &BLS_G1));
    cases.add(BLS_G1_ADD, "empty", Vec::new());

    let msm_1 = msm_element(&BLS_G1_JSON_A, &BLS_SCALAR_JSON_1);
    let msm_2 = [
        msm_element(&BLS_G1_JSON_A, &BLS_SCALAR_JSON_2),
        msm_element(&BLS_G1_JSON_B, &BLS_SCALAR_JSON_3),
    ]
    .concat();
    cases.add(BLS_G1_MSM, "evm2 data 1", msm_1);
    cases.add(BLS_G1_MSM, "evm2 data 2", msm_2.clone());
    cases.add(BLS_G1_MSM, "evm2 data 2 times 64", msm_2.repeat(64));
    cases.add(BLS_G1_MSM, "ethpandaops", msm_element(&BLS_G1_ETHPANDAOPS, &BLS_SCALAR_ETHPANDAOPS));
    cases.add_with_length_variants(BLS_G1_MSM, "evm2 data 2", &msm_2);
    cases.add_known(BLS_G1_MSM, "P times 1", msm_element(&BLS_G1, &one), BLS_G1);
    cases.add_known(BLS_G1_MSM, "P times r", msm_element(&BLS_G1, &r), g1_inf);
    cases.add_known(BLS_G1_MSM, "P times 0", msm_element(&BLS_G1, &zero), g1_inf);
    cases.add(BLS_G1_MSM, "P times 2^256 - 1", msm_element(&BLS_G1, &max));
    cases.add_known(
        BLS_G1_MSM,
        "infinity times 5",
        msm_element(&g1_inf, &word(U256::from(5))),
        g1_inf,
    );
    cases.add(BLS_G1_MSM, "not in subgroup times 0", msm_element(&BLS_G1_NOT_IN_SUBGROUP, &zero));
    cases.add(BLS_G1_MSM, "not in subgroup times 1", msm_element(&BLS_G1_NOT_IN_SUBGROUP, &one));
    cases.add(BLS_G1_MSM, "not on curve times 0", msm_element(&g1_off_curve, &zero));
    cases.add(
        BLS_G1_MSM,
        "valid then not in subgroup",
        [msm_element(&BLS_G1, &one), msm_element(&BLS_G1_NOT_IN_SUBGROUP, &one)].concat(),
    );
    cases.add(BLS_G1_MSM, "padding byte", msm_element(&with_padding_byte(&BLS_G1), &one));
    cases.add(BLS_G1_MSM, "x = p", msm_element(&g1_x_p, &one));
    cases.add(BLS_G1_MSM, "empty", Vec::new());

    let g2_add = |a: &[u8], b: &[u8]| [a, b].concat();
    cases.add(BLS_G2_ADD, "evm2 data", g2_add(&BLS_G2_JSON_A, &BLS_G2_JSON_B));
    cases.add(BLS_G2_ADD, "ethpandaops", g2_add(&BLS_G2, &BLS_G2_ETHPANDAOPS));
    cases.add_with_length_variants(
        BLS_G2_ADD,
        "evm2 data",
        &g2_add(&BLS_G2_JSON_A, &BLS_G2_JSON_B),
    );
    cases.add_known(BLS_G2_ADD, "P + infinity", g2_add(&BLS_G2, &g2_inf), BLS_G2);
    cases.add_known(BLS_G2_ADD, "infinity + infinity", g2_add(&g2_inf, &g2_inf), g2_inf);
    cases.add(BLS_G2_ADD, "P + P", g2_add(&BLS_G2, &BLS_G2));
    cases.add(BLS_G2_ADD, "not in subgroup", g2_add(&BLS_G2_NOT_IN_SUBGROUP, &BLS_G2));
    cases.add(BLS_G2_ADD, "not on curve", g2_add(&g2_off_curve, &BLS_G2));
    cases.add(BLS_G2_ADD, "padding byte", g2_add(&BLS_G2, &with_padding_byte(&BLS_G2)));
    cases.add(
        BLS_G2_ADD,
        "x.c0 = p",
        g2_add(&[BLS_P_PADDED.as_slice(), &BLS_G2[64..]].concat(), &BLS_G2),
    );
    cases.add(BLS_G2_ADD, "empty", Vec::new());

    let g2_msm_1 = msm_element(
        &BLS_G2_JSON_A,
        &hex!("5a4f224598dffd4de7398be2e37b03b9c5bd56097fa2b595996bdea81eb36332"),
    );
    let g2_msm_2 = [
        msm_element(
            &BLS_G2_JSON_A,
            &hex!("4ac872f63a30dda41646f5728b5d707813ad76760064af7728844bb796f85e6f"),
        ),
        msm_element(
            &BLS_G2_JSON_B,
            &hex!("081043a00f86a58897ea61fa782346104061c695681c6441c5542f5aca6b33cb"),
        ),
    ]
    .concat();
    cases.add(BLS_G2_MSM, "evm2 data 1", g2_msm_1);
    cases.add(BLS_G2_MSM, "evm2 data 2", g2_msm_2.clone());
    cases.add(BLS_G2_MSM, "evm2 data 2 times 32", g2_msm_2.repeat(32));
    cases.add(BLS_G2_MSM, "ethpandaops", msm_element(&BLS_G2_ETHPANDAOPS, &BLS_SCALAR_ETHPANDAOPS));
    cases.add_with_length_variants(BLS_G2_MSM, "evm2 data 2", &g2_msm_2);
    cases.add_known(BLS_G2_MSM, "P times 1", msm_element(&BLS_G2, &one), BLS_G2);
    cases.add_known(BLS_G2_MSM, "P times r", msm_element(&BLS_G2, &r), g2_inf);
    cases.add(BLS_G2_MSM, "P times 2^256 - 1", msm_element(&BLS_G2, &max));
    cases.add_known(
        BLS_G2_MSM,
        "infinity times 5",
        msm_element(&g2_inf, &word(U256::from(5))),
        g2_inf,
    );
    cases.add(BLS_G2_MSM, "not in subgroup times 0", msm_element(&BLS_G2_NOT_IN_SUBGROUP, &zero));
    cases.add(BLS_G2_MSM, "not in subgroup times 1", msm_element(&BLS_G2_NOT_IN_SUBGROUP, &one));
    cases.add(BLS_G2_MSM, "not on curve times 0", msm_element(&g2_off_curve, &zero));
    cases.add(BLS_G2_MSM, "empty", Vec::new());

    let pair = |g1: &[u8], g2: &[u8]| [g1, g2].concat();
    cases.add(BLS_PAIRING, "evm2 data 1", BLS_PAIRING_1);
    cases.add(BLS_PAIRING, "evm2 data 2", BLS_PAIRING_2);
    cases.add_with_length_variants(BLS_PAIRING, "evm2 data 1", &BLS_PAIRING_1);
    cases.add_known(BLS_PAIRING, "e(G1, G2)", pair(&BLS_G1, &BLS_G2), zero);
    cases.add_known(
        BLS_PAIRING,
        "e(G1, G2) e(-G1, G2)",
        [pair(&BLS_G1, &BLS_G2), pair(&BLS_G1_NEG, &BLS_G2)].concat(),
        one,
    );
    cases.add_known(BLS_PAIRING, "e(infinity, G2)", pair(&g1_inf, &BLS_G2), one);
    cases.add_known(BLS_PAIRING, "e(G1, infinity)", pair(&BLS_G1, &g2_inf), one);
    cases.add(BLS_PAIRING, "G1 not in subgroup", pair(&BLS_G1_NOT_IN_SUBGROUP, &BLS_G2));
    cases.add(BLS_PAIRING, "G2 not in subgroup", pair(&BLS_G1, &BLS_G2_NOT_IN_SUBGROUP));
    cases.add(
        BLS_PAIRING,
        "G2 not in subgroup, G1 at infinity",
        pair(&g1_inf, &BLS_G2_NOT_IN_SUBGROUP),
    );
    cases.add(
        BLS_PAIRING,
        "G1 not in subgroup, G2 at infinity",
        pair(&BLS_G1_NOT_IN_SUBGROUP, &g2_inf),
    );
    cases.add(BLS_PAIRING, "G2 not on curve", pair(&BLS_G1, &g2_off_curve));
    cases.add(BLS_PAIRING, "padding byte", pair(&with_padding_byte(&BLS_G1), &BLS_G2));
    cases.add(BLS_PAIRING, "empty", Vec::new());

    let mut p_plus_one = BLS_P_PADDED;
    p_plus_one[63] += 1;
    cases.add(BLS_MAP_FP_TO_G1, "evm2 data", BLS_FP_JSON);
    cases.add(BLS_MAP_FP_TO_G1, "p - 1", BLS_P_MINUS_ONE_PADDED);
    cases.add_with_length_variants(BLS_MAP_FP_TO_G1, "evm2 data", &BLS_FP_JSON);
    cases.add(BLS_MAP_FP_TO_G1, "zero", [0; 64]);
    cases.add(BLS_MAP_FP_TO_G1, "p", BLS_P_PADDED);
    cases.add(BLS_MAP_FP_TO_G1, "p + 1", p_plus_one);
    cases.add(BLS_MAP_FP_TO_G1, "padding byte", with_padding_byte(&BLS_FP_JSON));
    cases.add(BLS_MAP_FP_TO_G1, "empty", Vec::new());

    let fp2 = |c0: &[u8], c1: &[u8]| [c0, c1].concat();
    cases.add(BLS_MAP_FP2_TO_G2, "evm2 data", fp2(&BLS_FP_JSON, &BLS_FP2_JSON_C1));
    cases.add(BLS_MAP_FP2_TO_G2, "p - 1", fp2(&BLS_P_MINUS_ONE_PADDED, &BLS_P_MINUS_ONE_PADDED));
    cases.add_with_length_variants(
        BLS_MAP_FP2_TO_G2,
        "evm2 data",
        &fp2(&BLS_FP_JSON, &BLS_FP2_JSON_C1),
    );
    cases.add(BLS_MAP_FP2_TO_G2, "zero", [0; 128]);
    cases.add(BLS_MAP_FP2_TO_G2, "c0 = p", fp2(&BLS_P_PADDED, &BLS_FP2_JSON_C1));
    cases.add(BLS_MAP_FP2_TO_G2, "c1 = p", fp2(&BLS_FP_JSON, &BLS_P_PADDED));
    cases.add(
        BLS_MAP_FP2_TO_G2,
        "padding byte",
        fp2(&BLS_FP_JSON, &with_padding_byte(&BLS_FP2_JSON_C1)),
    );
    cases.add(BLS_MAP_FP2_TO_G2, "empty", Vec::new());
    cases
}

fn p256_cases() -> Cases {
    let mut cases = Cases::default();
    let one = word(U256::ONE);
    for (index, input) in P256_VALID.iter().enumerate() {
        cases.add_known(P256VERIFY, format!("valid {index}"), *input, one);
        let mut wrong_message = *input;
        wrong_message[0] ^= 0x80;
        cases.add_known(P256VERIFY, format!("wrong message {index}"), wrong_message, Vec::new());
    }
    for (index, input) in P256_JSON.iter().enumerate() {
        cases.add(P256VERIFY, format!("evm2 data {index}"), *input);
    }
    let valid = P256_VALID[0];
    cases.add_with_length_variants(P256VERIFY, "valid", &valid);
    cases.add(P256VERIFY, "short", &valid[..17]);
    cases.add(P256VERIFY, "empty", Vec::new());
    let with = |offset: usize, bytes: &[u8; 32]| {
        let mut input = valid;
        input[offset..offset + 32].copy_from_slice(bytes);
        input
    };
    cases.add(P256VERIFY, "r = 0", with(32, &[0; 32]));
    cases.add(P256VERIFY, "s = 0", with(64, &[0; 32]));
    cases.add(P256VERIFY, "r = n", with(32, &P256_N));
    cases.add(P256VERIFY, "s = n", with(64, &P256_N));
    cases.add(P256VERIFY, "s all ones", with(64, &[0xff; 32]));
    cases.add(P256VERIFY, "public key x = p", with(96, &P256_P));
    let mut infinity_key = valid;
    infinity_key[96..].fill(0);
    cases.add(P256VERIFY, "public key at infinity", infinity_key);
    cases.add(P256VERIFY, "public key off curve", with(128, &[0x11; 32]));
    cases
}

#[test]
fn precompile_sets_match() {
    for spec in OpSpecId::ALL {
        let evm2: BTreeSet<Address> =
            op_precompile_map::<op_evm2::OpTx>(spec).addresses().collect();
        let revm: BTreeSet<Address> = OpPrecompiles::new_with_spec(revm_spec(spec))
            .precompiles()
            .addresses()
            .copied()
            .collect();
        assert_eq!(evm2, revm, "{spec:?}");

        let has = |fork| spec.is_enabled_in(fork);
        assert_eq!(evm2.contains(&KZG), has(OpSpecId::ECOTONE), "{spec:?}");
        assert_eq!(evm2.contains(&P256VERIFY), has(OpSpecId::FJORD), "{spec:?}");
        for address in [
            BLS_G1_ADD,
            BLS_G1_MSM,
            BLS_G2_ADD,
            BLS_G2_MSM,
            BLS_PAIRING,
            BLS_MAP_FP_TO_G1,
            BLS_MAP_FP2_TO_G2,
        ] {
            assert_eq!(evm2.contains(&address), has(OpSpecId::ISTHMUS), "{spec:?} {address}");
        }
        for address in [
            ECRECOVER, SHA256, RIPEMD160, IDENTITY, MODEXP, BN254_ADD, BN254_MUL, BN254_PAIR,
            BLAKE2F,
        ] {
            assert!(evm2.contains(&address), "{spec:?} {address}");
        }
    }
}

#[test]
fn limit_constants_match() {
    use op_revm::precompiles as revm_op;
    assert_eq!(bn254_pair::GRANITE_MAX_INPUT_SIZE, revm_op::bn254_pair::GRANITE_MAX_INPUT_SIZE);
    assert_eq!(bn254_pair::JOVIAN_MAX_INPUT_SIZE, revm_op::bn254_pair::JOVIAN_MAX_INPUT_SIZE);
    assert_eq!(bn254_pair::KARST_MAX_INPUT_SIZE, revm_op::bn254_pair::KARST_MAX_INPUT_SIZE);
    let pairs = [
        (
            bls12_381::ISTHMUS_G1_MSM_MAX_INPUT_SIZE,
            revm_op::bls12_381::ISTHMUS_G1_MSM_MAX_INPUT_SIZE,
        ),
        (
            bls12_381::ISTHMUS_G2_MSM_MAX_INPUT_SIZE,
            revm_op::bls12_381::ISTHMUS_G2_MSM_MAX_INPUT_SIZE,
        ),
        (
            bls12_381::ISTHMUS_PAIRING_MAX_INPUT_SIZE,
            revm_op::bls12_381::ISTHMUS_PAIRING_MAX_INPUT_SIZE,
        ),
        (bls12_381::JOVIAN_G1_MSM_MAX_INPUT_SIZE, revm_op::bls12_381::JOVIAN_G1_MSM_MAX_INPUT_SIZE),
        (bls12_381::JOVIAN_G2_MSM_MAX_INPUT_SIZE, revm_op::bls12_381::JOVIAN_G2_MSM_MAX_INPUT_SIZE),
        (
            bls12_381::JOVIAN_PAIRING_MAX_INPUT_SIZE,
            revm_op::bls12_381::JOVIAN_PAIRING_MAX_INPUT_SIZE,
        ),
        (bls12_381::LAGOON_G1_MSM_MAX_INPUT_SIZE, revm_op::bls12_381::LAGOON_G1_MSM_MAX_INPUT_SIZE),
        (bls12_381::LAGOON_G2_MSM_MAX_INPUT_SIZE, revm_op::bls12_381::LAGOON_G2_MSM_MAX_INPUT_SIZE),
        (
            bls12_381::LAGOON_PAIRING_MAX_INPUT_SIZE,
            revm_op::bls12_381::LAGOON_PAIRING_MAX_INPUT_SIZE,
        ),
    ];
    for (evm2, revm) in pairs {
        assert_eq!(evm2, revm);
    }
}

#[test]
fn ecrecover_parity() {
    check_cases(&ecrecover_cases());
}

#[test]
fn hash_and_identity_parity() {
    check_cases(&hash_cases());
}

#[test]
fn modexp_parity() {
    check_cases(&modexp_cases());
}

#[test]
fn modexp_pricing_per_fork() {
    let cheap = modexp(&[3], &[5], &[7]);
    let base_1025 = modexp_raw(U256::from(1025), U256::from(1), U256::from(1), &[2, 3, 5]);
    for spec in OpSpecId::ALL {
        let osaka = spec.is_enabled_in(OpSpecId::KARST);
        let cost = reference(spec, MODEXP, &cheap, u64::MAX).unwrap().unwrap().0;
        assert_eq!(cost, if osaka { 500 } else { 200 }, "{spec:?}");
        let result = reference(spec, MODEXP, &base_1025, u64::MAX).unwrap();
        assert_eq!(result.is_err(), osaka, "{spec:?} {result:?}");
    }
}

#[test]
fn bn254_parity() {
    check_cases(&bn254_cases());
}

#[test]
fn blake2f_parity() {
    check_cases(&blake2f_cases());
}

#[test]
fn kzg_point_evaluation_parity() {
    check_cases(&kzg_cases());
}

#[test]
fn bls12_381_parity() {
    check_cases(&bls_cases());
}

#[test]
fn p256verify_parity() {
    check_cases(&p256_cases());
}

#[test]
fn p256verify_pricing_per_fork() {
    for spec in OpSpecId::ALL {
        let result = reference(spec, P256VERIFY, &P256_VALID[0], u64::MAX);
        let expected = if !spec.is_enabled_in(OpSpecId::FJORD) {
            None
        } else if spec.is_enabled_in(OpSpecId::KARST) {
            Some(6900)
        } else {
            Some(3450)
        };
        assert_eq!(result.map(|result| result.unwrap().0), expected, "{spec:?}");
    }
}

/// Inputs that no precompile reads specially, at every address of a precompile at some fork.
#[test]
fn every_address_parity() {
    let mut cases = Cases::default();
    for address in
        (1..=0x11u16).map(|n| Address::left_padding_from(&n.to_be_bytes())).chain([P256VERIFY])
    {
        cases.add(address, "empty", Vec::new());
        cases.add(address, "one byte", [1]);
        cases.add(address, "zeros", [0; 256]);
        cases.add(address, "ones", [0xff; 300]);
    }
    check_cases(&cases);
}

/// A precompile with OP Stack input size limits.
struct Limited {
    address: Address,
    /// The size of one element of the input.
    element: usize,
    /// The limit from each fork on.
    limits: [(OpSpecId, usize); 3],
}

impl Limited {
    fn limit(&self, spec: OpSpecId) -> Option<usize> {
        self.limits
            .iter()
            .rev()
            .find(|(fork, _)| spec.is_enabled_in(*fork))
            .map(|(_, limit)| *limit)
    }

    /// The largest well-formed input at or below each limit, the smallest above it, the limit
    /// itself and one more.
    fn sizes(&self) -> BTreeSet<usize> {
        self.limits
            .iter()
            .flat_map(|(_, limit)| {
                let below = limit / self.element * self.element;
                [below, below + self.element, *limit, limit + 1]
            })
            .collect()
    }

    fn accepts(&self, spec: OpSpecId, size: usize) -> bool {
        size.is_multiple_of(self.element) && self.limit(spec).is_none_or(|limit| size <= limit)
    }
}

const BN254_PAIR_LIMITED: Limited = Limited {
    address: BN254_PAIR,
    element: 192,
    limits: [
        (OpSpecId::GRANITE, bn254_pair::GRANITE_MAX_INPUT_SIZE),
        (OpSpecId::JOVIAN, bn254_pair::JOVIAN_MAX_INPUT_SIZE),
        (OpSpecId::KARST, bn254_pair::KARST_MAX_INPUT_SIZE),
    ],
};
const G1_MSM_LIMITED: Limited = Limited {
    address: BLS_G1_MSM,
    element: 160,
    limits: [
        (OpSpecId::ISTHMUS, bls12_381::ISTHMUS_G1_MSM_MAX_INPUT_SIZE),
        (OpSpecId::JOVIAN, bls12_381::JOVIAN_G1_MSM_MAX_INPUT_SIZE),
        (OpSpecId::LAGOON, bls12_381::LAGOON_G1_MSM_MAX_INPUT_SIZE),
    ],
};
const G2_MSM_LIMITED: Limited = Limited {
    address: BLS_G2_MSM,
    element: 288,
    limits: [
        (OpSpecId::ISTHMUS, bls12_381::ISTHMUS_G2_MSM_MAX_INPUT_SIZE),
        (OpSpecId::JOVIAN, bls12_381::JOVIAN_G2_MSM_MAX_INPUT_SIZE),
        (OpSpecId::LAGOON, bls12_381::LAGOON_G2_MSM_MAX_INPUT_SIZE),
    ],
};
const BLS_PAIRING_LIMITED: Limited = Limited {
    address: BLS_PAIRING,
    element: 384,
    limits: [
        (OpSpecId::ISTHMUS, bls12_381::ISTHMUS_PAIRING_MAX_INPUT_SIZE),
        (OpSpecId::JOVIAN, bls12_381::JOVIAN_PAIRING_MAX_INPUT_SIZE),
        (OpSpecId::LAGOON, bls12_381::LAGOON_PAIRING_MAX_INPUT_SIZE),
    ],
};

/// Calls the limited precompile with all-zero inputs of every boundary size at every fork that
/// has it, directly and through the proxy, in deposits with ample gas. At the largest accepted
/// size of each fork's own limit it also calls with the exact gas and one gas less.
fn check_limits(limited: &Limited) {
    let mut failures = Vec::new();
    for spec in OpSpecId::ALL {
        if reference(spec, limited.address, &[], 0).is_none() {
            continue;
        }
        for size in limited.sizes() {
            let input = vec![0u8; size];
            let accepted = limited.accepts(spec, size);
            let label = format!("{spec:?} {} {size} zero bytes", limited.address);
            let result =
                reference(spec, limited.address, &input, DEPOSIT_GAS_LIMIT).expect("present");
            if result.is_ok() != accepted {
                failures.push(format!("{label}: op-revm result {result:?}, accepted {accepted}"));
                continue;
            }

            let direct = deposit_call(spec, limited.address, input.clone());
            if let Some(executed) = compare(&format!("{label} direct"), &direct, &mut failures) &&
                (executed.status == Status::Success) != accepted
            {
                failures.push(format!("{label} direct: status {:?}", executed.status));
            }

            let proxied =
                |gas: U256| deposit_call(spec, PROXY, proxy_calldata(limited.address, gas, &input));
            let expected = match &result {
                Ok((_, output)) => proxy_output(true, output),
                Err(_) => proxy_output(false, &[]),
            };
            check_proxied(
                &format!("{label} proxied"),
                &proxied(U256::MAX),
                &expected,
                &mut failures,
            );

            let largest = limited
                .limit(spec)
                .is_some_and(|limit| size == limit / limited.element * limited.element);
            if let (true, Ok((cost, output))) = (largest, &result) {
                let exact = proxied(U256::from(*cost));
                check_proxied(
                    &format!("{label} exact gas"),
                    &exact,
                    &proxy_output(true, output),
                    &mut failures,
                );
                let below = proxied(U256::from(cost - 1));
                check_proxied(
                    &format!("{label} one gas below exact"),
                    &below,
                    &proxy_output(false, &[]),
                    &mut failures,
                );
            }
        }
    }
    assert_no_failures(&failures);
}

/// Calls the limited precompile, at every fork with a limit, with a valid nonzero element
/// repeated to the largest accepted size and to one element more.
fn check_limit_with_elements(limited: &Limited, element: &[u8]) {
    assert_eq!(element.len(), limited.element);
    let mut failures = Vec::new();
    for spec in OpSpecId::ALL {
        let Some(limit) = limited.limit(spec) else { continue };
        for count in [limit / limited.element, limit / limited.element + 1] {
            let input = element.repeat(count);
            let label = format!("{spec:?} {} {count} elements", limited.address);
            let result =
                reference(spec, limited.address, &input, DEPOSIT_GAS_LIMIT).expect("present");
            if result.is_ok() != limited.accepts(spec, input.len()) {
                failures.push(format!("{label}: op-revm result {result:?}"));
                continue;
            }
            let expected = match &result {
                Ok((_, output)) => proxy_output(true, output),
                Err(_) => proxy_output(false, &[]),
            };
            let calldata = proxy_calldata(limited.address, U256::MAX, &input);
            let proxied = deposit_call(spec, PROXY, calldata);
            check_proxied(&format!("{label} proxied"), &proxied, &expected, &mut failures);
        }
    }
    assert_no_failures(&failures);
}

#[test]
fn bn254_pair_limits() {
    check_limits(&BN254_PAIR_LIMITED);
}

#[test]
fn bls12_381_g1_msm_limits() {
    check_limits(&G1_MSM_LIMITED);
}

#[test]
fn bls12_381_g2_msm_limits() {
    check_limits(&G2_MSM_LIMITED);
}

#[test]
fn bls12_381_pairing_limits() {
    check_limits(&BLS_PAIRING_LIMITED);
}

#[test]
fn bn254_pair_limit_with_points() {
    check_limit_with_elements(&BN254_PAIR_LIMITED, &BN254_PAIR_VALID[..192]);
}

#[test]
fn bls12_381_g1_msm_limit_with_points() {
    check_limit_with_elements(&G1_MSM_LIMITED, &msm_element(&BLS_G1_JSON_A, &BLS_SCALAR_JSON_1));
}

#[test]
fn bls12_381_g2_msm_limit_with_points() {
    let element = msm_element(&BLS_G2_JSON_A, &BLS_SCALAR_JSON_1);
    check_limit_with_elements(&G2_MSM_LIMITED, &element);
}

#[test]
fn bls12_381_pairing_limit_with_points() {
    check_limit_with_elements(&BLS_PAIRING_LIMITED, &BLS_PAIRING_1);
}

type Evm2Runner = fn(&[u8], &mut GasTracker) -> evm2::precompiles::PrecompileResult;
type RevmRunner = fn(&[u8], u64) -> EthPrecompileResult;

/// A limited runner of `op-evm2` and its `op-revm` counterpart.
struct Runner {
    name: &'static str,
    evm2: Evm2Runner,
    revm: RevmRunner,
    limited: &'static Limited,
    limit: usize,
}

fn runners() -> [Runner; 12] {
    use op_revm::precompiles as revm_op;
    [
        Runner {
            name: "bn254 pair Granite",
            evm2: bn254_pair::run_pair_granite,
            revm: revm_op::bn254_pair::run_pair_granite,
            limited: &BN254_PAIR_LIMITED,
            limit: bn254_pair::GRANITE_MAX_INPUT_SIZE,
        },
        Runner {
            name: "bn254 pair Jovian",
            evm2: bn254_pair::run_pair_jovian,
            revm: revm_op::bn254_pair::run_pair_jovian,
            limited: &BN254_PAIR_LIMITED,
            limit: bn254_pair::JOVIAN_MAX_INPUT_SIZE,
        },
        Runner {
            name: "bn254 pair Karst",
            evm2: bn254_pair::run_pair_karst,
            revm: revm_op::bn254_pair::run_pair_karst,
            limited: &BN254_PAIR_LIMITED,
            limit: bn254_pair::KARST_MAX_INPUT_SIZE,
        },
        Runner {
            name: "G1 MSM Isthmus",
            evm2: bls12_381::run_g1_msm_isthmus,
            revm: revm_op::bls12_381::run_g1_msm_isthmus,
            limited: &G1_MSM_LIMITED,
            limit: bls12_381::ISTHMUS_G1_MSM_MAX_INPUT_SIZE,
        },
        Runner {
            name: "G1 MSM Jovian",
            evm2: bls12_381::run_g1_msm_jovian,
            revm: revm_op::bls12_381::run_g1_msm_jovian,
            limited: &G1_MSM_LIMITED,
            limit: bls12_381::JOVIAN_G1_MSM_MAX_INPUT_SIZE,
        },
        Runner {
            name: "G1 MSM Lagoon",
            evm2: bls12_381::run_g1_msm_lagoon,
            revm: revm_op::bls12_381::run_g1_msm_lagoon,
            limited: &G1_MSM_LIMITED,
            limit: bls12_381::LAGOON_G1_MSM_MAX_INPUT_SIZE,
        },
        Runner {
            name: "G2 MSM Isthmus",
            evm2: bls12_381::run_g2_msm_isthmus,
            revm: revm_op::bls12_381::run_g2_msm_isthmus,
            limited: &G2_MSM_LIMITED,
            limit: bls12_381::ISTHMUS_G2_MSM_MAX_INPUT_SIZE,
        },
        Runner {
            name: "G2 MSM Jovian",
            evm2: bls12_381::run_g2_msm_jovian,
            revm: revm_op::bls12_381::run_g2_msm_jovian,
            limited: &G2_MSM_LIMITED,
            limit: bls12_381::JOVIAN_G2_MSM_MAX_INPUT_SIZE,
        },
        Runner {
            name: "G2 MSM Lagoon",
            evm2: bls12_381::run_g2_msm_lagoon,
            revm: revm_op::bls12_381::run_g2_msm_lagoon,
            limited: &G2_MSM_LIMITED,
            limit: bls12_381::LAGOON_G2_MSM_MAX_INPUT_SIZE,
        },
        Runner {
            name: "BLS pairing Isthmus",
            evm2: bls12_381::run_pair_isthmus,
            revm: revm_op::bls12_381::run_pair_isthmus,
            limited: &BLS_PAIRING_LIMITED,
            limit: bls12_381::ISTHMUS_PAIRING_MAX_INPUT_SIZE,
        },
        Runner {
            name: "BLS pairing Jovian",
            evm2: bls12_381::run_pair_jovian,
            revm: revm_op::bls12_381::run_pair_jovian,
            limited: &BLS_PAIRING_LIMITED,
            limit: bls12_381::JOVIAN_PAIRING_MAX_INPUT_SIZE,
        },
        Runner {
            name: "BLS pairing Lagoon",
            evm2: bls12_381::run_pair_lagoon,
            revm: revm_op::bls12_381::run_pair_lagoon,
            limited: &BLS_PAIRING_LIMITED,
            limit: bls12_381::LAGOON_PAIRING_MAX_INPUT_SIZE,
        },
    ]
}

/// The gas used and output of a successful run, or the halt reason.
type RunResult = Result<(u64, Vec<u8>), String>;

fn run_evm2_runner(runner: Evm2Runner, input: &[u8], gas_limit: u64) -> RunResult {
    let mut gas = GasTracker::new(gas_limit);
    match runner(input, &mut gas) {
        Ok(output) => Ok((gas.spent(), output.bytes().to_vec())),
        Err(error) => {
            assert!(!error.is_fatal(), "fatal error {error:?}");
            Err(format!("{error:?}"))
        }
    }
}

fn run_revm_runner(runner: RevmRunner, input: &[u8], gas_limit: u64) -> RunResult {
    runner(input, gas_limit)
        .map(|output| (output.gas_used, output.bytes.to_vec()))
        .map_err(|halt| format!("{halt:?}"))
}

/// Runs both runners with `gas_limit` and describes how they differ, ignoring halt reasons.
fn runner_difference(
    evm2: Evm2Runner,
    revm: RevmRunner,
    input: &[u8],
    gas_limit: u64,
) -> Option<String> {
    let evm2 = run_evm2_runner(evm2, input, gas_limit);
    let revm = run_revm_runner(revm, input, gas_limit);
    let agree = match (&evm2, &revm) {
        (Ok(evm2), Ok(revm)) => evm2 == revm,
        (Err(_), Err(_)) => true,
        _ => false,
    };
    (!agree).then(|| {
        let show = |result: RunResult| result.map(|(gas, output)| (gas, hex::encode(output)));
        format!("gas limit {gas_limit}: op-evm2 {:?} / op-revm {:?}", show(evm2), show(revm))
    })
}

fn runner_inputs(limited: &Limited) -> Vec<(String, Vec<u8>)> {
    let behaviour = if limited.address == BN254_PAIR { bn254_cases() } else { bls_cases() };
    let mut inputs: Vec<(String, Vec<u8>)> = behaviour
        .for_address(limited.address)
        .map(|case| (case.name.clone(), case.input.clone()))
        .collect();
    for size in limited.sizes() {
        inputs.push((format!("{size} zero bytes"), vec![0; size]));
    }
    inputs
}

/// The runners agree with ample gas, the exact gas and one gas less.
#[test]
fn limited_runners_agree() {
    let mut failures = Vec::new();
    for runner in runners() {
        for (label, input) in runner_inputs(runner.limited) {
            let mut gas_limits = vec![u64::MAX];
            if let Ok((cost, _)) = run_revm_runner(runner.revm, &input, u64::MAX) {
                gas_limits.push(cost);
                gas_limits.extend(cost.checked_sub(1));
            }
            for gas_limit in gas_limits {
                if let Some(difference) =
                    runner_difference(runner.evm2, runner.revm, &input, gas_limit)
                {
                    failures.push(format!("{} {label}: {difference}", runner.name));
                }
            }
        }
    }
    assert_no_failures(&failures);
}

#[test]
fn limited_runners_enforce_their_limit() {
    for runner in runners() {
        let element = runner.limited.element;
        let largest = runner.limit / element * element;
        for (size, accepted) in
            [(largest, true), (largest + element, false), (runner.limit + 1, false)]
        {
            let input = vec![0; size];
            let evm2 = run_evm2_runner(runner.evm2, &input, u64::MAX);
            let revm = run_revm_runner(runner.revm, &input, u64::MAX);
            assert_eq!(evm2.is_ok(), accepted, "{} {size}: {evm2:?}", runner.name);
            assert_eq!(revm.is_ok(), accepted, "{} {size}: {revm:?}", runner.name);
        }
    }
}

/// Every limit in the tables of the limited precompiles has a runner, so that a fork with a new
/// limit cannot leave its runner untested.
#[test]
fn every_limit_has_a_runner() {
    let runners = runners();
    for limited in [&BN254_PAIR_LIMITED, &G1_MSM_LIMITED, &G2_MSM_LIMITED, &BLS_PAIRING_LIMITED] {
        for (fork, limit) in limited.limits {
            assert!(
                runners.iter().any(
                    |runner| runner.limited.address == limited.address && runner.limit == limit
                ),
                "{} from {fork:?}: no runner with the limit {limit}",
                limited.address
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Valid inputs of the limited runners with one byte replaced.
    #[test]
    fn mutated_inputs_agree(
        runner in 0..12usize,
        input in any::<prop::sample::Index>(),
        position in any::<prop::sample::Index>(),
        byte in any::<u8>(),
    ) {
        let runner = &runners()[runner];
        let inputs: Vec<Vec<u8>> = runner_inputs(runner.limited)
            .into_iter()
            .map(|(_, input)| input)
            .filter(|input| !input.is_empty() && input.len() <= 4096)
            .collect();
        let mut input = input.get(&inputs).clone();
        let position = position.index(input.len());
        input[position] = byte;
        let difference = runner_difference(runner.evm2, runner.revm, &input, u64::MAX);
        prop_assert!(difference.is_none(), "{} 0x{}: {difference:?}", runner.name, hex::encode(&input));
    }

    /// Random modexp inputs with values of up to 47 bytes.
    #[test]
    fn random_modexp_agrees(
        base in prop::collection::vec(any::<u8>(), 0..48),
        exponent in prop::collection::vec(any::<u8>(), 0..48),
        modulus in prop::collection::vec(any::<u8>(), 0..48),
    ) {
        let input = modexp(&base, &exponent, &modulus);
        for (evm2, revm) in [
            (evm2::precompiles::modexp::run_berlin as Evm2Runner, revm::precompile::modexp::berlin_run as RevmRunner),
            (evm2::precompiles::modexp::run_osaka, revm::precompile::modexp::osaka_run),
        ] {
            let difference = runner_difference(evm2, revm, &input, u64::MAX);
            prop_assert!(difference.is_none(), "0x{}: {difference:?}", hex::encode(&input));
        }
    }

    /// Random bases with the exponent `p - 2` for a prime `p` of op-evm2's inverse fast path.
    #[test]
    fn random_modular_inverse_agrees(
        prime in 0..FERMAT_PRIMES.len(),
        base in prop::collection::vec(any::<u8>(), 0..40),
    ) {
        let p = FERMAT_PRIMES[prime];
        let exponent = word(U256::from_be_bytes(p) - U256::from(2));
        let input = modexp(&base, &exponent, &p);
        for (evm2, revm) in [
            (evm2::precompiles::modexp::run_berlin as Evm2Runner, revm::precompile::modexp::berlin_run as RevmRunner),
            (evm2::precompiles::modexp::run_osaka, revm::precompile::modexp::osaka_run),
        ] {
            let difference = runner_difference(evm2, revm, &input, u64::MAX);
            prop_assert!(difference.is_none(), "0x{}: {difference:?}", hex::encode(&input));
        }
    }
}

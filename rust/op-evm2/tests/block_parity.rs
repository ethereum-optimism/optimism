//! Block-level parity: the `op-evm2` block executor must execute every block like the
//! `alloy-op-evm` block executor, the consensus reference, from the same header, chain, pre-state
//! and transactions.
#[path = "common/block.rs"]
mod block;
mod common;

use alloy_consensus::{
    Sealed, SignableTransaction, TxEip1559, TxEip2930, TxEip7702, TxLegacy, transaction::Recovered,
};
use alloy_eips::{
    eip2930::{AccessList, AccessListItem},
    eip2935::{HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE},
    eip4788::{BEACON_ROOTS_ADDRESS, BEACON_ROOTS_CODE},
    eip7702::{Authorization, SignedAuthorization},
};
use alloy_op_hardforks::{OpHardfork, OpHardforks};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, address, hex, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use block::{
    BASE_FEE, BENEFICIARY, BlockCase, CHAIN_ID, Failure, FailureKind, MISSING_POST_EXEC_TX, Mode,
    Refunds, Run, TxRun, assert_block_parity, compare, diff, hardforks, payload, post_exec_tx,
    run_new, run_new_hooked, run_oracle, state_after, state_after_updates,
};
use common::{Account, Invalid, State};
use evm2::{
    block::{BlockExecutor, BlockTransactionResult},
    evm::{AccountChangeRef, StateChangeSink, StateChangeSource},
};
use op_alloy_consensus::{OpTxEnvelope, SDMGasEntry, TxDeposit};
use op_evm2::{
    constants::{BASE_FEE_RECIPIENT, L1_BLOCK_CONTRACT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT},
    precompiles::{bls12_381, bn254_pair},
};
use proptest::{prelude::*, sample::select};
use rstest::rstest;
use std::sync::LazyLock;

const SENDER: Address = address!("0x00000000000000000000000000000000000000a1");
const SENDER_2: Address = address!("0x00000000000000000000000000000000000000a2");
const POOR: Address = address!("0x00000000000000000000000000000000000000a3");
const DEPOSITOR: Address = address!("0x00000000000000000000000000000000000000d1");
const STORAGE: Address = address!("0x00000000000000000000000000000000000000c1");
const LOGGER: Address = address!("0x00000000000000000000000000000000000000c2");
const REVERTER: Address = address!("0x00000000000000000000000000000000000000c3");
const BURNER: Address = address!("0x00000000000000000000000000000000000000c4");
const DESTRUCTOR: Address = address!("0x00000000000000000000000000000000000000c5");
const HEIR: Address = address!("0x00000000000000000000000000000000000000f1");
const TOUCHER: Address = address!("0x00000000000000000000000000000000000000c7");
const HALTING_TOUCHER: Address = address!("0x00000000000000000000000000000000000000c8");
/// The RIPEMD-160 precompile, whose touch outlasts the revert of a frame.
const RIPEMD160: Address = address!("0x0000000000000000000000000000000000000003");
/// An address without code that a state may hold an empty account at.
const EMPTY: Address = address!("0x00000000000000000000000000000000000000e5");

const TIP: u64 = 100_000;
const NUMBER: u64 = 10;
const TIMESTAMP: u64 = 1_000;
/// The timestamp at which a scheduled fork activates.
const ACTIVATION: u64 = 1_000;

/// Stores the first word of the calldata in slot 1.
const STORE_CODE: &[u8] = &[0x60, 0x00, 0x35, 0x60, 0x01, 0x55, 0x00];
/// Emits a log with two topics and one word of data.
const LOG_CODE: &[u8] =
    &[0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0xbb, 0x60, 0xaa, 0x60, 0x20, 0x60, 0x00, 0xa2, 0x00];
/// Writes slot 0 and reverts.
const REVERT_CODE: &[u8] = &[0x60, 0x01, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0xfd];
/// Loops until it runs out of gas.
const LOOP_CODE: &[u8] = &[0x5b, 0x60, 0x00, 0x56];
/// Writes slot 0 and returns the one-byte code `STOP`.
const INIT_CODE: &[u8] =
    &[0x60, 0x01, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0x53, 0x60, 0x01, 0x60, 0x00, 0xf3];
/// Stores the first word of the calldata in slot 8, as the `L1Block` contract's setter does for
/// the operator fee and DA footprint scalars.
const SET_SLOT_8_CODE: &[u8] = &[0x60, 0x00, 0x35, 0x60, 0x08, 0x55, 0x00];

/// Self-destructs to [`HEIR`].
fn destruct_code() -> Bytes {
    [&[0x73][..], HEIR.as_slice(), &[0xff]].concat().into()
}

/// Calls [`RIPEMD160`] and then [`EMPTY`] without value, which touches both, and ends with the
/// opcode `end`.
fn touch_code(end: u8) -> Bytes {
    let call = |address: Address| {
        let zeros = [0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00];
        [&zeros[..], &[0x73], address.as_slice(), &[0x61, 0xff, 0xff, 0xf1, 0x50]].concat()
    };
    [call(RIPEMD160), call(EMPTY), vec![end]].concat().into()
}

/// An account that exists and is empty by EIP-161, so that a touch deletes it, with one slot.
fn empty_account() -> Account {
    let mut account = Account::default();
    account.storage.insert(U256::from(1), U256::from(1));
    account
}

static AUTHORITY_KEY: LazyLock<PrivateKeySigner> =
    LazyLock::new(|| PrivateKeySigner::from_bytes(&B256::repeat_byte(0x42)).expect("a valid key"));

fn authority() -> Address {
    AUTHORITY_KEY.address()
}

/// An authorization by [`authority`] on `chain_id` with `nonce` to delegate to `address`.
fn authorization(nonce: u64, address: Address, chain_id: u64) -> SignedAuthorization {
    let authorization = Authorization { chain_id: U256::from(chain_id), address, nonce };
    let signature = AUTHORITY_KEY.sign_hash_sync(&authorization.signature_hash()).expect("signs");
    authorization.into_signed(signature)
}

fn word(value: u64) -> Bytes {
    B256::from(U256::from(value)).into()
}

/// The `L1Block` storage with non-zero fee parameters of every fork: the L1 base fee and
/// pre-Ecotone overhead and scalar, the Ecotone scalars and blob base fee, and the operator fee
/// and DA footprint scalars.
fn l1_block(da_footprint_scalar: u64) -> Account {
    let storage = [
        (1, U256::from(1_000_000_000u64)),
        (3, (U256::from(1_368) << 96) | (U256::from(810_949) << 64)),
        (5, U256::from(188)),
        (6, U256::from(684_000)),
        (7, U256::from(10)),
        (
            8,
            (U256::from(da_footprint_scalar) << 96) | (U256::from(2_000) << 64) | U256::from(1_000),
        ),
    ];
    Account {
        storage: storage.into_iter().map(|(slot, value)| (U256::from(slot), value)).collect(),
        ..Default::default()
    }
}

fn funded() -> Account {
    Account::with_balance(U256::from(10u128.pow(21)))
}

/// The state before every block: funded senders, the contracts, the `L1Block` storage and the
/// system contracts of EIP-4788 and EIP-2935. It holds no account at [`RIPEMD160`] or [`EMPTY`].
fn base_state() -> State {
    let mut state = State::new();
    for sender in [SENDER, SENDER_2, authority()] {
        state.insert(sender, funded());
    }
    state.insert(POOR, Account::with_balance(U256::from(1)));
    state.insert(DEPOSITOR, Account::with_balance(U256::from(1_000)));
    let mut storage = Account::with_code(STORE_CODE);
    storage.storage.insert(U256::from(1), U256::from(5));
    state.insert(STORAGE, storage);
    state.insert(LOGGER, Account::with_code(LOG_CODE));
    state.insert(REVERTER, Account::with_code(REVERT_CODE));
    state.insert(BURNER, Account::with_code(LOOP_CODE));
    let mut destructor = Account::with_code(destruct_code());
    destructor.balance = U256::from(1_000);
    state.insert(DESTRUCTOR, destructor);
    state.insert(TOUCHER, Account::with_code(touch_code(0x00)));
    state.insert(HALTING_TOUCHER, Account::with_code(touch_code(0xfe)));
    state.insert(L1_BLOCK_CONTRACT, l1_block(400));
    state.insert(BEACON_ROOTS_ADDRESS, Account::with_code(BEACON_ROOTS_CODE.clone()));
    state.insert(HISTORY_STORAGE_ADDRESS, Account::with_code(HISTORY_STORAGE_CODE.clone()));
    state
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    Legacy,
    Eip2930,
    Eip1559,
    Eip7702,
}

/// A user transaction of type `ty` that pays the base fee and [`TIP`]. A type 4 transaction
/// carries an authorization by [`authority`] to delegate to [`LOGGER`].
fn user_tx(
    ty: Ty,
    from: Address,
    nonce: u64,
    to: TxKind,
    input: Bytes,
    gas_limit: u64,
) -> Recovered<OpTxEnvelope> {
    user_tx_tipping(ty, from, nonce, to, input, gas_limit, TIP)
}

/// [`user_tx`] with `tip` in place of [`TIP`]. Without a tip the beneficiary is credited nothing.
fn user_tx_tipping(
    ty: Ty,
    from: Address,
    nonce: u64,
    to: TxKind,
    input: Bytes,
    gas_limit: u64,
    tip: u64,
) -> Recovered<OpTxEnvelope> {
    let gas_price = u128::from(BASE_FEE + tip);
    let access_list = AccessList(vec![AccessListItem {
        address: STORAGE,
        storage_keys: vec![B256::with_last_byte(1)],
    }]);
    let signature = Signature::test_signature();
    let envelope = match ty {
        Ty::Legacy => OpTxEnvelope::Legacy(
            TxLegacy {
                chain_id: Some(CHAIN_ID),
                nonce,
                gas_price,
                gas_limit,
                to,
                input,
                ..Default::default()
            }
            .into_signed(signature),
        ),
        Ty::Eip2930 => OpTxEnvelope::Eip2930(
            TxEip2930 {
                chain_id: CHAIN_ID,
                nonce,
                gas_price,
                gas_limit,
                to,
                input,
                access_list,
                ..Default::default()
            }
            .into_signed(signature),
        ),
        Ty::Eip1559 => OpTxEnvelope::Eip1559(
            TxEip1559 {
                chain_id: CHAIN_ID,
                nonce,
                gas_limit,
                max_fee_per_gas: u128::from(2 * BASE_FEE + tip),
                max_priority_fee_per_gas: u128::from(tip),
                to,
                input,
                ..Default::default()
            }
            .into_signed(signature),
        ),
        Ty::Eip7702 => OpTxEnvelope::Eip7702(
            TxEip7702 {
                chain_id: CHAIN_ID,
                nonce,
                gas_limit,
                max_fee_per_gas: u128::from(2 * BASE_FEE + tip),
                max_priority_fee_per_gas: u128::from(tip),
                to: to.to().copied().expect("a type 4 transaction calls"),
                input,
                access_list,
                authorization_list: vec![authorization(0, LOGGER, CHAIN_ID)],
                ..Default::default()
            }
            .into_signed(signature),
        ),
    };
    Recovered::new_unchecked(envelope, from)
}

fn call(from: Address, nonce: u64, to: Address) -> Recovered<OpTxEnvelope> {
    user_tx(Ty::Eip1559, from, nonce, TxKind::Call(to), Bytes::new(), 100_000)
}

/// A deposit of `gas_limit` from [`DEPOSITOR`] that mints 1 ETH.
fn deposit(to: TxKind, input: Bytes, gas_limit: u64) -> Recovered<OpTxEnvelope> {
    deposit_tx(TxDeposit {
        source_hash: keccak256(input.as_ref()),
        from: DEPOSITOR,
        to,
        mint: U256::from(10u128.pow(18)),
        gas_limit,
        input,
        ..Default::default()
    })
}

fn deposit_tx(tx: TxDeposit) -> Recovered<OpTxEnvelope> {
    let from = tx.from;
    Recovered::new_unchecked(OpTxEnvelope::Deposit(Sealed::new(tx)), from)
}

/// A deposit that writes slot 1 of [`STORAGE`].
fn store_deposit(value: u64) -> Recovered<OpTxEnvelope> {
    deposit(TxKind::Call(STORAGE), word(value), 100_000)
}

/// User transactions of every type that `chain` allows at `timestamp`, from [`SENDER`] with
/// nonces from 0 and from [`SENDER_2`]: calls that write and clear storage, a creation, a
/// reverting call, an out-of-gas call, a log emitter, a self-destruct and, from Isthmus, a type 4
/// transaction and a call of the delegated account.
fn user_txs(chain: &impl OpHardforks, timestamp: u64) -> Vec<Recovered<OpTxEnvelope>> {
    let call_with =
        |ty, nonce, to, input, gas| user_tx(ty, SENDER, nonce, TxKind::Call(to), input, gas);
    let mut txs = vec![
        call_with(Ty::Legacy, 0, STORAGE, word(9), 100_000),
        call_with(Ty::Eip2930, 1, STORAGE, word(0), 100_000),
        user_tx(Ty::Eip1559, SENDER, 2, TxKind::Create, Bytes::from_static(INIT_CODE), 200_000),
        call_with(Ty::Eip1559, 3, REVERTER, Bytes::new(), 100_000),
        call_with(Ty::Eip1559, 4, BURNER, Bytes::new(), 60_000),
        call_with(Ty::Legacy, 5, LOGGER, Bytes::new(), 100_000),
        call_with(Ty::Eip1559, 6, DESTRUCTOR, Bytes::new(), 100_000),
    ];
    if chain.is_isthmus_active_at_timestamp(timestamp) {
        txs.push(user_tx(
            Ty::Eip7702,
            SENDER_2,
            0,
            TxKind::Call(authority()),
            Bytes::new(),
            200_000,
        ));
        txs.push(call(SENDER_2, 1, authority()));
    }
    txs
}

/// A block on `chain` at `timestamp` with a deposit first, then the user transactions of
/// [`user_txs`], or only deposits in a block that may contain no user transactions.
fn mixed_block(chain: alloy_op_hardforks::OpChainHardforks, timestamp: u64) -> BlockCase {
    let mut case = BlockCase::new(chain, NUMBER, timestamp);
    case.state = base_state();
    case.txs.push(store_deposit(7));
    if case.chain.is_no_user_tx_activation_block(case.parent_timestamp, timestamp) {
        case.txs.push(deposit(TxKind::Create, Bytes::from_static(INIT_CODE), 200_000));
    } else {
        case.txs.extend(user_txs(&case.chain, timestamp));
    }
    case
}

/// Collects the differences of all `cases` and fails with all of them.
#[track_caller]
fn assert_all(cases: impl IntoIterator<Item = (String, BlockCase)>) -> Vec<(String, Run)> {
    let mut runs = Vec::new();
    let mut failures = Vec::new();
    for (name, case) in cases {
        match compare(&case) {
            Ok((run, _)) => runs.push((name, run)),
            Err(message) => failures.push(format!("{name}: {message}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    runs
}

/// Every fork runs a block of deposits and user transactions of every type it allows like the
/// reference.
#[test]
fn every_fork_runs_a_mixed_block() {
    let runs = assert_all(
        OpHardfork::VARIANTS
            .iter()
            .map(|&fork| (format!("{fork:?}"), mixed_block(hardforks(fork, &[]), TIMESTAMP))),
    );
    for (name, run) in runs {
        assert!(run.failures().is_empty(), "{name}: {:?}", run.failures());
        assert!(run.output().receipts.iter().any(|r| !r.status()), "{name}: no failed call");
        assert!(run.output().receipts.iter().any(|r| !r.logs().is_empty()), "{name}: no log");
    }
}

// ---------------------------------------------------------------------------------------------
// Fork boundaries
// ---------------------------------------------------------------------------------------------

const CREATE_2_DEPLOYER: Address = address!("0x13b0D85CcB8bf860b6b79AF3029fCA081AE9beF2");

/// The chain on which `fork` activates at [`ACTIVATION`], after the fork before it.
fn boundary_chain(fork: OpHardfork) -> alloy_op_hardforks::OpChainHardforks {
    hardforks(OpHardfork::VARIANTS[fork.idx() - 1], &[(fork, ACTIVATION)])
}

/// The blocks around the activation of `fork`: the last block before it, the activation block
/// and the block after it.
const POSITIONS: [(&str, u64); 3] =
    [("before", ACTIVATION - 2), ("activation", ACTIVATION), ("after", ACTIVATION + 2)];

fn deposit_receipt(run: &Run, index: usize) -> &op_alloy_consensus::OpDepositReceipt {
    match &run.output().receipts[index] {
        op_alloy_consensus::OpReceiptEnvelope::Deposit(receipt) => &receipt.receipt,
        other => panic!("receipt {index} is not a deposit receipt: {other:?}"),
    }
}

fn storage_written(run: &Run, address: Address) -> bool {
    run.output().bundle.accounts.get(&address).is_some_and(|account| !account.storage.is_empty())
}

const MODEXP: Address = address!("0x0000000000000000000000000000000000000005");
const BN254_PAIR: Address = address!("0x0000000000000000000000000000000000000008");
const BLS_G1_MSM: Address = address!("0x000000000000000000000000000000000000000c");
const P256VERIFY: Address = address!("0x0000000000000000000000000000000000000100");
/// An address without an account: a deposit that calls it uses only its intrinsic gas.
const NOBODY: Address = address!("0x00000000000000000000000000000000000000e0");

/// A P-256 signature that verifies, from the vectors of daimo-eth/p256-verifier.
const P256_VALID: [u8; 160] = hex!(
    "4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4da73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d604aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff37618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e"
);

/// A `MODEXP` input with a base of 1025 bytes, which EIP-7823 rejects.
fn modexp_of_a_long_base() -> Vec<u8> {
    [&word(1025)[..], &word(1), &word(1), &[2, 3, 5]].concat()
}

/// A deposit from [`DEPOSITOR`] that calls `to` with `input`.
fn probe(to: Address, input: Vec<u8>, gas_limit: u64) -> Recovered<OpTxEnvelope> {
    deposit_tx(TxDeposit {
        source_hash: keccak256([to.as_slice(), &input].concat()),
        from: DEPOSITOR,
        to: TxKind::Call(to),
        gas_limit,
        input: input.into(),
        ..Default::default()
    })
}

/// Deposits whose results show a rule that `fork` changes. They are deposits so that they may
/// be in the activation block of any fork.
fn fork_probes(fork: OpHardfork) -> Vec<Recovered<OpTxEnvelope>> {
    match fork {
        // The P256VERIFY precompile and an address without code, with the same calldata. Before
        // the calldata floor of Isthmus, their gas differs by the price of the precompile.
        OpHardfork::Fjord => {
            let input = P256_VALID.to_vec();
            vec![probe(P256VERIFY, input.clone(), 100_000), probe(NOBODY, input, 100_000)]
        }
        // A BN254 pairing of one pair more than the input size limit of Granite allows, with
        // the gas that the pairing costs without the limit.
        OpHardfork::Granite => {
            let pairs = bn254_pair::GRANITE_MAX_INPUT_SIZE / 192 + 1;
            vec![probe(BN254_PAIR, vec![0; pairs * 192], 22_000_000)]
        }
        // A `MODEXP` call above the input size bounds of Osaka.
        OpHardfork::Karst => vec![probe(MODEXP, modexp_of_a_long_base(), 100_000)],
        // A BLS12-381 G1 MSM of one element more than the input size limit of Lagoon allows.
        OpHardfork::Lagoon => {
            let elements = bls12_381::LAGOON_G1_MSM_MAX_INPUT_SIZE / 160 + 1;
            vec![probe(BLS_G1_MSM, vec![0; elements * 160], 8_000_000)]
        }
        _ => Vec::new(),
    }
}

/// Checks that the block around the activation of `fork` shows a rule that the fork changes,
/// so that the parity of the block is not vacuous. The [`fork_probes`] of `fork` start at the
/// transaction `probes`.
fn check_fork_features(fork: OpHardfork, timestamp: u64, run: &Run, probes: usize) {
    let active = timestamp >= ACTIVATION;
    let activation = timestamp == ACTIVATION;
    let probe_succeeded = || run.output().receipts[probes].status();
    let probe_gas_above_nobody = || {
        let (probe, nobody) = (run.executed(probes), run.executed(probes + 1));
        probe
            .evm_gas_used
            .checked_sub(nobody.evm_gas_used)
            .expect("the probe costs at least nobody")
    };
    match fork {
        OpHardfork::Regolith => {
            assert_eq!(deposit_receipt(run, 0).deposit_nonce.is_some(), active);
        }
        OpHardfork::Canyon => {
            assert_eq!(deposit_receipt(run, 0).deposit_receipt_version, active.then_some(1));
            assert_eq!(run.account(CREATE_2_DEPLOYER).is_some(), activation);
        }
        OpHardfork::Ecotone => assert_eq!(storage_written(run, BEACON_ROOTS_ADDRESS), active),
        OpHardfork::Fjord => {
            assert_eq!(probe_gas_above_nobody(), if active { 3_450 } else { 0 });
        }
        OpHardfork::Holocene => {
            // Holocene changes nothing that the execution of a block shows: its EIP-1559
            // parameters are in the header's extra data, which only the header validation
            // reads.
        }
        OpHardfork::Isthmus => {
            assert_eq!(storage_written(run, HISTORY_STORAGE_ADDRESS), active);
            assert_eq!(run.balance(OPERATOR_FEE_RECIPIENT) > U256::ZERO, active);
        }
        OpHardfork::Jovian => {
            // The activation block carries only deposits, which have no DA footprint.
            let after = timestamp > ACTIVATION;
            assert_eq!(run.output().blob_gas_used > 0, after);
        }
        // The probe exceeds an input bound that the fork introduces or lowers.
        OpHardfork::Granite | OpHardfork::Karst | OpHardfork::Lagoon => {
            assert_eq!(probe_succeeded(), !active);
        }
        _ => panic!("no check of a rule that {fork:?} changes"),
    }
}

/// The last block before every fork, its activation block and the block after it run like the
/// reference, and show a rule that the fork changes. A fork from Jovian on activates in a block
/// of deposits only.
#[test]
fn every_fork_boundary_runs_a_mixed_block() {
    let cases = OpHardfork::VARIANTS[1..].iter().flat_map(|&fork| {
        POSITIONS.map(|(position, timestamp)| {
            let mut case = mixed_block(boundary_chain(fork), timestamp);
            let probes = case.txs.len();
            case.txs.extend(fork_probes(fork));
            ((fork, timestamp, probes), (format!("{fork:?} {position}"), case))
        })
    });
    let (keys, cases): (Vec<_>, Vec<_>) = cases.unzip();
    for ((fork, timestamp, probes), (name, run)) in keys.into_iter().zip(assert_all(cases)) {
        assert!(run.failures().is_empty(), "{name}: {:?}", run.failures());
        check_fork_features(fork, timestamp, &run, probes);
    }
}

/// From Jovian, a user transaction in the activation block of a fork fails the block like in
/// the reference, as an invalid payload.
#[test]
fn user_tx_in_a_fork_activation_block_fails_the_block() {
    let forks = OpHardfork::Jovian.forks_from();
    let runs = assert_all(forks.map(|fork| {
        let mut case = BlockCase::new(boundary_chain(fork), NUMBER, ACTIVATION);
        case.state = base_state();
        case.txs = vec![store_deposit(7), call(SENDER, 0, STORAGE), store_deposit(8)];
        (format!("{fork:?}"), case)
    }));
    for (name, run) in runs {
        let failures = run.failures();
        assert_eq!(failures.len(), 1, "{name}: {failures:?}");
        assert_eq!(failures[0].0, 1, "{name}");
        assert_eq!(failures[0].1.kind, FailureKind::UnexpectedNonDeposit, "{name}");
        assert!(failures[0].1.invalid_payload, "{name}");
    }
}

/// A Cancun block without a parent beacon block root, and the first block with a non-zero one,
/// fail like in the reference.
#[rstest]
#[case::missing_root(NUMBER, None)]
#[case::genesis_root_not_zero(0, Some(block::BEACON_ROOT))]
fn cancun_beacon_root_rules(#[case] number: u64, #[case] root: Option<B256>) {
    let mut case = BlockCase::new(hardforks(OpHardfork::Ecotone, &[]), number, TIMESTAMP);
    case.state = base_state();
    case.parent_beacon_block_root = root;
    case.txs = vec![store_deposit(1)];
    let run = assert_block_parity(&case);
    assert!(run.pre_execution.is_err());
}

// ---------------------------------------------------------------------------------------------
// Deposits and the block gas limit
// ---------------------------------------------------------------------------------------------

const DEPOSIT_FORKS: [OpHardfork; 6] = [
    OpHardfork::Bedrock,
    OpHardfork::Regolith,
    OpHardfork::Canyon,
    OpHardfork::Ecotone,
    OpHardfork::Isthmus,
    OpHardfork::Jovian,
];

/// Deposits (`D`) and user transactions (`U`) in any order run like the reference.
#[rstest]
fn deposits_mix_with_user_txs(
    #[values("DUDU", "UDDU", "UUDD", "DDUU", "UDUD", "UUUD")] order: &str,
    #[values(OpHardfork::Bedrock, OpHardfork::Regolith, OpHardfork::Canyon, OpHardfork::Jovian)]
    fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    let mut nonce = 0;
    for (index, kind) in order.chars().enumerate() {
        let value = index as u64 + 1;
        if kind == 'D' {
            case.txs.push(store_deposit(value));
        } else {
            let to = TxKind::Call(STORAGE);
            let tx = user_tx(Ty::Eip1559, SENDER, nonce, to, word(value), 100_000);
            case.txs.push(tx);
            nonce += 1;
        }
    }
    let run = assert_block_parity(&case);
    assert!(run.failures().is_empty(), "{:?}", run.failures());
}

#[derive(Clone, Copy, Debug)]
enum DepositKind {
    Reverting,
    Halting,
    Minting,
    BelowIntrinsicGas,
    ValueAboveBalance,
    Creating,
    System,
    Touching,
    TouchingAndHalting,
}

fn deposit_of(kind: DepositKind) -> Recovered<OpTxEnvelope> {
    let mint = U256::from(10u128.pow(18));
    let mut tx = TxDeposit {
        source_hash: B256::repeat_byte(kind as u8 + 1),
        from: DEPOSITOR,
        to: TxKind::Call(STORAGE),
        gas_limit: 100_000,
        input: word(3),
        ..Default::default()
    };
    match kind {
        DepositKind::Reverting => tx.to = TxKind::Call(REVERTER),
        DepositKind::Halting => tx.to = TxKind::Call(BURNER),
        DepositKind::Minting => tx.mint = mint,
        DepositKind::BelowIntrinsicGas => {
            tx.mint = mint;
            tx.gas_limit = 10_000;
        }
        DepositKind::ValueAboveBalance => {
            tx.mint = mint;
            tx.value = mint * U256::from(2);
        }
        DepositKind::Creating => {
            tx.to = TxKind::Create;
            tx.input = Bytes::from_static(INIT_CODE);
            tx.gas_limit = 200_000;
        }
        DepositKind::System => tx.is_system_transaction = true,
        DepositKind::Touching => {
            tx.to = TxKind::Call(TOUCHER);
            tx.gas_limit = 200_000;
        }
        DepositKind::TouchingAndHalting => {
            tx.to = TxKind::Call(HALTING_TOUCHER);
            tx.gas_limit = 200_000;
        }
    }
    deposit_tx(tx)
}

/// Deposits that succeed, revert, halt, mint, lack intrinsic gas, transfer more than they hold,
/// create a contract, are system transactions or touch accounts that do not exist run like the
/// reference before and after Regolith, between a deposit and a user transaction.
#[rstest]
fn deposits_run_like_the_reference(
    #[values(
        DepositKind::Reverting,
        DepositKind::Halting,
        DepositKind::Minting,
        DepositKind::BelowIntrinsicGas,
        DepositKind::ValueAboveBalance,
        DepositKind::Creating,
        DepositKind::System,
        DepositKind::Touching,
        DepositKind::TouchingAndHalting
    )]
    kind: DepositKind,
) {
    assert_all(DEPOSIT_FORKS.map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        case.txs = vec![store_deposit(1), deposit_of(kind), call(SENDER, 0, STORAGE)];
        (format!("{fork:?}"), case)
    }));
}

/// Deposits from accounts that do not exist before the block carry the sender's nonce in their
/// receipts like in the reference, from Regolith on: a deposit that mints and its sender's
/// second deposit, a deposit without mint that halts, and a creation of more value than its
/// sender holds.
#[rstest]
fn deposits_from_new_accounts_report_their_nonce(
    #[values(
        OpHardfork::Bedrock,
        OpHardfork::Regolith,
        OpHardfork::Canyon,
        OpHardfork::Isthmus,
        OpHardfork::Lagoon
    )]
    fork: OpHardfork,
) {
    let [new_1, new_2, new_3] = [0xe1, 0xe2, 0xe3].map(Address::repeat_byte);
    let from_new = |from, salt: u8, to, mint: u64, value: u64| {
        deposit_tx(TxDeposit {
            source_hash: B256::repeat_byte(salt),
            from,
            to,
            mint: U256::from(mint),
            value: U256::from(value),
            gas_limit: 100_000,
            input: word(2),
            ..Default::default()
        })
    };
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.txs = vec![
        store_deposit(1),
        from_new(new_1, 0xe1, TxKind::Call(STORAGE), 10u64.pow(18), 0),
        from_new(new_1, 0xe4, TxKind::Call(STORAGE), 0, 0),
        from_new(new_2, 0xe2, TxKind::Call(BURNER), 0, 0),
        from_new(new_3, 0xe3, TxKind::Create, 0, 5),
        call(SENDER, 0, LOGGER),
    ];
    let run = assert_block_parity(&case);
    assert!(run.failures().is_empty(), "{:?}", run.failures());
    let chain = &case.chain;
    let regolith = chain.is_regolith_active_at_timestamp(TIMESTAMP);
    let canyon = chain.is_canyon_active_at_timestamp(TIMESTAMP);
    for (index, nonce) in [(1, 0), (2, 1), (3, 0), (4, 0)] {
        let receipt = deposit_receipt(&run, index);
        assert_eq!(receipt.deposit_nonce, regolith.then_some(nonce), "{index}");
        assert_eq!(receipt.deposit_receipt_version, canyon.then_some(1), "{index}");
    }
    assert!(!run.output().receipts[3].status() && !run.output().receipts[4].status());
}

/// Before Regolith a deposit may use more gas than is left in the block, and from Regolith it
/// may not. A user transaction may never. The block goes on after the failed transaction.
#[rstest]
fn txs_above_the_remaining_block_gas(
    #[values(OpHardfork::Bedrock, OpHardfork::Regolith, OpHardfork::Isthmus)] fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.gas_limit = 150_000;
    case.txs = vec![
        user_tx(Ty::Eip1559, SENDER, 0, TxKind::Call(BURNER), Bytes::new(), 100_000),
        deposit(TxKind::Call(STORAGE), word(1), 60_000),
        user_tx(Ty::Eip1559, SENDER, 1, TxKind::Call(STORAGE), word(2), 60_000),
        user_tx(Ty::Eip1559, SENDER, 1, TxKind::Call(STORAGE), word(2), 30_000),
    ];
    let run = assert_block_parity(&case);
    let failed: Vec<usize> = run.failures().iter().map(|(index, _)| *index).collect();
    let expected = if fork == OpHardfork::Bedrock { vec![2, 3] } else { vec![1, 2] };
    assert_eq!(failed, expected, "{:?}", run.failures());
}

/// Invalid transactions in the middle of a block fail it like in the reference, as invalid
/// payloads, and the block goes on.
#[rstest]
fn invalid_txs_mid_block(
    #[values(OpHardfork::Bedrock, OpHardfork::Canyon, OpHardfork::Isthmus, OpHardfork::Jovian)]
    fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.txs = vec![
        store_deposit(1),
        call(SENDER, 0, STORAGE),
        call(SENDER, 5, STORAGE),
        call(POOR, 0, STORAGE),
        user_tx(Ty::Eip1559, SENDER, 1, TxKind::Call(STORAGE), Bytes::new(), 20_000),
        call(SENDER, 1, LOGGER),
        store_deposit(2),
    ];
    let run = assert_block_parity(&case);
    let failures: Vec<(usize, &Failure)> = run.failures();
    let classes: Vec<_> = failures
        .iter()
        .map(|(index, failure)| match &failure.kind {
            FailureKind::InvalidTx { class, .. } if failure.invalid_payload => (*index, class),
            other => panic!("transaction {index} failed with {other:?}"),
        })
        .collect();
    assert_eq!(
        classes,
        [
            (2, &common::Invalid::Nonce),
            (3, &common::Invalid::Funds),
            (4, &common::Invalid::IntrinsicGas)
        ]
    );
}

/// A transaction whose gas limit times its gas price does not fit in 128 bits fails the block
/// like in the reference, as an invalid payload, although its sender holds the amount.
#[rstest]
fn payment_above_128_bits_fails_the_block(
    #[values(OpHardfork::Bedrock, OpHardfork::Isthmus, OpHardfork::Lagoon)] fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.state.insert(SENDER_2, Account::with_balance(U256::MAX >> 1));
    let unpayable = TxLegacy {
        chain_id: Some(CHAIN_ID),
        gas_price: 1 << 108,
        gas_limit: 1 << 20,
        to: TxKind::Call(LOGGER),
        ..Default::default()
    };
    let unpayable = OpTxEnvelope::Legacy(unpayable.into_signed(Signature::test_signature()));
    case.txs = vec![
        store_deposit(1),
        Recovered::new_unchecked(unpayable, SENDER_2),
        call(SENDER, 0, LOGGER),
    ];

    let run = assert_block_parity(&case);

    let failures = run.failures();
    let [(1, failure)] = failures[..] else { panic!("{failures:?}") };
    assert!(failure.invalid_payload);
    assert!(matches!(
        failure.kind,
        FailureKind::InvalidTx { class: common::Invalid::PaymentOverflow, .. }
    ));
}

/// Pseudo-random bytes, which compress badly.
fn incompressible(len: usize) -> Bytes {
    let mut bytes = Vec::with_capacity(len + 32);
    let mut seed = B256::repeat_byte(7);
    while bytes.len() < len {
        seed = keccak256(seed);
        bytes.extend_from_slice(seed.as_slice());
    }
    bytes.truncate(len);
    bytes.into()
}

/// From Jovian, a transaction whose DA footprint exceeds what the block has left fails the block
/// like in the reference, and a small transaction after it executes.
#[rstest]
fn da_footprint_above_the_block_limit(
    #[values(OpHardfork::Jovian, OpHardfork::Karst, OpHardfork::Lagoon)] fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.state.insert(L1_BLOCK_CONTRACT, l1_block(u64::from(u16::MAX)));
    case.gas_limit = 10_000_000;
    case.txs = vec![
        store_deposit(1),
        user_tx(Ty::Eip1559, SENDER, 0, TxKind::Call(LOGGER), incompressible(4_096), 400_000),
        call(SENDER, 0, STORAGE),
    ];
    let run = assert_block_parity(&case);
    let failures = run.failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(matches!(failures[0].1.kind, FailureKind::DaFootprint { .. }), "{failures:?}");
    assert!(run.output().blob_gas_used > 0);
}

// ---------------------------------------------------------------------------------------------
// Post-execution refunds
// ---------------------------------------------------------------------------------------------

fn entries(entries: &[(u64, u64)]) -> Vec<SDMGasEntry> {
    entries.iter().map(|&(index, gas_refund)| SDMGasEntry { index, gas_refund }).collect()
}

fn verify(refunds: &[(u64, u64)]) -> Mode {
    Mode::Verify(payload(NUMBER, entries(refunds)))
}

/// A deposit and three user transactions: a storage write, a log and a storage clear.
fn sdm_user_txs() -> Vec<Recovered<OpTxEnvelope>> {
    vec![
        store_deposit(1),
        user_tx(Ty::Eip1559, SENDER, 0, TxKind::Call(STORAGE), word(9), 100_000),
        call(SENDER, 1, LOGGER),
        user_tx(Ty::Legacy, SENDER, 2, TxKind::Call(STORAGE), word(0), 100_000),
    ]
}

/// [`sdm_user_txs`] and the post-exec transaction with `refunds`.
fn with_post_exec(refunds: &[(u64, u64)]) -> Vec<Recovered<OpTxEnvelope>> {
    let mut txs = sdm_user_txs();
    txs.push(post_exec_tx(NUMBER, entries(refunds)));
    txs
}

/// A block on a chain with `fork` from genesis that verifies `refunds`.
fn sdm_block(fork: OpHardfork, refunds: &[(u64, u64)]) -> BlockCase {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.mode = verify(refunds);
    case.txs = with_post_exec(refunds);
    case
}

const SDM_FORKS: [OpHardfork; 6] = [
    OpHardfork::Canyon,
    OpHardfork::Holocene,
    OpHardfork::Isthmus,
    OpHardfork::Jovian,
    OpHardfork::Karst,
    OpHardfork::Lagoon,
];

/// A verifier applies the refunds of one or several transactions and settles them with the
/// sender, the beneficiary and the fee vaults like the reference, with and without operator fee.
#[rstest]
fn verified_refunds_settle_like_the_reference(
    #[values(&[(1, 5_000)][..], &[(1, 5_000), (3, 2_000)][..], &[(2, 1), (3, 7_000)][..])]
    refunds: &[(u64, u64)],
) {
    let runs = assert_all(SDM_FORKS.map(|fork| (format!("{fork:?}"), sdm_block(fork, refunds))));
    for (name, run) in runs {
        assert!(run.failures().is_empty(), "{name}: {:?}", run.failures());
        for &(index, refund) in refunds {
            let adjustment = run.executed(index as usize).adjustment.as_ref();
            assert_eq!(adjustment.map(|a| a.refund), Some(refund), "{name}: {index}");
        }
    }
}

/// Every invalid post-exec payload fails the block like in the reference, with the same
/// reason, as an invalid payload.
#[rstest]
#[case::empty_entries(verify(&[]), with_post_exec(&[]))]
#[case::zero_refund(verify(&[(1, 0)]), with_post_exec(&[(1, 0)]))]
#[case::duplicate_index(verify(&[(1, 10), (1, 20)]), with_post_exec(&[(1, 10), (1, 20)]))]
#[case::decreasing_index(verify(&[(3, 10), (1, 20)]), with_post_exec(&[(3, 10), (1, 20)]))]
#[case::entry_for_a_deposit(verify(&[(0, 10)]), with_post_exec(&[(0, 10)]))]
#[case::entry_for_the_post_exec_tx(verify(&[(4, 10)]), with_post_exec(&[(4, 10)]))]
#[case::refund_above_gas_used(verify(&[(1, 10_000_000)]), with_post_exec(&[(1, 10_000_000)]))]
#[case::payload_mismatch(verify(&[(1, 10)]), with_post_exec(&[(1, 11)]))]
#[case::duplicate_post_exec_tx(verify(&[(1, 10)]), {
    let mut txs = with_post_exec(&[(1, 10)]);
    txs.push(post_exec_tx(NUMBER, entries(&[(1, 10)])));
    txs
})]
#[case::missing_post_exec_tx(verify(&[(1, 10)]), sdm_user_txs())]
#[case::unconsumed_entries(verify(&[(1, 10), (9, 10)]), with_post_exec(&[(1, 10), (9, 10)]))]
#[case::wrong_block_number(
    Mode::Verify(payload(NUMBER + 1, entries(&[(1, 10)]))),
    {
        let mut txs = sdm_user_txs();
        txs.push(post_exec_tx(NUMBER + 1, entries(&[(1, 10)])));
        txs
    }
)]
#[case::invalid_mode(
    Mode::Invalid("the payload does not decode".into()),
    with_post_exec(&[(1, 10)])
)]
#[case::post_exec_tx_when_disabled(Mode::Disabled, with_post_exec(&[(1, 10)]))]
fn invalid_post_exec_payloads_fail_the_block(
    #[case] mode: Mode,
    #[case] txs: Vec<Recovered<OpTxEnvelope>>,
    #[values(OpHardfork::Canyon, OpHardfork::Isthmus, OpHardfork::Jovian, OpHardfork::Lagoon)]
    fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.mode = mode;
    case.txs = txs;
    let run = assert_block_parity(&case);
    let failures = run
        .pre_execution
        .as_ref()
        .err()
        .into_iter()
        .chain(run.failures().into_iter().map(|(_, failure)| failure))
        .chain(run.output.iter().filter_map(|output| output.as_ref().err()));
    let invalid_payload = failures.filter(|failure| {
        failure.invalid_payload && matches!(failure.kind, FailureKind::InvalidPostExecPayload(_))
    });
    assert!(invalid_payload.count() > 0, "{run:?}");
}

/// A refunded transaction whose EVM input has an empty encoding pays no L1 data fee and no
/// operator fee, and the settlement of its refund still takes back from the operator fee vault
/// the operator fee of the refunded gas, computed from the encoding of the signed transaction,
/// like in the reference. From Isthmus that fails the transaction if the vault holds less.
#[rstest]
fn refund_of_a_tx_with_an_unencoded_evm_input_settles_like_the_reference(
    #[values(false, true)] declined: bool,
    #[values(false, true)] vault_funded: bool,
) {
    let runs = assert_all(SDM_FORKS.map(|fork| {
        let mut case = sdm_block(fork, &[(1, 5_000)]);
        case.unencoded.insert(1);
        if declined {
            case.declined.insert(1);
        }
        if vault_funded {
            let vault = Account::with_balance(U256::from(10u64.pow(12)));
            case.state.insert(OPERATOR_FEE_RECIPIENT, vault);
        }
        (format!("{fork:?}"), case)
    }));
    for (name, run) in runs.iter().filter(|_| !declined) {
        let isthmus = !name.starts_with("Canyon") && !name.starts_with("Holocene");
        if isthmus && !vault_funded {
            let underflow = |failure: &Failure| {
                matches!(
                    failure.kind,
                    FailureKind::SettlementUnderflow { address: OPERATOR_FEE_RECIPIENT, .. }
                )
            };
            assert!(run.failures().iter().any(|(i, f)| *i == 1 && underflow(f)), "{name}");
        } else {
            let operator_fee = run.executed(1).adjustment.as_ref().map(|a| a.operator_fee);
            assert_eq!(operator_fee.is_some_and(|fee| !fee.is_zero()), isthmus, "{name}");
        }
    }
}

/// A verifier counts the post-exec transaction as in the block once it is committed: after a
/// commit condition declined it, the block lacks it. The reference finishes that block.
#[rstest]
fn declined_post_exec_tx_leaves_the_block_without_it(
    #[values(OpHardfork::Isthmus, OpHardfork::Lagoon)] fork: OpHardfork,
) {
    let mut case = sdm_block(fork, &[(1, 5_000)]);
    case.declined.insert(case.txs.len() - 1);

    let run = assert_block_parity(&case);

    let missing = Failure {
        kind: FailureKind::InvalidPostExecPayload(MISSING_POST_EXEC_TX.into()),
        invalid_payload: true,
    };
    assert_eq!(run.output, Some(Err(missing)));
    assert!(matches!(run_oracle(&case).output, Some(Ok(_))), "the reference finishes the block");
}

const FEE_VAULTS: [Address; 3] = [BASE_FEE_RECIPIENT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT];

/// Refunds settle like in the reference when the beneficiary is the sender or a fee vault, and
/// when the fee vaults do not exist before the block or already hold a balance.
#[rstest]
fn refunds_settle_with_any_beneficiary(
    #[values(BENEFICIARY, SENDER, BASE_FEE_RECIPIENT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT)]
    beneficiary: Address,
    #[values(false, true)] vaults_exist: bool,
) {
    assert_all(SDM_FORKS.map(|fork| {
        let mut case = sdm_block(fork, &[(1, 5_000), (3, 2_000)]);
        case.beneficiary = beneficiary;
        if vaults_exist {
            for vault in FEE_VAULTS {
                case.state.insert(vault, Account::with_balance(U256::from(1_000_000)));
            }
        }
        (format!("{fork:?}"), case)
    }));
}

/// A refunded transaction that destroys the block's beneficiary settles like in the reference:
/// a creation whose init code self-destructs at the beneficiary's address, and a call of a
/// beneficiary contract that self-destructs.
#[rstest]
fn refund_of_a_tx_that_destroys_the_beneficiary(#[values(false, true)] created: bool) {
    let refunds = [(1, 5_000)];
    let forks = [
        OpHardfork::Canyon,
        OpHardfork::Ecotone,
        OpHardfork::Isthmus,
        OpHardfork::Jovian,
        OpHardfork::Lagoon,
    ];
    assert_all(forks.map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        case.mode = verify(&refunds);
        let tx = if created {
            case.beneficiary = SENDER.create(0);
            user_tx(Ty::Eip1559, SENDER, 0, TxKind::Create, destruct_code(), 200_000)
        } else {
            case.beneficiary = DESTRUCTOR;
            call(SENDER, 0, DESTRUCTOR)
        };
        case.txs = vec![store_deposit(1), tx, post_exec_tx(NUMBER, entries(&refunds))];
        (format!("{fork:?}"), case)
    }));
}

/// Creates, with `CREATE2` and salt zero, a contract from the init code in the calldata.
const FACTORY_CODE: &[u8] =
    &[0x36, 0x60, 0x00, 0x60, 0x00, 0x37, 0x60, 0x00, 0x36, 0x60, 0x00, 0x60, 0x00, 0xf5, 0x00];
const FACTORY: Address = address!("0x00000000000000000000000000000000000000c6");
/// Writes 1 to slot 0 and deploys code that logs the words in slots 0 and 5.
const LOGGING_INIT_CODE: &[u8] = &[
    0x60, 0x01, 0x60, 0x00, 0x55, 0x60, 0x12, 0x60, 0x11, 0x60, 0x00, 0x39, 0x60, 0x12, 0x60, 0x00,
    0xf3, 0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x05, 0x54, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60,
    0x00, 0xa0, 0x00,
];

/// The beneficiary of a block is a contract that a refunded transaction creates with `CREATE2`,
/// and whose constructor writes a slot. The settlement credits the beneficiary after the
/// creation, and a second refunded transaction calls the contract, which reads the slot its
/// constructor wrote and one it did not write. The address of the contract has no account or a
/// balance before the block.
#[rstest]
fn refund_of_a_tx_that_creates_the_beneficiary(#[values(false, true)] funded: bool) {
    let refunds = [(1, 5_000), (2, 1_000)];
    let created = FACTORY.create2(B256::ZERO, keccak256(LOGGING_INIT_CODE));
    let runs = assert_all(SDM_FORKS.map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        case.state.insert(FACTORY, Account::with_code(FACTORY_CODE));
        if funded {
            case.state.insert(created, Account::with_balance(U256::from(1_000)));
        }
        case.beneficiary = created;
        case.mode = verify(&refunds);
        let init_code = Bytes::from_static(LOGGING_INIT_CODE);
        case.txs = vec![
            store_deposit(1),
            user_tx(Ty::Eip1559, SENDER, 0, TxKind::Call(FACTORY), init_code, 300_000),
            call(SENDER, 1, created),
            post_exec_tx(NUMBER, entries(&refunds)),
        ];
        (format!("{fork:?}"), case)
    }));
    for (name, run) in runs {
        assert!(run.failures().is_empty(), "{name}: {:?}", run.failures());
        let beneficiary = run.executed(1).adjustment.as_ref().map(|a| a.beneficiary);
        assert!(beneficiary.is_some_and(|delta| !delta.is_zero()), "{name}: {beneficiary:?}");
        let logs = run.output().receipts[2].logs();
        assert_eq!(logs.len(), 1, "{name}");
        assert_eq!(logs[0].data.data[..32], word(1)[..], "{name}");
    }
}

/// A block in which a transaction creates with `CREATE2` a contract at an address whose storage
/// is not empty before the block, and that has neither code nor nonce, and a later transaction
/// calls the contract, which reads the slot its constructor wrote and one that only the storage
/// before the block holds. The creating transaction may have a refund, and the contract may be
/// the block's beneficiary.
fn creation_over_storage(
    refunded: bool,
    beneficiary: bool,
) -> [(String, BlockCase); SDM_FORKS.len()] {
    let refunds: &[(u64, u64)] = if refunded { &[(1, 5_000)] } else { &[] };
    let created = FACTORY.create2(B256::ZERO, keccak256(LOGGING_INIT_CODE));
    SDM_FORKS.map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        case.state.insert(FACTORY, Account::with_code(FACTORY_CODE));
        let mut account = Account::default();
        account.storage.insert(U256::from(5), U256::from(7));
        case.state.insert(created, account);
        if beneficiary {
            case.beneficiary = created;
        }
        let init_code = Bytes::from_static(LOGGING_INIT_CODE);
        case.txs = vec![
            store_deposit(1),
            user_tx(Ty::Eip1559, SENDER, 0, TxKind::Call(FACTORY), init_code, 300_000),
            call(SENDER, 1, created),
        ];
        if refunded {
            case.mode = verify(refunds);
            case.txs.push(post_exec_tx(NUMBER, entries(refunds)));
        }
        (format!("{fork:?}"), case)
    })
}

/// A contract created over storage reads it like in the reference, also when the refund of its
/// creation settles it as the block's beneficiary.
#[rstest]
fn creation_over_storage_reads_like_the_reference(
    #[values(false, true)] refunded: bool,
    #[values(false, true)] beneficiary: bool,
) {
    for (name, run) in assert_all(creation_over_storage(refunded, beneficiary)) {
        let logs = run.output().receipts[2].logs();
        assert_eq!(logs.len(), 1, "{name}");
        assert_eq!(logs[0].data.data[..32], word(1)[..], "{name}");
    }
}

/// The accounts that a source of state changes marks as created.
#[derive(Default)]
struct Created(Vec<Address>);

impl StateChangeSink for Created {
    type Error = core::convert::Infallible;

    fn account(&mut self, change: AccountChangeRef<'_>) -> Result<(), Self::Error> {
        if change.created {
            self.0.push(change.address);
        }
        Ok(())
    }
}

/// The result of a transaction that creates a contract does not mark it as created if the
/// settlement of its refund changed the contract as the block's beneficiary: the settlement
/// writes the account anew. Committing the result marks it, and the state changes of the result
/// alone are still those of the commit.
#[rstest]
fn refunded_creation_of_the_beneficiary_is_unmarked_in_its_result(
    #[values(false, true)] refunded: bool,
    #[values(false, true)] beneficiary: bool,
) {
    let created = FACTORY.create2(B256::ZERO, keccak256(LOGGING_INIT_CODE));
    for (name, case) in creation_over_storage(refunded, beneficiary) {
        let mut executor = block::new_executor(&case);
        executor.apply_pre_execution_changes().unwrap();
        executor.execute_transaction(&case.txs[0]).unwrap();

        let result = executor.execute_transaction_without_commit(&case.txs[1]).unwrap();

        let mut marked = Created::default();
        let Ok(()) = result.result().pending_state.visit(&mut marked);
        assert_eq!(marked.0.contains(&created), !(refunded && beneficiary), "{name}");
        assert_eq!(block::diff_detached(&case), Vec::<String>::new(), "{name}");
    }
}

/// Before Cancun, a contract with storage self-destructs, and a refunded transaction re-creates
/// it with `CREATE2` as the block's beneficiary. A later call reads the slot that the new
/// constructor wrote and one that only the destroyed contract held, like in the reference.
#[rstest]
fn recreated_beneficiary_reads_like_the_reference(#[values(false, true)] refunded: bool) {
    let refunds: &[(u64, u64)] = if refunded { &[(2, 5_000)] } else { &[] };
    let created = FACTORY.create2(B256::ZERO, keccak256(LOGGING_INIT_CODE));
    let mut case = BlockCase::new(hardforks(OpHardfork::Canyon, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.state.insert(FACTORY, Account::with_code(FACTORY_CODE));
    let mut account = Account::with_code(destruct_code());
    account.nonce = 1;
    account.storage.insert(U256::from(5), U256::from(7));
    case.state.insert(created, account);
    case.beneficiary = created;
    let init_code = Bytes::from_static(LOGGING_INIT_CODE);
    case.txs = vec![
        store_deposit(1),
        call(SENDER, 0, created),
        user_tx(Ty::Eip1559, SENDER, 1, TxKind::Call(FACTORY), init_code, 300_000),
        call(SENDER, 2, created),
    ];
    if refunded {
        case.mode = verify(refunds);
        case.txs.push(post_exec_tx(NUMBER, entries(refunds)));
    }
    let run = assert_block_parity(&case);
    let logs = run.output().receipts[3].logs();
    assert_eq!(logs.len(), 1, "{run:?}");
}

/// A refund of all the gas that a transaction used takes back everything that the beneficiary
/// and the base fee vault were paid. Each of them is empty after the block if it did not exist
/// before, and holds its balance from before the block if it did.
#[rstest]
fn full_refund_returns_the_fee_recipients_to_their_balances(
    #[values(false, true)] beneficiary_existed: bool,
    #[values(false, true)] vault_existed: bool,
) {
    assert_all(SDM_FORKS.map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        if beneficiary_existed {
            case.state.insert(BENEFICIARY, Account::with_balance(U256::from(1_000)));
        }
        if vault_existed {
            case.state.insert(BASE_FEE_RECIPIENT, Account::with_balance(U256::from(1_000)));
        }
        case.txs = vec![store_deposit(1), call(SENDER, 0, LOGGER)];
        let evm_gas_used = run_oracle(&case).executed(1).evm_gas_used;
        let refunds = [(1, evm_gas_used)];
        case.mode = verify(&refunds);
        case.txs.push(post_exec_tx(NUMBER, entries(&refunds)));
        (format!("{fork:?}"), case)
    }));
}

/// A deposit, then user transactions whose refunds a producer clips or discards: a storage write,
/// a storage clear with an EIP-3529 refund, a log, a call with calldata whose EIP-7623 floor is
/// above its execution gas, and a reverting call.
fn produce_txs() -> Vec<Recovered<OpTxEnvelope>> {
    vec![
        store_deposit(1),
        user_tx(Ty::Eip1559, SENDER, 0, TxKind::Call(STORAGE), word(9), 100_000),
        user_tx(Ty::Eip1559, SENDER, 1, TxKind::Call(STORAGE), word(0), 100_000),
        call(SENDER, 2, LOGGER),
        user_tx(Ty::Eip1559, SENDER, 3, TxKind::Call(LOGGER), incompressible(2_000), 200_000),
        call(SENDER, 4, REVERTER),
    ]
}

/// Proposed refunds of [`produce_txs`]: on the deposit, within the gas spent, above the net
/// saving, above the gas spent, under the calldata floor, and small.
const PROPOSED: [(u64, u64); 6] =
    [(0, 7_000), (1, 5_000), (2, 20_000), (3, 10_000_000), (4, 30_000), (5, 1_000)];

const PRODUCE_FORKS: [OpHardfork; 6] = [
    OpHardfork::Canyon,
    OpHardfork::Holocene,
    OpHardfork::Isthmus,
    OpHardfork::Jovian,
    OpHardfork::Karst,
    OpHardfork::Lagoon,
];

/// Verifies the block of `case` that `producer` produced: with its entries in the payload and
/// a post-exec transaction last, both executors accept it and end in the producer's state.
#[track_caller]
fn verify_produced(case: &BlockCase, producer: &Run) {
    let mut verifier = case.clone();
    verifier.mode = Mode::Verify(payload(NUMBER, producer.produced.clone()));
    verifier.txs.push(post_exec_tx(NUMBER, producer.produced.clone()));
    let run = assert_block_parity(&verifier);
    assert!(run.failures().is_empty(), "{:?}", run.failures());
    assert_eq!(run.output().gas_used, producer.output().gas_used);
    assert_eq!(run.output().bundle, producer.output().bundle);
}

/// A producer takes, clips or discards the refunds of its source like the reference: it
/// discards the refund of a deposit and one above the gas spent, and clips one above the net
/// saving under the EIP-3529 cap and the EIP-7623 floor. Its entries and block match, and a
/// verifier of either producer's block accepts it.
#[test]
fn produced_refunds_match_and_verify() {
    let cases = PRODUCE_FORKS.map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        case.mode = Mode::Produce(Some(Refunds::fixed(&PROPOSED)));
        case.txs = produce_txs();
        (format!("{fork:?}"), case)
    });
    for (name, case) in cases {
        let (new, oracle) = compare(&case).unwrap_or_else(|message| panic!("{name}: {message}"));
        assert!(new.failures().is_empty(), "{name}: {:?}", new.failures());
        assert!(!new.produced.is_empty(), "{name}");
        assert!(new.produced.iter().all(|entry| entry.index != 0 && entry.index != 3), "{name}");
        verify_produced(&case, &new);
        verify_produced(&case, &oracle);
    }
}

/// A producer undoes what its refund source saw of a declined or an invalid candidate like the
/// reference, so that neither leaks into the refunds of later transactions.
#[rstest]
fn producer_undoes_declined_and_invalid_candidates(
    #[values(OpHardfork::Canyon, OpHardfork::Isthmus, OpHardfork::Jovian, OpHardfork::Lagoon)]
    fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.mode = Mode::Produce(Some(Refunds { growing: 400, ..Default::default() }));
    case.txs = vec![
        store_deposit(1),
        call(SENDER, 0, LOGGER),
        call(SENDER, 1, LOGGER),
        call(SENDER, 7, LOGGER),
        call(SENDER, 1, LOGGER),
        call(SENDER, 2, LOGGER),
    ];
    case.declined.insert(2);
    let run = assert_block_parity(&case);
    assert!(matches!(run.txs[2], TxRun::Declined(_)));
    assert_eq!(run.failures().len(), 1);
    assert_eq!(run.produced, entries(&[(1, 400), (2, 800), (3, 1_200)]));
    verify_produced(
        &BlockCase {
            declined: Default::default(),
            txs: [&case.txs[..2], &case.txs[4..]].concat(),
            ..case
        },
        &run,
    );
}

/// Known intended: a producer without a refund observer produces like the reference with its
/// null refund policy, which refunds nothing.
#[test]
fn producer_without_an_observer_refunds_nothing() {
    let cases = PRODUCE_FORKS.map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        case.mode = Mode::Produce(None);
        case.txs = produce_txs();
        (format!("{fork:?}"), case)
    });
    for (name, run) in assert_all(cases) {
        assert!(run.produced.is_empty(), "{name}");
        let unadjusted =
            |tx: &TxRun| matches!(tx, TxRun::Executed(info) if info.adjustment.is_none());
        assert!(run.txs.iter().all(unadjusted), "{name}");
    }
}

/// A verifier resumed at any transaction index, after a prefix that another executor ran,
/// continues the block like the reference.
#[rstest]
fn resumed_verifier_continues_like_the_reference(
    #[values(1, 2, 3, 4)] index: usize,
    #[values(OpHardfork::Isthmus, OpHardfork::Jovian, OpHardfork::Lagoon)] fork: OpHardfork,
) {
    let full = sdm_block(fork, &[(1, 5_000), (3, 2_000)]);
    let mut prefix = full.clone();
    prefix.txs.truncate(index);
    prefix.finish = false;
    let prefix = assert_block_parity(&prefix);

    let mut suffix = full.clone();
    suffix.state = state_after(&full.state, &prefix.output().bundle);
    suffix.txs = full.txs[index..].to_vec();
    suffix.resume_at = Some(index as u64);
    let run = assert_block_parity(&suffix);
    assert!(run.failures().is_empty(), "{:?}", run.failures());
    assert!(matches!(run.output, Some(Ok(_))), "{:?}", run.output);
}

/// Resuming a producer, or a verifier of an invalid payload, fails like in the reference.
#[rstest]
#[case::producer(Mode::Produce(None))]
#[case::invalid_mode(Mode::Invalid("the payload does not decode".into()))]
#[case::wrong_block_number(Mode::Verify(payload(NUMBER + 1, entries(&[(1, 10)]))))]
#[case::zero_refund(verify(&[(1, 0)]))]
fn resume_fails_like_the_reference(
    #[case] mode: Mode,
    #[values(OpHardfork::Isthmus, OpHardfork::Lagoon)] fork: OpHardfork,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.mode = mode;
    case.resume_at = Some(1);
    case.txs = vec![call(SENDER, 0, LOGGER)];
    let run = assert_block_parity(&case);
    assert!(run.pre_execution.is_err());
}

/// The value of the `L1Block` slot of the operator fee parameters with `scalar` and `constant`,
/// and the DA footprint scalar of [`base_state`]. [`base_state`] holds the scalar 2000 and the
/// constant 1000.
fn operator_fee_slot(scalar: u64, constant: u64) -> U256 {
    (U256::from(400) << 96) | (U256::from(scalar) << 64) | U256::from(constant)
}

/// The gas limit of a write of the operator fee parameters that runs out of gas at its `SSTORE`,
/// so that the write does not happen.
const FEE_WRITE_OUT_OF_GAS: u64 = 23_000;

/// A user transaction from [`SENDER`] with `gas_limit` that writes `value` to the slot of the
/// operator fee parameters of an `L1Block` contract with [`SET_SLOT_8_CODE`].
fn fee_slot_write(nonce: u64, value: U256, gas_limit: u64) -> Recovered<OpTxEnvelope> {
    let input = B256::from(value).into();
    user_tx(Ty::Eip1559, SENDER, nonce, TxKind::Call(L1_BLOCK_CONTRACT), input, gas_limit)
}

/// A deposit with `gas_limit` that writes `value` to the slot of the operator fee parameters of
/// an `L1Block` contract with [`SET_SLOT_8_CODE`].
fn fee_slot_deposit(value: U256, gas_limit: u64) -> Recovered<OpTxEnvelope> {
    deposit(TxKind::Call(L1_BLOCK_CONTRACT), B256::from(value).into(), gas_limit)
}

/// The settlement of a refund reads the operator fee parameters at the first refunded
/// transaction of the block and keeps them, while the EVM charged the operator fee with the
/// parameters at the first transaction of a user: a deposit between the two that changes them
/// changes the operator fee that the refund moves back, and not the one that the EVM charges.
#[rstest]
fn settlement_reads_the_fee_parameters_at_the_first_refunded_transaction(
    #[values(OpHardfork::Isthmus, OpHardfork::Lagoon)] fork: OpHardfork,
) {
    let refund = 5_000;
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.state.get_mut(&L1_BLOCK_CONTRACT).unwrap().code = Bytes::from_static(SET_SLOT_8_CODE);
    case.mode = verify(&[(3, refund)]);
    case.txs = vec![
        store_deposit(1),
        call(SENDER, 0, LOGGER),
        fee_slot_deposit(operator_fee_slot(9_000, 5_000), 100_000),
        user_tx(Ty::Eip1559, SENDER, 1, TxKind::Call(STORAGE), word(9), 100_000),
        post_exec_tx(NUMBER, entries(&[(3, refund)])),
    ];
    let run = assert_block_parity(&case);

    let refunded = run.executed(3);
    let gas = U256::from(refunded.evm_gas_used);
    let refund = U256::from(refund);
    let scalar = U256::from(9_000);
    let expected = if fork == OpHardfork::Isthmus {
        gas * scalar / U256::from(1_000_000) - (gas - refund) * scalar / U256::from(1_000_000)
    } else {
        refund * scalar * U256::from(100)
    };
    assert_eq!(refunded.adjustment.as_ref().unwrap().operator_fee, expected);
}

/// Where in a block a write of the operator fee parameters happens, relative to the refunded
/// transactions.
#[derive(Clone, Copy, Debug)]
enum FeeWrite {
    /// The first transaction of a user, before any refunded one.
    FirstUserTx,
    /// After a transaction of a user, before the first refunded transaction.
    BeforeFirstRefunded,
    /// The first refunded transaction, after a deposit that wrote other parameters.
    ByFirstRefunded,
    /// Between two refunded transactions, after a deposit that wrote other parameters before
    /// the first.
    BetweenRefunded,
    /// After the last refunded transaction.
    AfterLastRefunded,
}

/// How a block of [`fee_write_block`] treats its refunds and its write.
#[derive(Clone, Copy, Debug)]
struct FeeWriteBlock {
    /// Whether a producer grants the refunds, or a verifier applies them.
    produce: bool,
    /// Whether the write runs out of gas before it stores the parameters.
    out_of_gas: bool,
}

/// A block with refunded calls of [`LOGGER`] and a write of `value` to the operator fee
/// parameters at `position`, by a deposit or by a user transaction.
fn fee_write_block(
    fork: OpHardfork,
    position: FeeWrite,
    by_deposit: bool,
    value: U256,
    how: FeeWriteBlock,
) -> BlockCase {
    // Parameters that differ from those of the base state and from every `value`.
    let earlier = operator_fee_slot(7_000, 3_000);
    let gas_limit = if how.out_of_gas { FEE_WRITE_OUT_OF_GAS } else { 100_000 };
    // A producer clips a refund to the net saving of a call, which is above this one.
    let refund = if how.produce { 1_000 } else { 5_000 };
    let mut nonce = 0;
    let mut next = || {
        nonce += 1;
        nonce - 1
    };
    let mut txs = vec![store_deposit(1)];
    let mut refunded = Vec::new();
    let mut push_refunded = |txs: &mut Vec<_>, tx| {
        refunded.push((txs.len() as u64, refund));
        txs.push(tx);
    };
    let write = |nonce: u64| {
        if by_deposit {
            fee_slot_deposit(value, gas_limit)
        } else {
            fee_slot_write(nonce, value, gas_limit)
        }
    };
    match position {
        FeeWrite::FirstUserTx => {
            txs.push(write(if by_deposit { 0 } else { next() }));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
        }
        FeeWrite::BeforeFirstRefunded => {
            txs.push(call(SENDER, next(), LOGGER));
            txs.push(write(if by_deposit { 0 } else { next() }));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
        }
        FeeWrite::ByFirstRefunded => {
            txs.push(call(SENDER, next(), LOGGER));
            txs.push(fee_slot_deposit(earlier, 100_000));
            push_refunded(&mut txs, fee_slot_write(next(), value, gas_limit));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
        }
        FeeWrite::BetweenRefunded => {
            txs.push(call(SENDER, next(), LOGGER));
            txs.push(fee_slot_deposit(earlier, 100_000));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
            txs.push(write(if by_deposit { 0 } else { next() }));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
        }
        FeeWrite::AfterLastRefunded => {
            txs.push(call(SENDER, next(), LOGGER));
            txs.push(fee_slot_deposit(earlier, 100_000));
            push_refunded(&mut txs, call(SENDER, next(), LOGGER));
            txs.push(write(if by_deposit { 0 } else { next() }));
        }
    }

    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.state.get_mut(&L1_BLOCK_CONTRACT).unwrap().code = Bytes::from_static(SET_SLOT_8_CODE);
    if how.produce {
        case.mode = Mode::Produce(Some(Refunds::fixed(&refunded)));
    } else {
        case.mode = verify(&refunded);
        txs.push(post_exec_tx(NUMBER, entries(&refunded)));
    }
    case.txs = txs;
    case
}

/// Writes of the operator fee parameters by deposits and by user transactions before, by,
/// between and after the refunded transactions of a block, which change the scalar, the
/// constant or nothing, or run out of gas before they store, settle the refunds like the
/// reference with both operator fee formulas, in a verifier and in a producer.
#[test]
fn fee_parameter_writes_settle_refunds_like_the_reference() {
    let positions = [
        FeeWrite::FirstUserTx,
        FeeWrite::BeforeFirstRefunded,
        FeeWrite::ByFirstRefunded,
        FeeWrite::BetweenRefunded,
        FeeWrite::AfterLastRefunded,
    ];
    let values = [
        ("scalar", operator_fee_slot(9_000, 1_000)),
        ("constant", operator_fee_slot(2_000, 5_000)),
        ("unchanged", operator_fee_slot(2_000, 1_000)),
    ];
    let mut cases = Vec::new();
    for fork in [OpHardfork::Isthmus, OpHardfork::Jovian] {
        for produce in [false, true] {
            for out_of_gas in [false, true] {
                let how = FeeWriteBlock { produce, out_of_gas };
                for position in positions {
                    // The first refunded transaction is a transaction of a user.
                    let writers: &[bool] = if matches!(position, FeeWrite::ByFirstRefunded) {
                        &[false]
                    } else {
                        &[true, false]
                    };
                    for &by_deposit in writers {
                        for (change, value) in values {
                            let writer = if by_deposit { "deposit" } else { "user tx" };
                            let name =
                                format!("{fork:?} {how:?} {position:?} by {writer}, {change}");
                            let case = fee_write_block(fork, position, by_deposit, value, how);
                            cases.push((name, (how, case)));
                        }
                    }
                }
            }
        }
    }
    let hows: Vec<_> = cases.iter().map(|(_, (how, _))| *how).collect();
    let runs = assert_all(cases.into_iter().map(|(name, (_, case))| (name, case)));
    for ((name, run), how) in runs.iter().zip(hows) {
        let refunds = run
            .txs
            .iter()
            .filter(|tx| matches!(tx, TxRun::Executed(info) if info.adjustment.is_some()));
        assert_eq!(refunds.count(), if name.contains("AfterLast") { 1 } else { 2 }, "{name}");
        assert!(run.failures().is_empty(), "{name}: {:?}", run.failures());
        // A write that runs out of gas leaves the parameters that an earlier write stored, or
        // none.
        let slot = run
            .output()
            .bundle
            .accounts
            .get(&L1_BLOCK_CONTRACT)
            .and_then(|account| account.storage.get(&U256::from(8)))
            .map(|(_, present)| *present);
        if how.out_of_gas {
            let earlier = operator_fee_slot(7_000, 3_000);
            assert!(slot.is_none() || slot == Some(earlier), "{name}: {slot:?}");
        }
    }
}

/// A refunded transaction that a producer does not commit, because its commit condition
/// declines it or because its settlement takes more than the operator fee vault holds, has read
/// the fee parameters that settle the refunds of the block: a later refund settles with them
/// after a deposit wrote other ones, like in the reference.
#[rstest]
fn uncommitted_refund_keeps_the_settlement_fee_parameters(
    #[values(OpHardfork::Isthmus, OpHardfork::Jovian)] fork: OpHardfork,
    #[values(false, true)] declined: bool,
) {
    // The highest scalar that the slot holds. The vault holds less than the operator fee of a
    // refund of 1_000 gas at it, and more than that of a refund of 100 gas.
    let high = operator_fee_slot(u64::from(u32::MAX), 1_000);
    let vault = if fork == OpHardfork::Isthmus { 10u64.pow(6) } else { 10u64.pow(14) };
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.state.get_mut(&L1_BLOCK_CONTRACT).unwrap().code = Bytes::from_static(SET_SLOT_8_CODE);
    case.state.insert(OPERATOR_FEE_RECIPIENT, Account::with_balance(U256::from(vault)));
    let first_refund = if declined { 100 } else { 1_000 };
    // The proposals are by block index, which the uncommitted transaction does not take.
    case.mode = Mode::Produce(Some(Refunds::fixed(&[(3, first_refund), (4, 100)])));
    case.txs = vec![
        store_deposit(1),
        call(SENDER, 0, LOGGER),
        fee_slot_deposit(high, 100_000),
        call(SENDER, 1, LOGGER),
        fee_slot_deposit(operator_fee_slot(9_000, 1_000), 100_000),
        // The transaction at 3 is not committed, so its nonce is free again.
        call(SENDER, 1, LOGGER),
    ];
    if declined {
        case.declined.insert(3);
    }
    let run = assert_block_parity(&case);

    if declined {
        assert!(matches!(run.txs[3], TxRun::Declined(_)), "{:?}", run.txs[3]);
    } else {
        let failures = run.failures();
        assert!(
            matches!(
                failures.as_slice(),
                [(3, Failure { kind: FailureKind::SettlementUnderflow { address, .. }, .. })]
                    if *address == OPERATOR_FEE_RECIPIENT
            ),
            "{failures:?}"
        );
    }
    let refunded = run.executed(5);
    let gas = U256::from(refunded.evm_gas_used);
    let refund = U256::from(100);
    let scalar = U256::from(u32::MAX);
    let expected = if fork == OpHardfork::Isthmus {
        gas * scalar / U256::from(1_000_000) - (gas - refund) * scalar / U256::from(1_000_000)
    } else {
        refund * scalar * U256::from(100)
    };
    assert_eq!(refunded.adjustment.as_ref().unwrap().operator_fee, expected);
}

/// An executor resumed after a prefix with a refund reads the fee parameters at its own first
/// refunded transaction, after a deposit in the prefix or the suffix wrote other ones, like the
/// reference resumed at the same index. The block that one executor runs settles the later
/// refund with the parameters of its first refund.
#[rstest]
fn resumed_executor_reads_the_settlement_fee_parameters_again(
    #[values(OpHardfork::Isthmus, OpHardfork::Jovian)] fork: OpHardfork,
    #[values(2, 3)] index: usize,
) {
    let refunds = [(1, 5_000), (3, 5_000)];
    let mut full = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    full.state = base_state();
    full.state.get_mut(&L1_BLOCK_CONTRACT).unwrap().code = Bytes::from_static(SET_SLOT_8_CODE);
    full.mode = verify(&refunds);
    full.txs = vec![
        store_deposit(1),
        call(SENDER, 0, LOGGER),
        fee_slot_deposit(operator_fee_slot(9_000, 1_000), 100_000),
        call(SENDER, 1, LOGGER),
        post_exec_tx(NUMBER, entries(&refunds)),
    ];
    let whole = assert_block_parity(&full);

    let mut prefix = full.clone();
    prefix.txs.truncate(index);
    prefix.finish = false;
    let prefix = assert_block_parity(&prefix);
    let mut suffix = full.clone();
    suffix.state = state_after(&full.state, &prefix.output().bundle);
    suffix.txs = full.txs[index..].to_vec();
    suffix.resume_at = Some(index as u64);
    let resumed = assert_block_parity(&suffix);
    assert!(resumed.failures().is_empty(), "{:?}", resumed.failures());

    let operator_fee =
        |run: &Run, index: usize| run.executed(index).adjustment.as_ref().unwrap().operator_fee;
    assert_ne!(operator_fee(&resumed, 3 - index), operator_fee(&whole, 3));
}

/// Without an `L1Block` account, or with one that a transaction before the first refund deletes
/// as an empty account that it touched, the fee parameters that settle the refunds read as zero
/// like in the reference.
#[rstest]
fn settlement_without_an_l1_block_account_runs_like_the_reference(
    #[values(OpHardfork::Isthmus, OpHardfork::Jovian)] fork: OpHardfork,
    #[values(false, true)] deleted: bool,
) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    let refunds = [(2, 5_000), (3, 5_000)];
    case.mode = verify(&refunds);
    case.txs = if deleted {
        // The base state's `L1Block` account has storage and no code, nonce or balance, so a
        // call of it touches an empty account.
        vec![
            store_deposit(1),
            call(SENDER, 0, L1_BLOCK_CONTRACT),
            call(SENDER, 1, LOGGER),
            call(SENDER, 2, LOGGER),
        ]
    } else {
        case.state.remove(&L1_BLOCK_CONTRACT);
        vec![
            store_deposit(1),
            call(SENDER, 0, LOGGER),
            call(SENDER, 1, LOGGER),
            call(SENDER, 2, LOGGER),
        ]
    };
    case.txs.push(post_exec_tx(NUMBER, entries(&refunds)));
    let run = assert_block_parity(&case);
    assert!(run.failures().is_empty(), "{:?}", run.failures());
    if deleted {
        assert!(run.account(L1_BLOCK_CONTRACT).is_none());
    }
    for index in [2, 3] {
        let adjustment = run.executed(index).adjustment.as_ref().unwrap();
        assert_eq!(adjustment.operator_fee, U256::ZERO);
    }
}

// ---------------------------------------------------------------------------------------------
// Empty accounts
// ---------------------------------------------------------------------------------------------

/// A block whose second transaction calls [`HALTING_TOUCHER`], a deposit or a user transaction,
/// on a state with an empty account at [`RIPEMD160`], with or without storage, and at [`EMPTY`].
fn halting_touch_block(fork: OpHardfork, deposited: bool, with_storage: bool) -> BlockCase {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    let ripemd160 = if with_storage { empty_account() } else { Account::default() };
    case.state.insert(RIPEMD160, ripemd160);
    case.state.insert(EMPTY, empty_account());
    let to = TxKind::Call(HALTING_TOUCHER);
    let touching = if deposited {
        deposit(to, Bytes::new(), 200_000)
    } else {
        user_tx(Ty::Eip1559, SENDER, 0, to, Bytes::new(), 200_000)
    };
    case.txs = vec![store_deposit(1), touching, call(SENDER_2, 0, LOGGER)];
    case
}

/// Asserts that every block of `cases` runs like the reference, deletes the account at
/// [`RIPEMD160`] and keeps the one at [`EMPTY`].
#[track_caller]
fn assert_only_ripemd160_is_deleted(cases: impl IntoIterator<Item = (String, BlockCase)>) {
    for (name, run) in assert_all(cases) {
        let accounts = &run.output().bundle.accounts;
        let ripemd160 = accounts.get(&RIPEMD160).unwrap_or_else(|| panic!("{name}: no change"));
        assert_eq!((&ripemd160.present, ripemd160.status.as_str()), (&None, "Destroyed"), "{name}");
        assert!(!accounts.contains_key(&EMPTY), "{name}: {:?}", accounts.get(&EMPTY));
    }
}

/// A user transaction that halts after it called the RIPEMD-160 precompile and an empty account
/// deletes the empty account at the address of the precompile, whose touch outlasts the halt,
/// and keeps the other one. The block goes on like in the reference.
#[rstest]
fn halted_user_tx_deletes_an_empty_ripemd160(#[values(false, true)] with_storage: bool) {
    assert_only_ripemd160_is_deleted(
        DEPOSIT_FORKS
            .map(|fork| (format!("{fork:?}"), halting_touch_block(fork, false, with_storage))),
    );
}

/// A deposit that halts after it called the RIPEMD-160 precompile and an empty account deletes
/// the empty account at the address of the precompile, like a user transaction that halts, and
/// the block goes on like in the reference.
#[rstest]
fn failed_deposit_deletes_an_empty_ripemd160(#[values(false, true)] with_storage: bool) {
    assert_only_ripemd160_is_deleted(
        DEPOSIT_FORKS
            .map(|fork| (format!("{fork:?}"), halting_touch_block(fork, true, with_storage))),
    );
}

/// A block of two user transactions without a tip, whose first one calls `first`, on a state
/// with `account` at `address` and with `beneficiary` as the beneficiary.
fn zero_credit_block(
    fork: OpHardfork,
    address: Address,
    account: Account,
    beneficiary: Address,
    first: Address,
) -> (String, BlockCase) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.state.insert(address, account);
    case.beneficiary = beneficiary;
    let untipped = |nonce, to| {
        user_tx_tipping(Ty::Eip1559, SENDER, nonce, TxKind::Call(to), Bytes::new(), 100_000, 0)
    };
    case.txs = vec![untipped(0, first), untipped(1, LOGGER)];
    (format!("{fork:?}"), case)
}

/// An account that a transaction deletes, and that later transactions of the block credit
/// nothing, ends as deleted once like in the reference: a credit of nothing touches an account
/// and does not create it. The account is the operator fee vault, which is credited nothing
/// before Isthmus, or the beneficiary of transactions without a tip. It is deleted as an empty
/// account that the first credit of nothing touches, or before Cancun as a contract that
/// self-destructs.
#[rstest]
fn deleted_account_that_is_credited_nothing_ends_like_the_reference(
    #[values(OPERATOR_FEE_RECIPIENT, EMPTY)] address: Address,
    #[values(false, true)] destructs: bool,
) {
    let beneficiary = if address == OPERATOR_FEE_RECIPIENT { BENEFICIARY } else { address };
    let runs = assert_all(DEPOSIT_FORKS.map(|fork| {
        let (account, first) = if destructs {
            let mut account = Account::with_code(destruct_code());
            account.balance = U256::from(1_000);
            (account, address)
        } else {
            (empty_account(), LOGGER)
        };
        zero_credit_block(fork, address, account, beneficiary, first)
    }));
    for (name, run) in runs {
        let account = &run.output().bundle.accounts[&address];
        if account.present.is_none() {
            assert_eq!(account.status, "Destroyed", "{name}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The comparison itself
// ---------------------------------------------------------------------------------------------

fn output_mut(run: &mut Run) -> &mut block::Output {
    match &mut run.output {
        Some(Ok(output)) => output,
        other => panic!("the block did not finish: {other:?}"),
    }
}

fn executed_mut(run: &mut Run, index: usize) -> &mut block::TxInfo {
    match &mut run.txs[index] {
        TxRun::Executed(info) => info,
        other => panic!("transaction {index} did not execute: {other:?}"),
    }
}

/// The comparison reports a change of any part of a run, and the runs of different blocks.
#[test]
fn comparison_reports_every_difference() {
    type Perturbation = (&'static str, fn(&mut Run));
    let perturbations: [Perturbation; 16] = [
        ("pre-execution", |run| {
            run.pre_execution =
                Err(Failure { kind: FailureKind::BlockGasExceeded, invalid_payload: true });
        }),
        ("evm gas", |run| executed_mut(run, 1).evm_gas_used += 1),
        ("canonical gas", |run| executed_mut(run, 1).canonical_gas_used += 1),
        ("DA footprint", |run| executed_mut(run, 1).da_footprint += 1),
        ("deposit flag", |run| executed_mut(run, 1).is_deposit = true),
        ("adjustment", |run| {
            executed_mut(run, 1).adjustment.as_mut().unwrap().operator_fee += U256::from(1);
        }),
        ("failure", |run| {
            run.txs[2] = TxRun::Failed(Failure {
                kind: FailureKind::Other(String::new()),
                invalid_payload: false,
            });
        }),
        ("produced", |run| run.produced.push(SDMGasEntry { index: 1, gas_refund: 1 })),
        ("receipts", |run| output_mut(run).receipts.swap(1, 2)),
        ("receipts root", |run| output_mut(run).receipts_root = B256::ZERO),
        ("gas used", |run| output_mut(run).gas_used += 1),
        ("balance", |run| {
            let account = output_mut(run).bundle.accounts.get_mut(&SENDER).unwrap();
            account.present.as_mut().unwrap().balance += U256::from(1);
        }),
        ("status", |run| {
            output_mut(run).bundle.accounts.get_mut(&SENDER).unwrap().status = "Changed".into();
        }),
        ("storage", |run| {
            let account = output_mut(run).bundle.accounts.get_mut(&STORAGE).unwrap();
            account.storage.insert(U256::from(99), (U256::ZERO, U256::from(1)));
        }),
        ("missing contract", |run| {
            let code = Bytes::from_static(LOOP_CODE);
            output_mut(run).bundle.contracts.insert(keccak256(&code), code);
        }),
        ("reverts", |run| {
            output_mut(run).bundle.reverts[0].remove(&SENDER);
        }),
    ];
    let case = sdm_block(OpHardfork::Isthmus, &[(1, 5_000)]);
    let (new, oracle) = compare(&case).unwrap();
    for (name, perturb) in perturbations {
        let mut perturbed = oracle.clone();
        perturb(&mut perturbed);
        assert!(!diff(&new, &perturbed).is_empty(), "a change of the {name} goes unnoticed");
    }

    let store_code = Bytes::from_static(STORE_CODE);
    assert_eq!(new.account(STORAGE).unwrap().code_hash, keccak256(&store_code));
    let mut extra_final = new.clone();
    output_mut(&mut extra_final).bundle.contracts.insert(keccak256(&store_code), store_code);
    assert!(!diff(&extra_final, &oracle).is_empty(), "an extra final code goes unnoticed");
    let replaced = Bytes::from_static(&[0xfe]);
    let mut extra_replaced = new.clone();
    let contracts = &mut output_mut(&mut extra_replaced).bundle.contracts;
    contracts.insert(keccak256(&replaced), replaced.clone());
    assert!(diff(&extra_replaced, &oracle).is_empty(), "an extra replaced code is reported");
    output_mut(&mut extra_replaced).bundle.contracts.insert(keccak256(&replaced), Bytes::new());
    assert!(!diff(&extra_replaced, &oracle).is_empty(), "a code of another hash goes unnoticed");

    let (hooked, mut updates) = run_new_hooked(&case);
    assert_eq!(hooked, new);
    let bundle = &new.output().bundle;
    let after = state_after(&case.state, bundle);
    assert_eq!(state_after_updates(&case.state, &updates, &bundle.contracts), after);
    let sender = updates.iter().rposition(|update| update.address == SENDER).unwrap();
    updates.remove(sender);
    let without = state_after_updates(&case.state, &updates, &bundle.contracts);
    assert_ne!(without, after, "a missing state update goes unnoticed");

    let mut other = case.clone();
    other.state.get_mut(&SENDER).unwrap().balance -= U256::from(1);
    assert!(!diff(&run_new(&case), &run_oracle(&other)).is_empty());
}

// ---------------------------------------------------------------------------------------------
// Random blocks
// ---------------------------------------------------------------------------------------------

/// A transaction of a random block.
#[derive(Clone, Debug)]
enum Spec {
    Deposit(DepositKind),
    StoreDeposit(u64),
    /// A deposit that writes [`random_fee_slot`] of its value to the `L1Block` contract.
    FeeDeposit(u64),
    User {
        ty: Ty,
        from: Address,
        to: Address,
        input: u64,
        gas_limit: u64,
        nonce_offset: i64,
        tip: u64,
    },
    Create {
        from: Address,
        nonce_offset: i64,
    },
}

fn spec() -> impl Strategy<Value = Spec> {
    let senders = vec![SENDER, SENDER_2, POOR];
    // A nonce mostly in order, sometimes ahead of or behind the sender's.
    let nonce_offset = select(vec![0i64, 0, 0, 0, 0, 1, -1]);
    prop_oneof![
        1 => select(vec![
            DepositKind::Reverting,
            DepositKind::Halting,
            DepositKind::Minting,
            DepositKind::BelowIntrinsicGas,
            DepositKind::ValueAboveBalance,
            DepositKind::Creating,
            DepositKind::System,
            DepositKind::Touching,
            DepositKind::TouchingAndHalting,
        ])
        .prop_map(Spec::Deposit),
        1 => (0u64..4).prop_map(Spec::StoreDeposit),
        1 => (0u64..3).prop_map(Spec::FeeDeposit),
        3 => (
            select(vec![Ty::Legacy, Ty::Eip2930, Ty::Eip1559, Ty::Eip7702]),
            select(senders.clone()),
            select(vec![
                STORAGE,
                LOGGER,
                REVERTER,
                BURNER,
                DESTRUCTOR,
                HEIR,
                authority(),
                TOUCHER,
                HALTING_TOUCHER,
                RIPEMD160,
                EMPTY,
                L1_BLOCK_CONTRACT,
            ]),
            0u64..3,
            select(vec![25_000u64, 60_000, 100_000, 200_000]),
            nonce_offset.clone(),
            select(vec![TIP, TIP, 0]),
        )
            .prop_map(|(ty, from, to, input, gas_limit, nonce_offset, tip)| Spec::User {
                ty,
                from,
                to,
                input,
                gas_limit,
                nonce_offset,
                tip,
            }),
        1 => (select(senders), nonce_offset)
            .prop_map(|(from, nonce_offset)| Spec::Create { from, nonce_offset }),
    ]
}

/// The operator fee parameters that a transaction of a random block writes for `value`: those of
/// the base state for 0, other ones otherwise.
fn random_fee_slot(value: u64) -> U256 {
    operator_fee_slot(2_000 + 3_500 * value, 1_000 + 2_000 * value)
}

/// The accounts of a random block that the base state does not fix: the addresses that hold an
/// empty account, with a slot or without storage, and the beneficiary.
#[derive(Clone, Debug)]
struct Accounts {
    empty: Vec<Address>,
    with_storage: bool,
    beneficiary: Address,
}

fn accounts() -> impl Strategy<Value = Accounts> {
    let empty = vec![
        RIPEMD160,
        EMPTY,
        BENEFICIARY,
        BASE_FEE_RECIPIENT,
        L1_FEE_RECIPIENT,
        OPERATOR_FEE_RECIPIENT,
    ];
    let beneficiaries =
        vec![BENEFICIARY, BENEFICIARY, RIPEMD160, EMPTY, OPERATOR_FEE_RECIPIENT, DESTRUCTOR];
    let len = empty.len();
    (proptest::sample::subsequence(empty, 0..=len), any::<bool>(), select(beneficiaries)).prop_map(
        |(empty, with_storage, beneficiary)| Accounts { empty, with_storage, beneficiary },
    )
}

/// How a random block treats refunds.
#[derive(Clone, Copy, Debug)]
enum RefundMode {
    Disabled,
    /// Verifies the refunds of user transactions, up to the gas that any of them uses.
    Verify,
    /// Produces with the refunds, on any transaction and of any size, and a growing refund.
    Produce,
}

/// The block of `specs` on the chain of `fork` from genesis (`position` 0) or around its
/// activation, on the base state with `accounts`, with `refunds` as `refund_mode` says, whose
/// commit condition declines the transactions at the `declined` positions.
fn random_block(
    fork: OpHardfork,
    position: usize,
    accounts: &Accounts,
    specs: &[Spec],
    refunds: &[(usize, u64)],
    refund_mode: RefundMode,
    declined: &[usize],
) -> BlockCase {
    let (chain, timestamp) = if position == 0 || fork == OpHardfork::Bedrock {
        (hardforks(fork, &[]), TIMESTAMP)
    } else {
        (boundary_chain(fork), POSITIONS[position - 1].1)
    };
    let prague = chain.is_isthmus_active_at_timestamp(timestamp);
    let mut case = BlockCase::new(chain, NUMBER, timestamp);
    case.state = base_state();
    case.state.get_mut(&L1_BLOCK_CONTRACT).unwrap().code = Bytes::from_static(SET_SLOT_8_CODE);
    for address in &accounts.empty {
        let account = if accounts.with_storage { empty_account() } else { Account::default() };
        case.state.insert(*address, account);
    }
    case.beneficiary = accounts.beneficiary;
    let mut nonces = std::collections::BTreeMap::<Address, u64>::new();
    let mut nonce = |from: Address, offset: i64| {
        let next = nonces.entry(from).or_default();
        let nonce = next.saturating_add_signed(offset);
        if offset == 0 {
            *next += 1;
        }
        nonce
    };
    for spec in specs {
        let tx = match *spec {
            Spec::Deposit(kind) => deposit_of(kind),
            Spec::StoreDeposit(value) => store_deposit(value),
            Spec::FeeDeposit(value) => fee_slot_deposit(random_fee_slot(value), 100_000),
            Spec::User { ty, from, to, input, gas_limit, nonce_offset, tip } => {
                let ty = if ty == Ty::Eip7702 && !prague { Ty::Eip1559 } else { ty };
                let nonce = nonce(from, nonce_offset);
                let input = if to == L1_BLOCK_CONTRACT {
                    B256::from(random_fee_slot(input)).into()
                } else {
                    word(input)
                };
                user_tx_tipping(ty, from, nonce, TxKind::Call(to), input, gas_limit, tip)
            }
            Spec::Create { from, nonce_offset } => {
                let nonce = nonce(from, nonce_offset);
                let init_code = Bytes::from_static(INIT_CODE);
                user_tx(Ty::Eip1559, from, nonce, TxKind::Create, init_code, 200_000)
            }
        };
        case.txs.push(tx);
    }
    case.declined = declined.iter().copied().collect();
    let user =
        |index: usize| matches!(specs.get(index), Some(Spec::User { .. } | Spec::Create { .. }));
    match refund_mode {
        RefundMode::Disabled => {}
        RefundMode::Verify => {
            let refunds: std::collections::BTreeMap<u64, u64> = refunds
                .iter()
                .filter(|(index, _)| user(*index))
                .map(|&(index, refund)| (index as u64, refund.min(21_000)))
                .collect();
            let refunds: Vec<(u64, u64)> = refunds.into_iter().collect();
            if !refunds.is_empty() {
                case.mode = verify(&refunds);
                case.txs.push(post_exec_tx(NUMBER, entries(&refunds)));
            }
        }
        RefundMode::Produce => {
            let by_index = refunds.iter().map(|&(index, refund)| (index as u64, refund)).collect();
            case.mode = Mode::Produce(Some(Refunds { by_index, growing: 50 }));
        }
    }
    case
}

/// The position of a deposit that writes the operator fee parameters after the reference
/// rejected a transaction of a user in the checks of its sender, and before a transaction of a
/// user passes them. The EVM of the reference reads the fee parameters before it checks the
/// sender and keeps them for the block, and `op-evm2` reads them after, at the first transaction
/// that passes. A transaction of a user that writes them is read in front of by both. Only a
/// builder that skips a rejected transaction executes such a block.
fn fee_write_after_a_sender_rejection(specs: &[Spec], oracle: &Run) -> Option<usize> {
    let mut rejected = false;
    for (position, (spec, run)) in specs.iter().zip(&oracle.txs).enumerate() {
        match (spec, run) {
            (Spec::FeeDeposit(_), TxRun::Executed(_)) if rejected => return Some(position),
            (Spec::User { .. } | Spec::Create { .. }, TxRun::Failed(failure)) => {
                rejected |= matches!(
                    &failure.kind,
                    FailureKind::InvalidTx {
                        class: Invalid::Nonce | Invalid::Funds | Invalid::SenderHasCode,
                        ..
                    }
                );
            }
            (Spec::User { .. } | Spec::Create { .. }, _) => return None,
            _ => {}
        }
    }
    None
}

/// The transactions of `case` before `end`, without finishing the block.
fn prefix(case: &BlockCase, end: usize) -> BlockCase {
    let mut prefix = case.clone();
    prefix.txs.truncate(end);
    prefix.finish = false;
    prefix
}

/// The block of the transactions of `case` that `oracle` committed, in their order, with the
/// refunds of those that remain and none declined: the block that a builder skipping the others
/// produces.
fn committed_block(case: &BlockCase, oracle: &Run) -> BlockCase {
    let committed: Vec<usize> = (0..case.txs.len())
        .filter(|&position| matches!(oracle.txs.get(position), Some(TxRun::Executed(_))))
        .collect();
    let index_of = |position: u64| {
        committed.iter().position(|&kept| kept as u64 == position).map(|index| index as u64)
    };
    let mut block = case.clone();
    block.declined.clear();
    match &case.mode {
        Mode::Verify(payload) => {
            let kept = payload
                .gas_refund_entries
                .iter()
                .filter_map(|entry| Some(SDMGasEntry { index: index_of(entry.index)?, ..*entry }))
                .collect::<Vec<_>>();
            block.mode = Mode::Verify(self::payload(NUMBER, kept));
        }
        Mode::Produce(Some(refunds)) => {
            let by_index = refunds
                .by_index
                .iter()
                .filter_map(|(&index, &refund)| Some((index_of(index)?, refund)))
                .collect();
            block.mode = Mode::Produce(Some(Refunds { by_index, ..refunds.clone() }));
        }
        _ => {}
    }
    block.txs = committed
        .iter()
        .map(|&position| match (&block.mode, case.txs[position].inner()) {
            (Mode::Verify(payload), OpTxEnvelope::PostExec(_)) => {
                post_exec_tx(NUMBER, payload.gas_refund_entries.clone())
            }
            _ => case.txs[position].clone(),
        })
        .collect();
    block
}

/// After the reference rejects a transaction in the checks of its sender, the operator fee
/// parameters that a deposit writes reach the next transaction of a user in `op-evm2` only. The
/// block runs like the reference up to the deposit, and without the rejected transaction.
#[test]
fn fee_write_after_a_sender_rejection_is_the_only_difference() {
    let user = |from| Spec::User {
        ty: Ty::Eip1559,
        from,
        to: LOGGER,
        input: 0,
        gas_limit: 60_000,
        nonce_offset: 0,
        tip: TIP,
    };
    let specs = [user(POOR), Spec::FeeDeposit(1), user(SENDER)];
    let accounts = Accounts { empty: Vec::new(), with_storage: false, beneficiary: BENEFICIARY };
    let case =
        random_block(OpHardfork::Isthmus, 0, &accounts, &specs, &[], RefundMode::Disabled, &[]);

    assert!(compare(&case).is_err());
    let oracle = run_oracle(&case);
    assert_eq!(fee_write_after_a_sender_rejection(&specs, &oracle), Some(1));
    compare(&prefix(&case, 1)).unwrap();
    let committed = committed_block(&case, &oracle);
    assert_eq!(committed.txs, case.txs[1..]);
    compare(&committed).unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Random blocks of deposits and user transactions, valid or not, with or without a tip, some
    /// writing the operator fee parameters of the `L1Block` contract, on
    /// random forks and fork boundaries, on states with empty accounts at the RIPEMD-160
    /// precompile, the fee vaults, the beneficiary and another address, with a random
    /// beneficiary, some verifying or producing random refunds and some with declined
    /// transactions, run like the reference.
    ///
    /// A block where [`fee_write_after_a_sender_rejection`] finds a deposit runs like the
    /// reference before that deposit, and the block of the transactions that the reference
    /// committed runs like the reference.
    #[test]
    fn random_blocks_run_like_the_reference(
        fork in select(OpHardfork::VARIANTS.to_vec()),
        position in 0usize..4,
        accounts in accounts(),
        specs in proptest::collection::vec(spec(), 1..10),
        refunds in proptest::collection::vec((0usize..10, 1u64..=60_000), 0..4),
        refund_mode in select(vec![RefundMode::Disabled, RefundMode::Verify, RefundMode::Produce]),
        declined in proptest::collection::vec(0usize..10, 0..2),
    ) {
        let case =
            random_block(fork, position, &accounts, &specs, &refunds, refund_mode, &declined);
        if let Err(message) = compare(&case) {
            let oracle = run_oracle(&case);
            let Some(fee_write) = fee_write_after_a_sender_rejection(&specs, &oracle) else {
                return Err(TestCaseError::fail(message));
            };
            if let Err(message) = compare(&prefix(&case, fee_write)) {
                prop_assert!(false, "before the fee write at {fee_write}: {message}");
            }
            if let Err(message) = compare(&committed_block(&case, &oracle)) {
                prop_assert!(false, "the committed transactions: {message}");
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Account life cycles
// ---------------------------------------------------------------------------------------------

/// A type 1559 transaction that sends `value` to `to`.
fn transfer(from: Address, nonce: u64, to: Address, value: u64) -> Recovered<OpTxEnvelope> {
    let tx = TxEip1559 {
        chain_id: CHAIN_ID,
        nonce,
        gas_limit: 100_000,
        max_fee_per_gas: u128::from(2 * BASE_FEE + TIP),
        max_priority_fee_per_gas: u128::from(TIP),
        to: TxKind::Call(to),
        value: U256::from(value),
        ..Default::default()
    };
    let signed = tx.into_signed(Signature::test_signature());
    Recovered::new_unchecked(OpTxEnvelope::Eip1559(signed), from)
}

/// Init code that deploys the code of [`destruct_code`].
fn destructible_init_code() -> Bytes {
    let runtime = destruct_code();
    let len = runtime.len() as u8;
    let init = [0x60, len, 0x60, 12, 0x60, 0x00, 0x39, 0x60, len, 0x60, 0x00, 0xf3];
    [&init[..], &runtime[..]].concat().into()
}

/// A block that creates an account, destroys it, funds it again and destroys it again, does the
/// same to an existing contract, and touches empty accounts.
fn life_cycle_block(fork: OpHardfork) -> (String, BlockCase) {
    let created = SENDER.create(0);
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    case.txs = vec![
        user_tx(Ty::Eip1559, SENDER, 0, TxKind::Create, destructible_init_code(), 200_000),
        call(SENDER, 1, created),
        transfer(SENDER, 2, created, 5),
        call(SENDER, 3, created),
        call(SENDER, 4, DESTRUCTOR),
        transfer(SENDER, 5, DESTRUCTOR, 7),
        call(SENDER, 6, DESTRUCTOR),
        transfer(SENDER, 7, HEIR, 0),
        transfer(SENDER, 8, Address::repeat_byte(0x77), 0),
        deposit(TxKind::Call(Address::repeat_byte(0x78)), Bytes::new(), 100_000),
    ];
    (format!("{fork:?}"), case)
}

/// From Cancun's self-destruct rules on, accounts that a block creates, funds and calls to
/// self-destruct, and empty accounts that it touches, end in the same state with the same status
/// and reverts as in the reference.
#[test]
fn account_life_cycles_end_like_the_reference() {
    assert_all(OpHardfork::Ecotone.forks_from().map(life_cycle_block));
}

/// Before Cancun, accounts that a block creates, destroys, funds again and destroys again end
/// like in the reference.
#[test]
fn account_life_cycles_before_cancun_end_like_the_reference() {
    let forks = [OpHardfork::Bedrock, OpHardfork::Regolith, OpHardfork::Canyon];
    assert_all(forks.map(life_cycle_block));
}

fn with_auths(nonce: u64, authorization_list: Vec<SignedAuthorization>) -> Recovered<OpTxEnvelope> {
    let tx = TxEip7702 {
        chain_id: CHAIN_ID,
        nonce,
        gas_limit: 300_000,
        max_fee_per_gas: u128::from(2 * BASE_FEE + TIP),
        max_priority_fee_per_gas: u128::from(TIP),
        to: authority(),
        authorization_list,
        ..Default::default()
    };
    let signed = tx.into_signed(Signature::test_signature());
    Recovered::new_unchecked(OpTxEnvelope::Eip7702(signed), SENDER_2)
}

/// A block from Isthmus on, with `txs` and the [`authority`] holding `authority_code`.
fn authorization_block(
    fork: OpHardfork,
    name: &str,
    txs: Vec<Recovered<OpTxEnvelope>>,
    authority_code: Option<&[u8]>,
) -> (String, BlockCase) {
    let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
    case.state = base_state();
    if let Some(code) = authority_code {
        case.state.get_mut(&authority()).unwrap().code = Bytes::copy_from_slice(code);
    }
    case.txs = txs;
    (format!("{fork:?} {name}"), case)
}

/// From Isthmus, authorizations that name another chain, carry a stale nonce, repeat within a
/// transaction or come from an account with code run like the reference.
#[test]
fn authorizations_run_like_the_reference() {
    assert_all(OpHardfork::Isthmus.forks_from().flat_map(|fork| {
        [
            authorization_block(
                fork,
                "other chain, stale nonce and repeated authority",
                vec![
                    with_auths(0, vec![authorization(0, LOGGER, CHAIN_ID + 1)]),
                    with_auths(1, vec![authorization(5, LOGGER, CHAIN_ID)]),
                    with_auths(
                        2,
                        vec![
                            authorization(0, LOGGER, CHAIN_ID),
                            authorization(0, STORAGE, CHAIN_ID),
                        ],
                    ),
                ],
                None,
            ),
            authorization_block(
                fork,
                "authority with code",
                vec![with_auths(0, vec![authorization(0, LOGGER, CHAIN_ID)])],
                Some(STORE_CODE),
            ),
        ]
    }));
}

/// From Isthmus, an account that a block delegates, delegates again on any chain and whose
/// delegation it clears ends like in the reference.
#[test]
fn redelegated_authority_ends_like_the_reference() {
    assert_all(OpHardfork::Isthmus.forks_from().map(|fork| {
        authorization_block(
            fork,
            "delegate, re-delegate and clear",
            vec![
                with_auths(0, vec![authorization(0, LOGGER, CHAIN_ID)]),
                with_auths(1, vec![authorization(1, STORAGE, 0)]),
                with_auths(2, vec![authorization(2, Address::ZERO, CHAIN_ID)]),
                call(SENDER_2, 3, authority()),
            ],
            None,
        )
    }));
}

// ---------------------------------------------------------------------------------------------
// System calls
// ---------------------------------------------------------------------------------------------

/// Calls [`STORAGE`] with the word `0x42`.
fn call_storage_code() -> Bytes {
    let call = [0x60, 0x00, 0x60, 0x00, 0x60, 0x20, 0x60, 0x00, 0x60, 0x00, 0x73];
    [&[0x60, 0x42, 0x60, 0x00, 0x52][..], &call, STORAGE.as_slice(), &[0x5a, 0xf1, 0x00]]
        .concat()
        .into()
}

/// Codes at the EIP-4788 and EIP-2935 system contract addresses that do more than the
/// canonical contracts: revert, halt, self-destruct to [`HEIR`] or to the beneficiary, call
/// another contract and read the beneficiary's balance.
#[rstest]
#[case::reverts(Bytes::from_static(REVERT_CODE))]
#[case::halts(Bytes::from_static(&[0xfe]))]
#[case::self_destructs(destruct_code())]
#[case::self_destructs_to_the_beneficiary(Bytes::from_static(&[0x41, 0xff]))]
#[case::calls_a_contract(call_storage_code())]
#[case::reads_the_beneficiary(Bytes::from_static(&[0x41, 0x31, 0x50, 0x00]))]
fn system_calls_of_unusual_contracts_run_like_the_reference(#[case] code: Bytes) {
    assert_all([OpHardfork::Ecotone, OpHardfork::Isthmus, OpHardfork::Jovian].map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        for address in [BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS] {
            let account = case.state.get_mut(&address).unwrap();
            account.code = code.clone();
            account.balance = U256::from(1_000);
        }
        case.txs = vec![store_deposit(1), call(SENDER, 0, LOGGER)];
        (format!("{fork:?}"), case)
    }));
}

/// Known intended: the reference adds no balance increments at the end of a block of any fork,
/// so the new executor, which has none, ends every block the same way.
#[test]
fn no_balance_increments_end_a_block() {
    for &fork in OpHardfork::VARIANTS {
        let chain = hardforks(fork, &[]);
        for number in [0, 1, NUMBER] {
            let header =
                alloy_consensus::Header { number, timestamp: TIMESTAMP, ..Default::default() };
            let env = alloy_op_evm::evm_env_for_op_block(&header, &chain, CHAIN_ID);
            let increments = alloy_evm::block::state_changes::post_block_balance_increments::<
                alloy_consensus::Header,
            >(&chain, &env.block_env, &[], None);
            assert!(increments.is_empty(), "{fork:?} block {number}: {increments:?}");
        }
    }
}

/// A commit condition sees the receipt gas and the balances after the settlement of the
/// transaction's refund like in the reference, and declining the transaction leaves the block as
/// if it never ran.
#[rstest]
fn commit_condition_sees_the_settled_transaction(
    #[values(OpHardfork::Canyon, OpHardfork::Isthmus, OpHardfork::Jovian, OpHardfork::Lagoon)]
    fork: OpHardfork,
) {
    let refunds = [(1, 5_000)];
    let mut case = sdm_block(fork, &refunds);
    case.txs = vec![
        store_deposit(1),
        call(SENDER, 0, LOGGER),
        call(SENDER, 0, LOGGER),
        post_exec_tx(NUMBER, entries(&refunds)),
    ];
    case.declined.insert(1);
    let run = assert_block_parity(&case);
    assert!(matches!(run.txs[1], TxRun::Declined(_)));
    assert!(run.executed(2).adjustment.is_some());
}

/// A deposit in the middle of a block that changes the operator fee and DA footprint scalars of
/// the `L1Block` contract affects the fees and DA footprints of the later transactions like in
/// the reference.
#[test]
fn mid_block_l1_block_change_applies_like_the_reference() {
    let scalars = (U256::from(1_200) << 96) | (U256::from(9_000) << 64) | U256::from(5_000);
    assert_all([OpHardfork::Isthmus, OpHardfork::Jovian, OpHardfork::Karst].map(|fork| {
        let mut case = BlockCase::new(hardforks(fork, &[]), NUMBER, TIMESTAMP);
        case.state = base_state();
        case.state.get_mut(&L1_BLOCK_CONTRACT).unwrap().code = Bytes::from_static(SET_SLOT_8_CODE);
        case.txs = vec![
            store_deposit(1),
            call(SENDER, 0, LOGGER),
            deposit(TxKind::Call(L1_BLOCK_CONTRACT), B256::from(scalars).into(), 100_000),
            user_tx(Ty::Eip1559, SENDER, 1, TxKind::Call(STORAGE), word(9), 100_000),
            call(SENDER, 2, LOGGER),
        ];
        (format!("{fork:?}"), case)
    }));
}

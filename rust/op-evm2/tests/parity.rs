//! Property-based parity: random transactions of every type over random pre-states and every
//! fork must end the same on `op-revm` and on `op-evm2`.
mod common;

use alloy_consensus::{Transaction as _, TxEip1559, TxEip2930, TxEip7702, TxLegacy};
use alloy_eips::{
    eip2930::{AccessList, AccessListItem},
    eip7702::Authorization,
};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, address};
use common::{
    Account, Block, Checks, Invalid, Outcome, Scenario, State, Status, diff, run_evm2, run_revm,
};
use evm2::ethereum::LazyTxEip7702;
use op_alloy_consensus::TxDeposit;
use op_evm2::{
    OpSpecId, OpTx, OpTypedTx,
    constants::{BASE_FEE_RECIPIENT, L1_BLOCK_CONTRACT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT},
};
use proptest::{collection::vec, prelude::*, sample::select};

const CHAIN_ID: u64 = 10;

const EOA_1: Address = address!("0x00000000000000000000000000000000000000a1");
const EOA_2: Address = address!("0x00000000000000000000000000000000000000a2");
const ABSENT: Address = address!("0x00000000000000000000000000000000000000e1");
const SOMETIMES_EMPTY: Address = address!("0x00000000000000000000000000000000000000e2");
const RIPEMD160: Address = address!("0x0000000000000000000000000000000000000003");
const CONTRACTS: [Address; 4] = [
    address!("0x00000000000000000000000000000000000000c1"),
    address!("0x00000000000000000000000000000000000000c2"),
    address!("0x00000000000000000000000000000000000000c3"),
    address!("0x00000000000000000000000000000000000000c4"),
];

/// The addresses that transactions, access lists, authorizations and contract code refer to.
fn pool() -> Vec<Address> {
    let mut pool = vec![
        EOA_1,
        EOA_2,
        ABSENT,
        SOMETIMES_EMPTY,
        L1_BLOCK_CONTRACT,
        L1_FEE_RECIPIENT,
        BASE_FEE_RECIPIENT,
        OPERATOR_FEE_RECIPIENT,
    ];
    pool.extend(CONTRACTS);
    pool.extend((1..=0x11u64).map(precompile));
    pool.push(precompile(0x100));
    pool
}

fn precompile(number: u64) -> Address {
    Address::from_word(B256::from(U256::from(number)))
}

fn pool_address() -> impl Strategy<Value = Address> {
    select(pool())
}

/// An address at which the state sometimes holds an empty account (EIP-161), which a touch
/// deletes: a precompile, most often RIPEMD-160, whose touch outlasts a revert, an address
/// without one, or a fee vault, which a transaction touches also when it pays no fee.
fn sometimes_empty() -> impl Strategy<Value = Address> {
    prop_oneof![
        3 => Just(RIPEMD160),
        2 => Just(SOMETIMES_EMPTY),
        2 => (1..=0x11u64).prop_map(precompile),
        2 => select(vec![L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT]),
    ]
}

/// Returns the word on top of the stack.
const RETURN_TOP: &[u8] = &[0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3];

fn push_address(code: &mut Vec<u8>, address: Address) {
    code.push(0x73);
    code.extend_from_slice(address.as_slice());
}

/// Contract code that exercises what the transaction level decides: the environment, warm
/// accounts, refunds, logs, value transfers, creation and the ways to fail.
fn program() -> impl Strategy<Value = Vec<u8>> {
    let probes = select(vec![
        0x32u8, // ORIGIN
        0x3a,   // GASPRICE
        0x34,   // CALLVALUE
        0x47,   // SELFBALANCE
        0x48,   // BASEFEE
        0x46,   // CHAINID
        0x5a,   // GAS
        0x41,   // COINBASE
        0x43,   // NUMBER
        0x42,   // TIMESTAMP
        0x44,   // PREVRANDAO
        0x45,   // GASLIMIT
        0x4a,   // BLOBBASEFEE
        0x5f,   // PUSH0
        0x36,   // CALLDATASIZE
    ])
    .prop_map(|op| [&[op], RETURN_TOP].concat());
    // The gas left after a first access tells whether the account was warm.
    let account_probe = (pool_address(), select(vec![0x31u8, 0x3b, 0x3f])).prop_map(|(a, op)| {
        let mut code = Vec::new();
        push_address(&mut code, a);
        code.extend_from_slice(&[op, 0x50, 0x5a]);
        code.extend_from_slice(RETURN_TOP);
        code
    });
    let storage_probe = (0u8..4).prop_map(|slot| {
        let mut code = vec![0x60, slot, 0x54, 0x50, 0x5a];
        code.extend_from_slice(RETURN_TOP);
        code
    });
    let fixed = select(vec![
        vec![0x00],                                                       // STOP
        vec![0xfe],                                                       // INVALID
        vec![0x60, 0x00, 0x60, 0x00, 0xfd],                               // REVERT
        vec![0x60, 0xaa, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xfd], // REVERT with data
        vec![0x5b, 0x60, 0x00, 0x56],                                     // loop until out of gas
        vec![0x50],                                                       // stack underflow
        // Set slot 0, clear slots 1 and 2: the clears are refunded.
        vec![
            0x60, 0x01, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x01, 0x55, 0x60, 0x00, 0x60, 0x02,
            0x55,
        ],
        // LOG1 of one word.
        vec![0x60, 0x42, 0x60, 0x00, 0x52, 0x60, 0x07, 0x60, 0x20, 0x60, 0x00, 0xa1],
        // TSTORE, TLOAD.
        vec![
            0x60, 0x05, 0x60, 0x01, 0x5d, 0x60, 0x01, 0x5c, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60,
            0x00, 0xf3,
        ],
        // CLZ of 1.
        vec![0x60, 0x01, 0x1e, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3],
        // CREATE of a contract whose code is one STOP byte, with the call value.
        vec![0x60, 0x00, 0x60, 0x00, 0x34, 0xf0, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3],
        // CREATE2 with the calldata as init code, salt zero and the call value, twice: the
        // second creation collides with the first unless the first failed. Returns the second
        // address.
        vec![
            0x36, 0x60, 0x00, 0x60, 0x00, 0x37, 0x60, 0x00, 0x36, 0x60, 0x00, 0x34, 0xf5, 0x50,
            0x60, 0x00, 0x36, 0x60, 0x00, 0x34, 0xf5, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00,
            0xf3,
        ],
        // Return the calldata.
        vec![0x36, 0x60, 0x00, 0x60, 0x00, 0x37, 0x36, 0x60, 0x00, 0xf3],
    ]);
    // CALL / DELEGATECALL / STATICCALL into the pool with the calldata, returning the flag.
    let call = (pool_address(), select(vec![0xf1u8, 0xf4, 0xfa]), any::<bool>()).prop_map(
        |(target, op, with_value)| {
            // Copy the calldata to memory.
            let mut code = vec![0x36, 0x60, 0x00, 0x60, 0x00, 0x37];
            // retSize, retOffset, argsSize, argsOffset
            code.extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0x36, 0x60, 0x00]);
            if op == 0xf1 {
                code.extend_from_slice(if with_value { &[0x34] } else { &[0x60, 0x00] });
            }
            push_address(&mut code, target);
            code.extend_from_slice(&[0x5a, op]);
            code.extend_from_slice(RETURN_TOP);
            code
        },
    );
    // CALL of an address that may hold an empty account, with the call value or none, and then
    // STOP, INVALID or REVERT: the last two revert the touch of the account.
    let ends = select(vec![vec![0x00], vec![0xfe], vec![0x60, 0x00, 0x60, 0x00, 0xfd]]);
    let touch = (sometimes_empty(), any::<bool>(), ends).prop_map(|(target, with_value, end)| {
        // retSize, retOffset, argsSize, argsOffset
        let mut code = vec![0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00];
        code.extend_from_slice(if with_value { &[0x34] } else { &[0x60, 0x00] });
        push_address(&mut code, target);
        code.extend_from_slice(&[0x5a, 0xf1, 0x50]);
        code.extend_from_slice(&end);
        code
    });
    let selfdestruct = pool_address().prop_map(|beneficiary| {
        let mut code = Vec::new();
        push_address(&mut code, beneficiary);
        code.push(0xff);
        code
    });
    let random = vec(any::<u8>(), 1..40);
    prop_oneof![
        3 => probes,
        3 => account_probe,
        1 => storage_probe,
        4 => fixed,
        4 => call,
        2 => touch,
        1 => selfdestruct,
        2 => random,
    ]
}

fn balance() -> impl Strategy<Value = U256> {
    prop_oneof![
        1 => Just(U256::ZERO),
        1 => (0u64..10_000_000).prop_map(U256::from),
        2 => (0u128..10u128.pow(20)).prop_map(U256::from),
        16 => Just(U256::from(10u128.pow(30))),
        // Around the widths that fee arithmetic may be done in, up to the largest balance.
        3 => (select(vec![64usize, 128, 192, 192, 255]), -2i8..3).prop_map(|(bits, offset)| {
            let power = U256::from(1) << bits;
            if offset < 0 { power - U256::from(-offset) } else { power + U256::from(offset) }
        }),
    ]
}

fn nonce() -> impl Strategy<Value = u64> {
    prop_oneof![
        6 => 0u64..4,
        // The largest nonce an account can reach (EIP-2681).
        1 => Just(u64::MAX - 1),
    ]
}

fn storage() -> impl Strategy<Value = std::collections::BTreeMap<U256, U256>> {
    vec((0u8..4, 0u8..3), 0..4).prop_map(|slots| {
        slots.into_iter().map(|(slot, value)| (U256::from(slot), U256::from(value))).collect()
    })
}

fn eoa() -> impl Strategy<Value = Account> {
    let code = prop_oneof![
        30 => Just(Vec::new()),
        1 => program(),
        // An EIP-7702 delegation.
        4 => pool_address().prop_map(|a| [&[0xef, 0x01, 0x00][..], a.as_slice()].concat()),
    ];
    (balance(), nonce(), code).prop_map(|(balance, nonce, code)| Account {
        balance,
        nonce,
        code: code.into(),
        ..Default::default()
    })
}

fn contract() -> impl Strategy<Value = Account> {
    (balance(), 0u64..3, program(), storage()).prop_map(|(balance, nonce, code, storage)| Account {
        balance,
        nonce,
        code: code.into(),
        storage,
    })
}

/// The `L1Block` contract with fee parameters that a funded sender can usually pay.
fn l1_block() -> impl Strategy<Value = Account> {
    fn word(bits: u32) -> impl Strategy<Value = U256> {
        prop_oneof![
            2 => Just(U256::ZERO),
            12 => any::<u64>().prop_map(move |value| U256::from(value >> (64 - bits))),
            1 => any::<[u8; 32]>().prop_map(U256::from_be_bytes),
        ]
    }
    // The scalars of the Ecotone and Isthmus slots are packed into the low 16 bytes.
    let packed = || {
        prop_oneof![
            2 => Just(U256::ZERO),
            12 => (any::<u16>(), any::<u32>(), any::<u32>(), 0u64..1 << 40).prop_map(|(a, b, c, d)| {
                (U256::from(a) << 104) | (U256::from(b) << 96) | (U256::from(c) << 64) | U256::from(d)
            }),
            1 => any::<[u8; 32]>().prop_map(U256::from_be_bytes),
        ]
    };
    let slots = (word(36), packed(), word(20), word(24), word(36), packed());
    (slots, prop_oneof![3 => Just(Vec::new()), 1 => program()]).prop_map(
        |((base_fee, scalars, overhead, scalar, blob_base_fee, operator_fee), code)| Account {
            // Not an empty account, which a touch would delete.
            nonce: 1,
            code: code.into(),
            storage: [
                (1, base_fee),
                (3, scalars),
                (5, overhead),
                (6, scalar),
                (7, blob_base_fee),
                (8, operator_fee),
            ]
            .into_iter()
            .map(|(slot, value)| (U256::from(slot), value))
            .collect(),
            ..Default::default()
        },
    )
}

fn state() -> impl Strategy<Value = State> {
    let vault = prop_oneof![3 => Just(None), 1 => balance().prop_map(Some)];
    let empties = vec((sometimes_empty(), storage()), 0..3);
    (eoa(), eoa(), vec(contract(), 4), l1_block(), vec(vault, 3), empties).prop_map(
        |(eoa_1, eoa_2, contracts, l1_block, vaults, empties)| {
            let mut state = State::new();
            state.insert(EOA_1, eoa_1);
            state.insert(EOA_2, eoa_2);
            state.extend(CONTRACTS.into_iter().zip(contracts));
            state.insert(L1_BLOCK_CONTRACT, l1_block);
            let recipients = [L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT];
            for (recipient, balance) in recipients.into_iter().zip(vaults) {
                if let Some(balance) = balance {
                    state.insert(recipient, Account::with_balance(balance));
                }
            }
            for (address, storage) in empties {
                state.insert(address, Account { storage, ..Default::default() });
            }
            state
        },
    )
}

fn block() -> impl Strategy<Value = Block> {
    let basefee = prop_oneof![
        8 => Just(0u64),
        12 => 1u64..1000,
        4 => Just(1_000_000_000u64),
        1 => Just(u64::MAX),
    ];
    let gas_limit = prop_oneof![20 => Just(30_000_000u64), 1 => 0u64..200_000];
    let beneficiary = prop_oneof![3 => pool_address(), 1 => sometimes_empty()];
    (basefee, gas_limit, beneficiary, any::<[u8; 32]>()).prop_map(
        |(basefee, gas_limit, beneficiary, prevrandao)| Block {
            basefee,
            gas_limit,
            beneficiary,
            prevrandao: prevrandao.into(),
            ..Default::default()
        },
    )
}

fn checks() -> impl Strategy<Value = Checks> {
    let relaxed = (0u8..3, any::<[bool; 5]>()).prop_map(|(funds, [a, b, c, d, e])| Checks {
        balance: funds == 0,
        fee_charge: funds != 2,
        balance_top_up: e,
        nonce: a,
        base_fee: b,
        block_gas_limit: c,
        eip3607: d,
    });
    prop_oneof![3 => Just(Checks::default()), 1 => relaxed]
}

#[derive(Clone, Copy, Debug)]
enum TxType {
    Legacy,
    Eip2930,
    Eip1559,
    Eip7702,
    Deposit,
    SystemDeposit,
}

/// The parts of a transaction that do not depend on the state.
#[derive(Clone, Debug)]
struct TxParams {
    ty: TxType,
    caller: Address,
    to: TxKind,
    gas_limit: u64,
    /// Added to the sender's nonce.
    nonce_offset: i8,
    chain_id: Option<u64>,
    /// Added to the base fee, for the gas price or the fee cap.
    fee_above_basefee: i64,
    /// Replaces the gas price or the fee cap.
    large_fee: Option<LargeFee>,
    sender_funds: SenderFunds,
    priority_fee: u128,
    priority_fee_above_cap: bool,
    value: U256,
    mint: U256,
    input: Vec<u8>,
    access_list: Vec<(Address, Vec<u8>)>,
    authorizations: Vec<AuthParams>,
}

/// A gas price or fee cap near the largest one that the transaction can pay.
#[derive(Clone, Copy, Debug)]
enum LargeFee {
    /// The largest fee whose product with the gas limit fits in 128 bits, plus this.
    AroundPayable(i8),
    Fixed(u128),
}

/// What the sender holds.
#[derive(Clone, Copy, Debug)]
enum SenderFunds {
    AsGenerated,
    /// The gas limit times the fee cap, plus the value, plus this.
    AroundPayment(i128),
    /// The largest balance that keeps the ether supply within 256 bits, minus this.
    BelowMax(u64),
}

#[derive(Clone, Debug)]
struct AuthParams {
    authority: Option<Address>,
    chain_id: u64,
    delegate: Address,
    nonce_offset: i8,
}

fn tx_params() -> impl Strategy<Value = TxParams> {
    let ty = prop_oneof![
        2 => Just(TxType::Legacy),
        1 => Just(TxType::Eip2930),
        3 => Just(TxType::Eip1559),
        2 => Just(TxType::Eip7702),
        3 => Just(TxType::Deposit),
        1 => Just(TxType::SystemDeposit),
    ];
    let caller = prop_oneof![12 => Just(EOA_1), 1 => pool_address()];
    let to = prop_oneof![
        5 => select(CONTRACTS.to_vec()).prop_map(TxKind::Call),
        3 => pool_address().prop_map(TxKind::Call),
        1 => sometimes_empty().prop_map(TxKind::Call),
        1 => Just(TxKind::Create),
    ];
    let gas_limit = prop_oneof![
        10 => 21_000u64..300_000,
        2 => 0u64..70_000,
        // Little above the intrinsic gas: a precompile that is called runs out of gas.
        1 => 21_000u64..22_000,
        6 => Just(1_000_000u64),
        // Above the EIP-7825 transaction gas limit cap.
        1 => Just(20_000_000u64),
        1 => Just(40_000_000u64),
    ];
    let nonce_offset = prop_oneof![30 => Just(0i8), 1 => Just(1i8), 1 => Just(-1i8)];
    let chain_id = prop_oneof![30 => Just(Some(CHAIN_ID)), 2 => Just(None), 1 => Just(Some(1))];
    let fee_above_basefee = prop_oneof![30 => 0i64..100, 1 => -10i64..0];
    let large_fee = prop_oneof![
        8 => Just(None),
        2 => (-2i8..3).prop_map(|offset| Some(LargeFee::AroundPayable(offset))),
        1 => select(vec![1 << 64, 1 << 100, 1 << 127, u128::MAX - 1, u128::MAX])
            .prop_map(|fee| Some(LargeFee::Fixed(fee))),
    ];
    let sender_funds = prop_oneof![
        4 => Just(SenderFunds::AsGenerated),
        1 => (-2i128..3).prop_map(SenderFunds::AroundPayment),
        // Enough for the L1 data fee and the operator fee on top.
        2 => select(vec![10i128.pow(30), i128::MAX]).prop_map(SenderFunds::AroundPayment),
        1 => (0u64..3).prop_map(SenderFunds::BelowMax),
    ];
    // Capped at the fee cap, unless `priority_fee_above_cap`.
    let priority_fee = prop_oneof![8 => 0u128..50, 1 => Just(u128::MAX)];
    let priority_fee_above_cap = prop_oneof![30 => Just(false), 1 => Just(true)];
    let large = || select(vec![U256::from(1) << 128, U256::from(1) << 255, U256::MAX]);
    let value = prop_oneof![
        24 => Just(U256::ZERO),
        12 => (1u64..1000).prop_map(U256::from),
        2 => Just(U256::from(10u128.pow(31))),
        1 => large(),
    ];
    let mint = prop_oneof![
        6 => Just(U256::ZERO),
        6 => (1u64..100_000).prop_map(U256::from),
        2 => Just(U256::from(10u128.pow(32))),
        1 => large(),
    ];
    let input = prop_oneof![
        2 => Just(Vec::new()),
        3 => vec(any::<u8>(), 1..200),
        2 => vec(prop_oneof![3 => Just(0u8), 1 => any::<u8>()], 1..400),
        1 => program(),
        // Around the init code size limit of EIP-3860. As init code this stops at once.
        1 => select(vec![49_152usize, 49_153, 60_000]).prop_map(|len| vec![0; len]),
    ];
    let access_list = vec((pool_address(), vec(0u8..4, 0..3)), 0..3);
    let authorization = (
        prop_oneof![1 => Just(None), 8 => pool_address().prop_map(Some)],
        select(vec![0, CHAIN_ID, 1]),
        prop_oneof![1 => Just(Address::ZERO), 6 => pool_address()],
        prop_oneof![6 => Just(0i8), 1 => Just(1i8)],
    )
        .prop_map(|(authority, chain_id, delegate, nonce_offset)| AuthParams {
            authority,
            chain_id,
            delegate,
            nonce_offset,
        });
    let authorizations = prop_oneof![1 => Just(Vec::new()), 20 => vec(authorization, 1..4)];
    (
        (ty, caller, to, gas_limit, nonce_offset, chain_id),
        (fee_above_basefee, priority_fee, priority_fee_above_cap, value, mint),
        (input, access_list, authorizations),
        (large_fee, sender_funds),
    )
        .prop_map(
            |(
                (ty, caller, to, gas_limit, nonce_offset, chain_id),
                (fee_above_basefee, priority_fee, priority_fee_above_cap, value, mint),
                (input, access_list, authorizations),
                (large_fee, sender_funds),
            )| TxParams {
                ty,
                caller,
                to,
                gas_limit,
                nonce_offset,
                chain_id,
                fee_above_basefee,
                large_fee,
                sender_funds,
                priority_fee,
                priority_fee_above_cap,
                value,
                mint,
                input,
                access_list,
                authorizations,
            },
        )
}

/// The EIP-2718 encoding that the L1 data fee and the operator fee are computed from. Only its
/// bytes matter, so they are random: the type byte decides the fee exemptions.
fn encoded() -> impl Strategy<Value = Bytes> {
    let ty = prop_oneof![
        4 => select(vec![0x00u8, 0x01, 0x02, 0x04, 0xf8]),
        1 => select(vec![0x7eu8, 0x7d]),
        1 => any::<u8>(),
    ];
    let body = prop_oneof![
        3 => vec(any::<u8>(), 0..300),
        1 => vec(prop_oneof![4 => Just(0u8), 1 => any::<u8>()], 0..2000),
    ];
    prop_oneof![
        1 => Just(Bytes::new()),
        8 => (ty, body).prop_map(|(ty, body)| [&[ty][..], &body].concat().into()),
    ]
}

fn nonce_of(state: &State, address: Address, offset: i8) -> u64 {
    state.get(&address).map_or(0, |account| account.nonce).wrapping_add_signed(offset.into())
}

fn build_tx(params: TxParams, state: &State, basefee: u64) -> OpTypedTx {
    let TxParams { caller, to, gas_limit, value, .. } = params;
    let nonce = nonce_of(state, caller, params.nonce_offset);
    let fee = match params.large_fee {
        None => u128::from(basefee).saturating_add_signed(params.fee_above_basefee.into()),
        Some(LargeFee::AroundPayable(offset)) => {
            (u128::MAX / u128::from(gas_limit.max(1))).saturating_add_signed(offset.into())
        }
        Some(LargeFee::Fixed(fee)) => fee,
    };
    let priority_fee = if params.priority_fee_above_cap {
        fee.saturating_add(1)
    } else {
        params.priority_fee.min(fee)
    };
    let chain_id = params.chain_id.unwrap_or(CHAIN_ID);
    let input = Bytes::from(params.input);
    let access_list = AccessList(
        params
            .access_list
            .into_iter()
            .map(|(address, keys)| AccessListItem {
                address,
                storage_keys: keys.into_iter().map(|key| U256::from(key).into()).collect(),
            })
            .collect(),
    );
    let deposit = |is_system_transaction| {
        OpTypedTx::Deposit(TxDeposit {
            source_hash: B256::repeat_byte(0x5c),
            from: caller,
            to,
            mint: params.mint,
            value,
            gas_limit,
            is_system_transaction,
            input: input.clone(),
        })
    };
    match params.ty {
        TxType::Legacy => OpTypedTx::Legacy(TxLegacy {
            chain_id: params.chain_id,
            nonce,
            gas_price: fee,
            gas_limit,
            to,
            value,
            input,
        }),
        TxType::Eip2930 => OpTypedTx::Eip2930(TxEip2930 {
            chain_id,
            nonce,
            gas_price: fee,
            gas_limit,
            to,
            value,
            access_list,
            input,
        }),
        TxType::Eip1559 => OpTypedTx::Eip1559(TxEip1559 {
            chain_id,
            nonce,
            gas_limit,
            max_fee_per_gas: fee,
            max_priority_fee_per_gas: priority_fee,
            to,
            value,
            access_list,
            input,
        }),
        TxType::Eip7702 => {
            let (authorization_list, authorities) = params
                .authorizations
                .into_iter()
                .map(|auth| {
                    let nonce = auth
                        .authority
                        .map_or(0, |authority| nonce_of(state, authority, auth.nonce_offset));
                    let authorization = Authorization {
                        chain_id: U256::from(auth.chain_id),
                        address: auth.delegate,
                        nonce,
                    };
                    // The engines take the authority as given: the signature is never checked.
                    let signature = Signature::new(U256::from(1), U256::from(1), false);
                    (authorization.into_signed(signature), auth.authority)
                })
                .unzip();
            let tx = TxEip7702 {
                chain_id,
                nonce,
                gas_limit,
                max_fee_per_gas: fee,
                max_priority_fee_per_gas: priority_fee,
                to: to.to().copied().unwrap_or(CONTRACTS[0]),
                value,
                access_list,
                authorization_list,
                input,
            };
            OpTypedTx::Eip7702(LazyTxEip7702::from_cached_recovered_authorizations(tx, authorities))
        }
        TxType::Deposit => deposit(false),
        TxType::SystemDeposit => deposit(true),
    }
}

fn scenario() -> impl Strategy<Value = Scenario> {
    // The forks from Isthmus have the most rules, and all transaction types.
    let spec = prop_oneof![1 => select(OpSpecId::ALL[..7].to_vec()), 1 => select(OpSpecId::ALL[7..].to_vec())];
    (spec, state(), block(), tx_params(), encoded(), checks()).prop_map(
        |(spec, mut state, block, params, encoded, checks)| {
            // Code that starts with 0xEF cannot be deployed (EIP-3541), except for an EIP-7702
            // delegation from Isthmus. `op-revm` reads a delegation in any fork.
            for account in state.values_mut() {
                let is_delegation =
                    account.code.len() == 23 && account.code.starts_with(&[0xef, 1, 0]);
                if account.code.first() == Some(&0xef) &&
                    !(is_delegation && spec.is_enabled_in(OpSpecId::ISTHMUS))
                {
                    account.code = Bytes::new();
                }
            }
            let (caller, sender_funds) = (params.caller, params.sender_funds);
            let mut tx = build_tx(params, &state, block.basefee);
            let value = OpTx::unencoded(tx.clone()).value();
            // Bound the ether supply, with what the transaction adds, to 256 bits.
            let top_up = top_up(&checks, value);
            if let OpTypedTx::Deposit(deposit) = &mut tx {
                deposit.mint = deposit.mint.min(U256::MAX - top_up);
            }
            let mut headroom = U256::MAX - (mint(&tx) + top_up);
            let sender = state.remove(&caller);
            for account in state.values_mut() {
                account.balance = account.balance.min(headroom);
                headroom -= account.balance;
            }
            let payment = max_gas_fee(&tx).saturating_add(value);
            let funds = match sender_funds {
                SenderFunds::AsGenerated => sender.as_ref().map(|sender| sender.balance),
                SenderFunds::AroundPayment(offset) if offset < 0 => {
                    Some(payment.saturating_sub(U256::from(offset.unsigned_abs())))
                }
                SenderFunds::AroundPayment(offset) => {
                    Some(payment.saturating_add(U256::from(offset.unsigned_abs())))
                }
                SenderFunds::BelowMax(below) => Some(headroom.saturating_sub(U256::from(below))),
            };
            if let Some(funds) = funds {
                let sender = Account { balance: funds.min(headroom), ..sender.unwrap_or_default() };
                state.insert(caller, sender);
            }
            Scenario { spec, chain_id: CHAIN_ID, block, state, caller, tx, encoded, checks }
        },
    )
}

/// The gas limit of `tx` times its gas price or fee cap.
fn max_gas_fee(tx: &OpTypedTx) -> U256 {
    let tx = OpTx::unencoded(tx.clone());
    U256::from(tx.gas_limit()) * U256::from(tx.max_fee_per_gas())
}

/// Whether the gas fee `gas_fee` of a transaction with `value` is a payment that `op-revm`
/// cannot compute: the fee does not fit in 128 bits, or the fee and the value in 256 bits.
fn payment_overflows(gas_fee: U256, value: U256) -> bool {
    gas_fee > U256::from(u128::MAX) || gas_fee.checked_add(value).is_none()
}

/// The mint of `tx`, if it is a deposit.
const fn mint(tx: &OpTypedTx) -> U256 {
    match tx {
        OpTypedTx::Deposit(tx) => tx.mint,
        _ => U256::ZERO,
    }
}

/// The most that a top-up of the sender to the value `value` adds: without the balance check
/// the sender of a transaction is topped up to its value.
const fn top_up(checks: &Checks, value: U256) -> U256 {
    if checks.balance { U256::ZERO } else { value }
}

/// The wei in the state of `scenario` with what its transaction adds besides fees, or `None` if
/// that does not fit in 256 bits.
fn supply(scenario: &Scenario) -> Option<U256> {
    let tx = OpTx::unencoded(scenario.tx.clone());
    let added = mint(&scenario.tx).checked_add(top_up(&scenario.checks, tx.value()))?;
    scenario.state.values().try_fold(added, |supply, account| supply.checked_add(account.balance))
}

/// Whether `op-revm` is known to panic on `scenario`: without the balance check it panics on a
/// payment at the gas price that it cannot compute, where `op-evm2` rejects the transaction with
/// [`Invalid::PaymentOverflow`].
fn is_known_difference(scenario: &Scenario) -> bool {
    // A credit that takes a balance above 256 bits ends differently: `evm2` caps the balance of
    // the recipient of a transfer, and `op-revm` halts the call. The generator keeps the supply
    // within 256 bits, so that no transfer can.
    assert!(supply(scenario).is_some(), "the ether supply exceeds 256 bits: {scenario:#?}");
    if matches!(scenario.tx, OpTypedTx::Deposit(_)) {
        return false;
    }
    let tx = OpTx::unencoded(scenario.tx.clone());
    let gas_price = tx.effective_gas_price(Some(scenario.block.basefee));
    let gas_fee = U256::from(tx.gas_limit()) * U256::from(gas_price);
    scenario.checks.fee_charge && !scenario.checks.balance && payment_overflows(gas_fee, tx.value())
}

/// Whether the engines are known to differ on the nonce of the sender of `scenario`: a simulated
/// contract creation whose sender cannot fund the value fails in both engines, but `evm2` has
/// bumped the sender's nonce by then, and `revm` bumps it only in the creation frame.
fn is_known_nonce_difference(scenario: &Scenario) -> bool {
    let tx = OpTx::unencoded(scenario.tx.clone());
    let balance = scenario.state.get(&scenario.caller).map_or(U256::ZERO, |a| a.balance);
    !matches!(scenario.tx, OpTypedTx::Deposit(_)) &&
        !scenario.checks.fee_charge &&
        tx.is_create() &&
        balance < tx.value()
}

/// The nonce of `address` after the transaction of `outcome`, if the transaction executed and
/// did not succeed.
fn nonce_after_failure(outcome: &Outcome, address: Address) -> Option<u64> {
    let Outcome::Executed(executed) = outcome else { return None };
    (executed.status != Status::Success)
        .then(|| executed.state.get(&address).map_or(0, |account| account.nonce))
}

/// Forgets the nonce of `address` in the state after the transaction of `outcome`, and the
/// account if the nonce is all that it holds.
fn forget_nonce(outcome: &mut Outcome, address: Address) {
    let Outcome::Executed(executed) = outcome else { return };
    if let Some(account) = executed.state.get_mut(&address) {
        account.nonce = 0;
        if account.is_empty() && account.storage.is_empty() {
            executed.state.remove(&address);
        }
    }
}

/// Runs `scenario` on both engines and returns how their ends differ, if they do, other than in
/// the known differences: where `op-revm` panics, `op-evm2` must reject the transaction with
/// [`Invalid::PaymentOverflow`], and the nonce of the sender of a failed creation may be one
/// above the reference's in `op-evm2`.
fn engines_differ(scenario: &Scenario) -> Option<String> {
    let mut evm2 = run_evm2(scenario);
    let mut revm = if is_known_difference(scenario) {
        let revm = std::panic::catch_unwind(|| run_revm(scenario));
        let Ok(revm) = revm else {
            return (evm2 != Outcome::Invalid(Invalid::PaymentOverflow))
                .then(|| format!("op-revm panics and op-evm2 ends as {evm2:?}"));
        };
        revm
    } else {
        run_revm(scenario)
    };
    if is_known_nonce_difference(scenario) {
        let (evm2_nonce, revm_nonce) = (
            nonce_after_failure(&evm2, scenario.caller),
            nonce_after_failure(&revm, scenario.caller),
        );
        if evm2_nonce.zip(revm_nonce).is_some_and(|(evm2, revm)| evm2 == revm + 1) {
            forget_nonce(&mut revm, scenario.caller);
            forget_nonce(&mut evm2, scenario.caller);
        }
    }
    match (&evm2, &revm) {
        // Both reject: which of several failed checks is reported is not consensus.
        (Outcome::Invalid(_), Outcome::Invalid(_)) => None,
        _ => (evm2 != revm).then(|| diff(&evm2, &revm)),
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 4096,
        max_shrink_iters: 20_000,
        failure_persistence: None,
        ..Default::default()
    })]

    #[test]
    fn transactions_end_the_same(scenario in scenario()) {
        let difference = engines_differ(&scenario);
        prop_assert!(difference.is_none(), "engines differ:\n{}", difference.unwrap_or_default());
    }
}

/// The generator reaches every way a transaction of each type can end, so that the property
/// above compares more than rejections.
#[test]
fn generated_transactions_end_in_every_way() {
    use proptest::{strategy::ValueTree, test_runner::TestRunner};
    use std::collections::BTreeSet;

    const SAMPLES: usize = 12_000;
    let mut runner = TestRunner::deterministic();
    let mut reached = BTreeSet::new();
    let mut known_differences = 0;
    for _ in 0..SAMPLES {
        let scenario = scenario().new_tree(&mut runner).unwrap().current();
        let ty = match &scenario.tx {
            OpTypedTx::Legacy(_) => "legacy",
            OpTypedTx::Eip2930(_) => "eip2930",
            OpTypedTx::Eip1559(_) => "eip1559",
            OpTypedTx::Eip7702(_) => "eip7702",
            OpTypedTx::Deposit(tx) if tx.is_system_transaction => "system deposit",
            OpTypedTx::Deposit(_) => "deposit",
            OpTypedTx::PostExec(_) => "post-exec",
        };
        if is_known_difference(&scenario) {
            known_differences += 1;
            continue;
        }
        let sender_near_max = scenario
            .state
            .get(&scenario.caller)
            .is_some_and(|sender| sender.balance > U256::MAX >> 1) &&
            supply(&scenario).is_some_and(|supply| supply >= U256::MAX - U256::from(2));
        let end = match run_evm2(&scenario) {
            Outcome::Invalid(Invalid::PaymentOverflow) => "payment overflow".to_string(),
            Outcome::Invalid(_) => "invalid".to_string(),
            Outcome::Executed(executed) => {
                // The property above reaches this class too rarely to rely on: compare it here.
                if sender_near_max {
                    if let Some(difference) = engines_differ(&scenario) {
                        panic!("engines differ for a sender near max:\n{difference}");
                    }
                    reached.insert((ty, "sender near max".to_string()));
                }
                if max_gas_fee(&scenario.tx) > U256::from(1) << 100 {
                    reached.insert((ty, "large payment".to_string()));
                }
                let deleted = |address: &Address| {
                    scenario.state.get(address).is_some_and(Account::is_empty) &&
                        !executed.state.contains_key(address)
                };
                if scenario.state.keys().any(deleted) {
                    reached.insert((ty, "empty account deleted".to_string()));
                }
                if executed.status == Status::FailedDeposit && deleted(&RIPEMD160) {
                    reached.insert((ty, "touch outlasts the failure".to_string()));
                }
                format!("{:?}", executed.status)
            }
        };
        reached.insert((ty, end));
    }

    // The property above compares only `op-evm2` on the known differences: they must stay rare.
    assert!(
        known_differences * 50 < SAMPLES,
        "{known_differences} of {SAMPLES} transactions are known differences"
    );

    // A large payment is one of more than 100 bits that the sender can make. A sender near the
    // maximum holds more than half of all wei, with the supply at most 2 wei below 256 bits.
    let ethereum = [
        "Success",
        "Revert",
        "Halt",
        "invalid",
        "payment overflow",
        "large payment",
        "sender near max",
        "empty account deleted",
    ];
    // The touch that outlasts a failed deposit is that of the RIPEMD-160 precompile, which
    // deletes its empty account.
    let deposit = [
        "Success",
        "Revert",
        "Halt",
        "FailedDeposit",
        "empty account deleted",
        "touch outlasts the failure",
    ];
    let expected = [
        ("legacy", &ethereum[..]),
        ("eip2930", &ethereum[..]),
        ("eip1559", &ethereum[..]),
        ("eip7702", &ethereum[..]),
        ("deposit", &deposit[..]),
        // Before Regolith a system deposit that halts is no failed deposit.
        ("system deposit", &["Success", "Halt", "FailedDeposit"][..]),
    ];
    for (ty, ends) in expected {
        for end in ends {
            assert!(reached.contains(&(ty, end.to_string())), "no {ty} transaction ends as {end}");
        }
    }
}

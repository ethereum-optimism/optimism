//! Tests of the settlement of post-execution refunds.
use super::*;

/// A verified refund lowers the gas of the receipt and moves the fees of the refunded gas back
/// from the fee recipients to the sender.
#[test]
fn verified_refund_is_settled() {
    const REFUND: u64 = 1_500;
    let txs = [deposit(), call(0), call(1)];
    let plain = run(executor(OpHardfork::Lagoon, PostExecMode::Disabled), &txs).unwrap();

    let entries = vec![entry(2, REFUND)];
    let mut refunded_txs = txs.to_vec();
    refunded_txs.push(post_exec(entries.clone()));
    let refunded = run(executor(OpHardfork::Lagoon, verify(entries)), &refunded_txs).unwrap();

    assert_eq!(refunded.result.gas_used, plain.result.gas_used - REFUND);
    let cumulative = |output: &BlockExecutionOutput<OpReceipt>| -> Vec<u64> {
        output.result.receipts.iter().map(|r| r.as_receipt().cumulative_gas_used).collect()
    };
    let (plain_gas, refunded_gas) = (cumulative(&plain), cumulative(&refunded));
    assert_eq!(refunded_gas[..2], plain_gas[..2]);
    assert_eq!(refunded_gas[2], plain_gas[2] - REFUND);
    // The post-exec transaction uses no gas and has a receipt of its own type.
    assert_eq!(refunded_gas[3], refunded_gas[2]);
    assert!(matches!(refunded.result.receipts[3], OpReceipt::PostExec(_)));

    let refund = U256::from(REFUND);
    assert_eq!(
        balance(&refunded, SENDER),
        balance(&plain, SENDER) + refund * U256::from(BASE_FEE + TIP)
    );
    assert_eq!(
        balance(&refunded, BASE_FEE_RECIPIENT),
        balance(&plain, BASE_FEE_RECIPIENT) - refund * U256::from(BASE_FEE)
    );
    assert_eq!(
        balance(&refunded, BENEFICIARY),
        balance(&plain, BENEFICIARY) - refund * U256::from(TIP)
    );
    // The settlement is part of the one change of each account in the block.
    for address in [SENDER, BASE_FEE_RECIPIENT, BENEFICIARY] {
        assert_eq!(refunded.state.state[&address].status, plain.state.state[&address].status);
    }
    assert_eq!(refunded.state.state[&BASE_FEE_RECIPIENT].status, AccountStatus::InMemoryChange);
}

/// The state hook gets the changes of each transaction once, with the settlement of its refund.
#[test]
fn state_hook_sees_the_settled_accounts() {
    const REFUND: u64 = 1_500;
    let entries = vec![entry(1, REFUND)];
    let mut executor = executor(OpHardfork::Lagoon, verify(entries.clone()));
    let updates = alloc::sync::Arc::new(std::sync::Mutex::new(Vec::<StateUpdate>::new()));
    let sink = updates.clone();
    assert!(executor.set_state_hook(move |update| sink.lock().unwrap().push(update)));

    let txs = [deposit(), call(0), post_exec(entries)];
    let output = run(executor, &txs).unwrap();

    let updates = updates.lock().unwrap();
    let of_call: Vec<_> =
        updates.iter().filter(|update| update.account(&BASE_FEE_RECIPIENT).is_some()).collect();
    let [update] = of_call.as_slice() else { panic!("the call has one update: {updates:?}") };
    for address in [SENDER, BENEFICIARY, BASE_FEE_RECIPIENT] {
        let account = update.account(&address).unwrap();
        assert_eq!(account.current.as_ref().unwrap().balance, balance(&output, address));
    }
}

/// The settlement reaches the state that the next transaction executes on: a sender that
/// could not pay for its next transaction can with the refund of its first one.
#[test]
fn next_transaction_executes_on_the_settled_state() {
    const REFUND: u64 = 1_500;
    let gas = run(executor(OpHardfork::Lagoon, PostExecMode::Disabled), &[call(0)])
        .unwrap()
        .result
        .gas_used;
    // One wei short of the gas limit of a second call after the first one.
    let funds = (TX_GAS_LIMIT + gas) * (BASE_FEE + TIP) - 1;
    let executor = |mode| {
        let mut db = db();
        db.insert_account_info(&SENDER, account(funds, &[]));
        Block::at(OpHardfork::Lagoon, mode).executor(db)
    };

    let err = run(executor(PostExecMode::Disabled), &[call(0), call(1)]).unwrap_err();
    assert!(matches!(err.as_validation(), Some(BlockValidationError::InvalidTx { .. })));

    let entries = vec![entry(0, REFUND)];
    let txs = [call(0), call(1), post_exec(entries.clone())];
    let output = run(executor(verify(entries)), &txs).unwrap();
    assert_eq!(output.result.gas_used, 2 * gas - REFUND);
}

/// The result of a refunded transaction has the gas of its receipt: the refund lowers the
/// gas spent once, not the EVM's own refund.
#[test]
fn refund_lowers_the_result_gas_once() {
    let mut producer = observing(&Block::producer(), observer_db(), ONE_GAS).0;

    let output = producer.execute_transaction_without_commit(&observer_test_tx()).unwrap();

    let refund = output.post_exec().expect("a refund").refund;
    assert_eq!(refund, 1);
    let gas = &output.result().result;
    // A floor at or above the gas less twice the refund would hide a refund applied twice.
    assert!(output.evm_gas_used().saturating_sub(2 * refund) > gas.floor_gas);
    assert_eq!(output.canonical_gas_used(), output.evm_gas_used() - refund);
    assert_eq!(gas.tx_gas_used(), output.canonical_gas_used());
    assert_eq!(gas.refunded, 0);
    let canonical_gas_used = output.canonical_gas_used();
    producer.commit_transaction(output).unwrap();
    assert_eq!(producer.gas_used(), canonical_gas_used);
}

/// The block of [`verified_refund_moves_the_fees_of_the_refunded_gas`], verifying a refund
/// of one gas for its first transaction or not.
fn priced_block(verify: bool) -> (OpBlockExecutor<'static>, Recovered<OpTxEnvelope>) {
    let post_exec_mode =
        if verify { verify_at_genesis(vec![entry(0, 1)]) } else { PostExecMode::Disabled };
    let block = Block {
        gas_limit: 500_000,
        base_fee: 1,
        beneficiary: Address::repeat_byte(0xbe),
        post_exec_mode,
        ..Block::jovian(500_000)
    };
    // The operator fee is only charged to a transaction with calldata.
    let tx = legacy(TxLegacy {
        gas_limit: 200_000,
        gas_price: 1,
        input: Bytes::from_static(&[0x01]),
        to: TxKind::Call(OBSERVER_TEST_CONTRACT),
        ..Default::default()
    });
    (block.executor(observer_db()), tx)
}

/// A verified refund of one gas lowers the gas of the result and moves the fee of the gas and
/// the operator fee that the lower gas saves, 5 * 100 at Jovian, back to the sender.
#[test]
fn verified_refund_moves_the_fees_of_the_refunded_gas() {
    let (mut verifier, tx) = priced_block(true);
    let output = verifier.execute_transaction_without_commit(&tx).unwrap();
    assert_eq!(output.canonical_gas_used(), output.evm_gas_used() - 1);
    assert_eq!(output.result().result.tx_gas_used(), output.canonical_gas_used());
    verifier.commit_transaction(output).unwrap();

    let (mut plain, tx) = priced_block(false);
    plain.execute_transaction(&tx).unwrap();

    let balance = |executor: &mut OpBlockExecutor<'_>, address| {
        executor.evm_mut().read_account_info(&address).unwrap().unwrap_or_default().balance
    };
    let operator_fee_saved = balance(&mut plain, OPERATOR_FEE_RECIPIENT) -
        balance(&mut verifier, OPERATOR_FEE_RECIPIENT);
    assert_eq!(operator_fee_saved, U256::from(500));
    assert_eq!(
        balance(&mut verifier, USER) - balance(&mut plain, USER),
        U256::from(1) + operator_fee_saved
    );
}

/// A replay that traces an imported block reads the result of each transaction before it
/// commits it: that state already credits the sender with the refunded gas and the saved
/// operator fee, and equals what the commit writes.
#[test]
fn verified_result_state_is_settled_before_commit() {
    let uncommitted = |verify| {
        let (mut executor, tx) = priced_block(verify);
        executor.evm_mut().set_inspector(Tracer::default());
        let output = executor.execute_transaction_without_commit(&tx).unwrap();
        output.result().pending_state.clone()
    };
    let verified = uncommitted(true);
    let plain = uncommitted(false);
    let balance_in = |state: &PendingState, address| {
        state.account_info(&address).map_or(U256::ZERO, |info| info.balance)
    };

    let operator_fee_saved =
        balance_in(&plain, OPERATOR_FEE_RECIPIENT) - balance_in(&verified, OPERATOR_FEE_RECIPIENT);
    assert_eq!(operator_fee_saved, U256::from(500));
    assert_eq!(
        balance_in(&verified, USER) - balance_in(&plain, USER),
        U256::from(1) + operator_fee_saved
    );
    let (mut committing, tx) = priced_block(true);
    committing.evm_mut().set_inspector(Tracer::default());
    committing.execute_transaction(&tx).unwrap();
    let committed = committing.evm_mut().read_account_info(&USER).unwrap().unwrap().balance;
    assert_eq!(balance_in(&verified, USER), committed);
}

/// A refund may lower the gas of a transaction below its EIP-7623 floor. It lowers the floor
/// of the result along, and leaves the EVM's own refund.
#[test]
fn verified_refund_crosses_the_calldata_floor() {
    let tx = calldata_floor_tx();
    let probe = Block::jovian(500_000)
        .executor(calldata_floor_db())
        .execute_transaction_without_commit(&tx)
        .unwrap();
    let (evm_gas_used, floor_gas, evm_refund) =
        (probe.evm_gas_used(), probe.result().result.floor_gas, probe.result().result.refunded);
    assert!(floor_gas > 0);
    assert!(evm_refund > 0);
    let gas_above_floor = evm_gas_used.checked_sub(floor_gas).expect("above the floor");
    assert!(gas_above_floor > 1);

    for (case, refund, expected) in [
        ("above the floor", gas_above_floor - 1, floor_gas + 1),
        ("at the floor", gas_above_floor, floor_gas),
        ("below the floor", gas_above_floor + 1, floor_gas - 1),
    ] {
        let entries = vec![entry(0, refund)];
        let mut verifier = Block::verifier(500_000, entries.clone()).executor(calldata_floor_db());

        let output = verifier.execute_transaction_without_commit(&tx).unwrap();

        assert_eq!(output.evm_gas_used(), evm_gas_used, "{case}");
        assert_eq!(output.canonical_gas_used(), expected, "{case}");
        let gas = &output.result().result;
        assert_eq!(gas.tx_gas_used(), expected, "{case}");
        assert_eq!(gas.refunded, evm_refund, "{case}");
        assert_eq!(gas.floor_gas, floor_gas.saturating_sub(refund), "{case}");
        verifier.commit_transaction(output).unwrap();
        verifier.execute_transaction(&post_exec_at_genesis(entries)).unwrap();
        let output = verifier.finish().unwrap();
        assert_eq!(output.result.gas_used, expected, "{case}");
        let receipts = &output.result.receipts;
        assert_eq!(receipts[0].as_receipt().cumulative_gas_used, expected, "{case}");
        assert_eq!(receipts[1].as_receipt().cumulative_gas_used, expected, "{case}");
    }
}

/// Produces a block of Jovian with two calls of `target` and the post-exec transaction, if there
/// are entries, with or without an observer that proposes [`ONE_GAS`]. Every fee of the calls is
/// above zero. Returns the output and the entries.
fn run_priced_block(
    refunds: bool,
    beneficiary: Address,
    target: Address,
) -> (BlockExecutionOutput<OpReceipt>, Vec<SDMGasEntry>) {
    let block = Block {
        base_fee: 7,
        beneficiary,
        post_exec_mode: PostExecMode::Produce,
        ..Block::jovian(500_000)
    };
    let mut db = observer_db();
    // An L1 base fee at which the L1 fee of a small transaction is above zero.
    db.insert_account_storage(&L1_BLOCK_CONTRACT, &L1_BASE_FEE_SLOT, &U256::from(1_000_000_000));
    let mut producer = if refunds { observing(&block, db, ONE_GAS).0 } else { block.executor(db) };
    for nonce in 0..2 {
        // Priced above the base fee, so that the settlement takes from the beneficiary too, and
        // with calldata, which the operator fee is charged to.
        let tx = TxLegacy {
            nonce,
            gas_limit: 50_000,
            gas_price: 100,
            to: TxKind::Call(target),
            input: Bytes::from_static(&[0x01]),
            ..Default::default()
        };
        producer.execute_transaction(&legacy(tx)).unwrap();
    }
    let entries = producer.take_post_exec_entries();
    if !entries.is_empty() {
        producer.execute_transaction(&post_exec_at_genesis(entries.clone())).unwrap();
    }
    (producer.finish().unwrap(), entries)
}

/// The settlement of refunds moves ether between the sender and the fee recipients, and
/// neither creates nor destroys any.
#[test]
fn settlement_conserves_the_ether_supply() {
    let beneficiary = Address::repeat_byte(0x99);
    // A plain transfer is on its calldata floor, where a refund saves nothing.
    let target = OBSERVER_TEST_CONTRACT;
    let accounts = [
        USER,
        beneficiary,
        target,
        L1_BLOCK_CONTRACT,
        L1_FEE_RECIPIENT,
        BASE_FEE_RECIPIENT,
        OPERATOR_FEE_RECIPIENT,
    ];

    let total = |output: &BlockExecutionOutput<OpReceipt>| -> U256 {
        accounts.iter().map(|address| balance_after(output, *address)).sum()
    };

    let (settled, entries) = run_priced_block(true, beneficiary, target);
    let (plain, plain_entries) = run_priced_block(false, beneficiary, target);

    assert!(entries.iter().any(|entry| entry.gas_refund > 0));
    assert!(plain_entries.is_empty());
    for vault in [L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT, beneficiary] {
        assert!(balance_after(&plain, vault) > U256::ZERO, "{vault}");
    }
    // The settlement moves back the fees of the refunded gas. The L1 fee depends on no gas.
    for vault in [BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT, beneficiary] {
        assert!(balance_after(&settled, vault) < balance_after(&plain, vault), "{vault}");
    }
    assert_eq!(balance_after(&settled, L1_FEE_RECIPIENT), balance_after(&plain, L1_FEE_RECIPIENT));
    assert!(balance_after(&settled, USER) > balance_after(&plain, USER));
    assert_eq!(total(&settled), total(&plain));
}

/// The settlement starts from the accounts as the transaction left them, not as the block has
/// them, and deletes an account that it leaves empty.
#[test]
fn settlement_starts_from_the_state_of_the_transaction() {
    let vault = |balance: u64| Some(AccountInfo::default().with_balance(U256::from(balance)));
    let mut db = db();
    db.insert_account_info(&BASE_FEE_RECIPIENT, vault(100).unwrap());
    let mut executor = Block::at(OpHardfork::Lagoon, PostExecMode::Disabled).executor(db);
    let mut state = PendingState::default();
    state.insert_account(BASE_FEE_RECIPIENT, vault(100), vault(5));
    let adjustment = |delta: u64| PostExecAdjustment {
        refund: 1,
        base_fee_balance_delta: U256::from(delta),
        ..Default::default()
    };

    let err = executor.settle(&mut state.clone(), SENDER, &adjustment(6)).unwrap_err();
    assert_eq!(
        op_error(&err),
        &OpBlockExecutionError::PostExecSettlementUnderflow {
            address: BASE_FEE_RECIPIENT,
            delta: U256::from(6),
        }
    );

    executor.settle(&mut state, SENDER, &adjustment(5)).unwrap();
    let account = state.account_changes_for(&BASE_FEE_RECIPIENT).unwrap();
    assert_eq!(account.original, vault(100).as_ref());
    assert_eq!(account.current, None);
}

/// A refund of gas whose fees a fee recipient does not hold fails the block.
#[test]
fn settlement_cannot_take_more_than_an_account_holds() {
    let adjustment = PostExecAdjustment {
        refund: 1,
        base_fee_balance_delta: U256::from(7),
        ..Default::default()
    };
    let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Disabled);

    let err = executor.settle(&mut PendingState::default(), SENDER, &adjustment).unwrap_err();

    assert!(is_invalid_payload_error(&err));
    assert_eq!(
        op_error(&err),
        &OpBlockExecutionError::PostExecSettlementUnderflow {
            address: BASE_FEE_RECIPIENT,
            delta: U256::from(7),
        }
    );
}

/// Deltas of one account add up, and an account that ends empty is deleted.
#[test]
fn settlement_of_coinciding_accounts_adds_up() {
    let mut db = db();
    db.insert_account_info(&BENEFICIARY, AccountInfo::default().with_balance(U256::from(10)));
    let mut executor = Block::at(OpHardfork::Lagoon, PostExecMode::Disabled).executor(db);
    let adjustment = PostExecAdjustment {
        refund: 1,
        sender_balance_delta: U256::from(4),
        beneficiary_balance_delta: U256::from(14),
        ..Default::default()
    };

    // The beneficiary is the sender: 10 + 4 - 14.
    let mut state = PendingState::default();
    let created = executor.settle(&mut state, BENEFICIARY, &adjustment).unwrap();

    assert!(created.is_empty());
    let account = state.account_changes_for(&BENEFICIARY).unwrap();
    assert_eq!(account.original.unwrap().balance, U256::from(10));
    assert_eq!(account.current, None);

    executor.commit_state(state, &created);
    assert_eq!(executor.evm_mut().read_account_info(&BENEFICIARY).unwrap(), None);
    let bundle = executor.into_state();
    assert_eq!(bundle.state[&BENEFICIARY].info, None);
    assert_eq!(bundle.state[&BENEFICIARY].status, AccountStatus::Destroyed);
}

/// A settled account that its transaction created stays created: later transactions read the
/// storage that its address had before the creation as zero.
#[test]
fn settled_account_keeps_its_creation() {
    let slot = U256::from(5);
    let mut db = db();
    db.insert_account_info(&BENEFICIARY, AccountInfo::default());
    db.insert_account_storage(&BENEFICIARY, &slot, &U256::from(7));
    let mut executor = Block::at(OpHardfork::Lagoon, PostExecMode::Disabled).executor(db);
    let mut state = PendingState::default();
    state.insert_account(BENEFICIARY, Some(AccountInfo::default()), Some(account(1, &SLOAD_CODE)));

    executor.commit_state(state, &[BENEFICIARY]);

    let state = executor.evm_mut().state_mut();
    assert_eq!(state.storage_slot_untracked(&BENEFICIARY, &slot).unwrap(), U256::ZERO);
}

/// The settlement of an account that the block already changed starts from its balance in
/// the block, and the block keeps the balance before the block as the original one.
#[test]
fn settlement_keeps_the_original_account_of_the_block() {
    let mut db = InMemoryDB::default();
    let before = AccountInfo::default().with_balance(U256::from(10));
    db.insert_account_info(&BASE_FEE_RECIPIENT, before.clone());
    let mut executor = Block::at(OpHardfork::Lagoon, PostExecMode::Disabled).executor(db);
    let mut credit = PendingState::default();
    let credited = AccountInfo::default().with_balance(U256::from(15));
    credit.insert_account(BASE_FEE_RECIPIENT, Some(before), Some(credited));
    executor.commit_pending_state(&credit);
    let adjustment = PostExecAdjustment {
        refund: 1,
        base_fee_balance_delta: U256::from(3),
        ..Default::default()
    };

    let mut state = PendingState::default();
    let created = executor.settle(&mut state, SENDER, &adjustment).unwrap();

    let account = state.account_changes_for(&BASE_FEE_RECIPIENT).unwrap();
    assert_eq!(account.original.unwrap().balance, U256::from(15));
    executor.commit_state(state, &created);
    let bundle = executor.into_state();
    let account = &bundle.state[&BASE_FEE_RECIPIENT];
    assert_eq!(account.original_info.as_ref().unwrap().balance, U256::from(10));
    assert_eq!(account.info.as_ref().unwrap().balance, U256::from(12));
}

/// The executor of the settlement tests with the L1 fee parameters loaded.
fn settlement_executor(base_fee: u64) -> OpBlockExecutor<'static> {
    let db = jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR);
    let mut executor = Block { base_fee, ..Block::jovian(DEFAULT_GAS_LIMIT) }.executor(db);
    load_l1_block_info(&mut executor);
    executor
}

#[test]
fn zero_refund_settles_nothing() {
    let executor = settlement_executor(7);
    let tx = legacy_call(0, TARGET, DEFAULT_GAS_LIMIT, 100);

    let deltas = executor.settlement_deltas(tx.inner(), &tx.encoded_2718(), 50_000, 0);

    assert_eq!(deltas, PostExecAdjustment::default());
}

/// No leg of the settlement saturates, whatever the base fee, the refund and the price.
#[test]
fn settlement_conserves_value_at_arithmetic_extremes() {
    for base_fee in [0u64, 1, 1_000_000_000, u64::MAX] {
        let executor = settlement_executor(base_fee);
        for refund in [1u64, 21_000, u64::MAX / 2, u64::MAX] {
            for gas_price in [u128::from(base_fee), u128::from(base_fee) + 1, u128::MAX] {
                let tx = legacy_call(0, TARGET, 50_000, gas_price);
                let inputs = format!("{base_fee} {refund} {gas_price}");

                let deltas =
                    executor.settlement_deltas(tx.inner(), &tx.encoded_2718(), u64::MAX, refund);

                let refund = U256::from(refund);
                assert_eq!(
                    deltas.base_fee_balance_delta,
                    refund * U256::from(base_fee),
                    "{inputs}"
                );
                assert_eq!(
                    deltas.beneficiary_balance_delta,
                    refund * U256::from(gas_price - u128::from(base_fee)),
                    "{inputs}"
                );
                assert_eq!(deltas.operator_fee_balance_delta, refund * U256::from(500));
                assert_eq!(
                    deltas.sender_balance_delta,
                    refund * U256::from(gas_price) + deltas.operator_fee_balance_delta,
                    "{inputs}"
                );
                assert_eq!(
                    deltas.sender_balance_delta,
                    deltas.beneficiary_balance_delta +
                        deltas.base_fee_balance_delta +
                        deltas.operator_fee_balance_delta,
                    "{inputs}"
                );
            }
        }
    }
}

#[test]
fn settlement_from_an_unfunded_vault_is_rejected() {
    let mut executor =
        Block::jovian(DEFAULT_GAS_LIMIT).executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));
    let deltas = PostExecAdjustment {
        refund: 1,
        sender_balance_delta: U256::from(5),
        base_fee_balance_delta: U256::from(5),
        ..Default::default()
    };

    let sender = Address::repeat_byte(0x22);
    let err = executor.settle(&mut PendingState::default(), sender, &deltas).unwrap_err();

    assert_eq!(
        op_error(&err),
        &OpBlockExecutionError::PostExecSettlementUnderflow {
            address: BASE_FEE_RECIPIENT,
            delta: U256::from(5),
        }
    );
}

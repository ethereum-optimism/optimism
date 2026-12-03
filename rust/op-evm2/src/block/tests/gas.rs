//! Tests of the gas, the DA footprint and the transactions that a block takes.
use super::*;

/// A transaction must fit the gas that the block has left, except a deposit before Regolith.
#[rstest]
#[case::bedrock(OpHardfork::Bedrock)]
#[case::regolith(OpHardfork::Regolith)]
fn block_gas_limit_bounds_the_gas_limits(#[case] fork: OpHardfork) {
    let block = Block { gas_limit: TX_GAS_LIMIT - 1, ..Block::at(fork, PostExecMode::Disabled) };
    for (tx, is_exempt) in [(deposit(), fork == OpHardfork::Bedrock), (call(0), false)] {
        let mut executor = block.executor(db());
        executor.apply_pre_execution_changes().unwrap();

        let result = executor.execute_transaction(&tx);

        if is_exempt {
            assert!(result.is_ok(), "{fork:?}: {result:?}");
            continue;
        }
        let err = result.unwrap_err();
        assert!(
            matches!(
                err.as_validation(),
                Some(BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                    transaction_gas_limit: TX_GAS_LIMIT,
                    block_available_gas,
                }) if *block_available_gas == TX_GAS_LIMIT - 1
            ),
            "{fork:?}: {err:?}"
        );
    }

    // A deposit whose gas limit is all the gas that the block has fits.
    let block = Block { gas_limit: TX_GAS_LIMIT, ..Block::at(fork, PostExecMode::Disabled) };
    let mut executor = block.executor(db());
    executor.apply_pre_execution_changes().unwrap();
    executor.execute_transaction(&deposit()).unwrap();
}

#[test]
fn transaction_must_fit_the_gas_that_the_block_has_left() {
    let block = Block {
        gas_limit: TX_GAS_LIMIT + 10_000,
        ..Block::at(OpHardfork::Canyon, PostExecMode::Disabled)
    };
    let mut executor = block.executor(db());
    executor.apply_pre_execution_changes().unwrap();
    executor.execute_transaction(&call(0)).unwrap();
    let used = executor.evm_gas_used();

    let err = executor.execute_transaction(&call(1)).unwrap_err();

    assert!(is_invalid_payload_error(&err));
    assert!(matches!(
        err.as_validation(),
        Some(&BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
            transaction_gas_limit: TX_GAS_LIMIT,
            block_available_gas,
        }) if block_available_gas == TX_GAS_LIMIT + 10_000 - used
    ));
    assert!(executor.validate_transaction_gas_limit(TX_GAS_LIMIT).is_err());
    assert!(executor.validate_transaction_gas_limit(TX_GAS_LIMIT + 10_000 - used).is_ok());
    assert_eq!(executor.receipts().len(), 1);
}

/// The first block of every fork from Jovian on takes no transaction of a user.
#[test]
fn activation_block_of_every_fork_rejects_a_user_transaction() {
    let (chain_spec, schedule) = activation_hardforks();
    for (fork, timestamp) in schedule {
        let block = Block {
            chain_spec: chain_spec.clone(),
            timestamp,
            parent_timestamp: Some(timestamp - 1),
            ..Block::jovian(DEFAULT_GAS_LIMIT)
        };
        let mut executor = block.executor(jovian_db(0));
        assert!(executor.ctx().no_user_tx_activation_block, "{fork:?}");

        let user_tx = legacy(TxLegacy { gas_limit: 21_000, ..Default::default() });
        let err = executor.execute_transaction(&user_tx).unwrap_err();

        assert_eq!(
            op_error(&err),
            &OpBlockExecutionError::UnexpectedNonDepositTxInForkActivationBlock,
            "{fork:?}"
        );
    }
}

/// The first block of a fork that rejected a transaction of a user still takes deposits and the
/// post-exec transaction, and its blob gas is zero.
#[test]
fn activation_block_takes_deposits_and_the_post_exec_tx() {
    let (chain_spec, schedule) = activation_hardforks();
    let (_, timestamp) =
        schedule.into_iter().find(|(fork, _)| *fork == OpHardfork::Lagoon).unwrap();
    let block = Block {
        chain_spec,
        timestamp,
        parent_timestamp: Some(timestamp - 1),
        post_exec_mode: PostExecMode::Produce,
        ..Block::jovian(DEFAULT_GAS_LIMIT)
    };
    let mut executor = block.executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));
    assert!(executor.ctx().no_user_tx_activation_block);

    executor.execute_transaction(&l1_attributes_like_deposit()).unwrap();
    let user_tx = legacy(TxLegacy { gas_limit: 21_000, ..Default::default() });
    let err = executor.execute_transaction(&user_tx).unwrap_err();
    assert_eq!(op_error(&err), &OpBlockExecutionError::UnexpectedNonDepositTxInForkActivationBlock);
    executor.execute_transaction(&post_exec_at_genesis(Vec::new())).unwrap();

    let output = executor.finish().unwrap();
    assert_eq!(output.result.receipts.len(), 2);
    assert_eq!(output.result.blob_gas_used, 0);
}

/// A block after the first of a fork takes transactions of users, and so does a block whose
/// parent timestamp is not known.
#[rstest]
#[case::after_the_first_block(KARST_TIMESTAMP + 2, Some(KARST_TIMESTAMP + 1), 7)]
#[case::later_in_the_fork(KARST_TIMESTAMP + 100, Some(KARST_TIMESTAMP + 50), 7)]
#[case::unknown_parent(KARST_TIMESTAMP, None, 0)]
fn block_after_the_activation_block_accepts_a_user_transaction(
    #[case] timestamp: u64,
    #[case] parent_timestamp: Option<u64>,
    #[case] da_footprint_gas_scalar: u16,
) {
    let block = Block {
        chain_spec: activation_hardforks().0,
        timestamp,
        parent_timestamp,
        ..Block::jovian(DEFAULT_GAS_LIMIT)
    };
    let mut executor = block.executor(jovian_db(da_footprint_gas_scalar));
    assert!(!executor.ctx().no_user_tx_activation_block);

    let user_tx = legacy(TxLegacy { gas_limit: DEFAULT_GAS_LIMIT, ..Default::default() });
    executor.execute_transaction(&user_tx).unwrap();
}

/// A scalar of 400 in the slot that it shares with the operator fee parameters. The smallest
/// transaction counts as 100 bytes, so each call has a footprint of 40000.
fn db_with_da_footprint_scalar() -> InMemoryDB {
    let mut db = db();
    db.insert_account_storage(
        &L1_BLOCK_CONTRACT,
        &DA_FOOTPRINT_GAS_SCALAR_SLOT,
        &(U256::from(400) << 96),
    );
    db
}

/// From Jovian the blob gas of a block is the DA footprint of its transactions other than
/// deposits.
#[rstest]
#[case(OpHardfork::Isthmus, 0)]
#[case(OpHardfork::Jovian, 80_000)]
fn da_footprint_is_the_blob_gas_from_jovian(#[case] fork: OpHardfork, #[case] blob_gas: u64) {
    let db = db_with_da_footprint_scalar();
    let executor = Block::at(fork, PostExecMode::Disabled).executor(db);

    let output = run(executor, &[deposit(), call(0), call(1)]).unwrap();

    assert_eq!(output.result.blob_gas_used, blob_gas);
}

/// The block gas limit bounds the DA footprint of a block next to its gas.
#[test]
fn da_footprint_is_limited_by_the_block_gas_limit() {
    let block =
        Block { gas_limit: 110_000, ..Block::at(OpHardfork::Jovian, PostExecMode::Disabled) };
    let mut executor = block.executor(db_with_da_footprint_scalar());
    executor.apply_pre_execution_changes().unwrap();
    for nonce in 0..2 {
        let result =
            executor.execute_transaction_without_commit(&call_with_gas_limit(nonce, 25_000));
        let result = result.unwrap();
        assert_eq!(result.da_footprint(), 40_000);
        executor.commit_transaction(result).unwrap();
    }

    // The block has the gas for a third call, but not the footprint.
    assert!(110_000 - executor.evm_gas_used() > 25_000);
    let err = executor.execute_transaction(&call_with_gas_limit(2, 25_000)).unwrap_err();

    assert!(is_invalid_payload_error(&err));
    assert_eq!(
        op_error(&err),
        &OpBlockExecutionError::TransactionDaFootprintAboveGasLimit {
            transaction_da_footprint: 40_000,
            available_block_da_footprint: 30_000,
        }
    );
    // A deposit has no footprint.
    executor.execute_transaction(&deposit_with_gas_limit(25_000)).unwrap();
    assert_eq!(executor.finish().unwrap().result.blob_gas_used, 80_000);
}

/// The DA footprint of the first transaction is checked against the whole gas limit of the
/// block, before the EVM rejects the transaction for a gas limit below its intrinsic gas.
#[test]
fn da_footprint_of_the_first_transaction_is_checked_before_its_gas() {
    const GAS_LIMIT: u64 = 100;
    let db = jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR);
    let mut executor = Block::jovian(GAS_LIMIT).executor(db);
    let tx = legacy(TxLegacy { gas_limit: GAS_LIMIT, ..Default::default() });
    let expected = executor.da_footprint(&OpTx::from(tx.inner().clone()), tx.inner()).unwrap();

    let err = executor.execute_transaction(&tx).unwrap_err();

    assert_eq!(
        op_error(&err),
        &OpBlockExecutionError::TransactionDaFootprintAboveGasLimit {
            transaction_da_footprint: expected,
            available_block_da_footprint: GAS_LIMIT,
        }
    );
}

/// The DA footprint that a transaction takes of the block is its estimate with the scalar
/// in state. The smallest transaction counts as 100 bytes.
#[test]
fn da_footprint_is_the_estimate_of_the_transaction() {
    let db = jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR);
    let mut executor = Block::jovian(DEFAULT_GAS_LIMIT).executor(db);
    let tx = legacy(TxLegacy { gas_limit: DEFAULT_GAS_LIMIT, ..Default::default() });
    let expected = executor.da_footprint(&OpTx::from(tx.inner().clone()), tx.inner()).unwrap();

    executor.execute_transaction(&tx).unwrap();

    assert_eq!(expected, 100 * u64::from(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));
    assert_eq!(executor.da_footprint_used(), expected);
}

/// The blob gas of a block is its DA footprint, also when that is above its gas.
#[test]
fn blob_gas_is_the_da_footprint_above_the_gas_used() {
    const GAS_LIMIT: u64 = 200_000;
    let mut executor = Block::jovian(GAS_LIMIT).executor(jovian_db(2_000));
    let tx = legacy(TxLegacy { gas_limit: GAS_LIMIT, ..Default::default() });
    let expected = executor.da_footprint(&OpTx::from(tx.inner().clone()), tx.inner()).unwrap();

    let gas_used = executor.execute_transaction(&tx).unwrap().tx_gas_used();

    assert!(gas_used < expected);
    let output = executor.finish().unwrap();
    assert_eq!(output.result.blob_gas_used, expected);
    assert_eq!(output.result.gas_used, gas_used);
}

/// A post-exec transaction takes no DA footprint, although it would have one if it counted.
#[test]
fn post_exec_tx_takes_no_da_footprint() {
    let block = Block { post_exec_mode: PostExecMode::Produce, ..Block::jovian(DEFAULT_GAS_LIMIT) };
    let mut producer = block.executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));
    let user_tx = legacy(TxLegacy { gas_limit: DEFAULT_GAS_LIMIT, ..Default::default() });
    producer.execute_transaction(&user_tx).unwrap();
    let footprint = producer.da_footprint_used();
    assert!(footprint > 0);
    let post_exec = post_exec_at_genesis(vec![entry(0, 7)]);
    let counted = estimate_tx_compressed_size(&post_exec.inner().encoded_2718()) / 1_000_000 *
        u64::from(DEFAULT_DA_FOOTPRINT_GAS_SCALAR);
    assert!(counted > 0);

    producer.execute_transaction(&post_exec).unwrap();

    assert_eq!(producer.da_footprint_used(), footprint);
    let output = producer.finish().unwrap();
    assert_eq!(output.result.blob_gas_used, footprint);
    assert_eq!(output.result.receipts.len(), 2);
}

/// The gas of a committed transaction is the gas of its receipt, and its regular gas the gas
/// that the block gas limit counts. The result that a caller sees before the commit tells both.
#[test]
fn committed_gas_tells_the_refund() {
    const REFUND: u64 = 1_500;
    let mut executor = executor(OpHardfork::Lagoon, verify(vec![entry(0, REFUND)]));
    executor.apply_pre_execution_changes().unwrap();
    let mut seen = None;

    let gas = executor
        .execute_transaction_with_result_closure(&call(0), |result| {
            seen = Some((result.tx_gas_used(), result.ext.post_exec_refund));
        })
        .unwrap();

    assert_eq!(gas.tx_gas_used(), executor.gas_used());
    assert_eq!(gas.regular_gas_used(), executor.evm_gas_used());
    assert_eq!(gas.regular_gas_used(), gas.tx_gas_used() + REFUND);
    assert_eq!(seen, Some((gas.tx_gas_used(), REFUND)));
}

#[test]
fn block_gas_limit_counts_the_gas_before_refunds() {
    let mut producer = observing(&Block::producer(), observer_db(), ONE_GAS).0;

    producer.execute_transaction(&observer_test_tx()).unwrap();

    assert_eq!(producer.evm_gas_used() - producer.gas_used(), 1);
    assert_eq!(producer.post_exec_entries(), [entry(0, 1)]);
}

/// The entries that refund the whole gas of the second of `txs`.
fn full_refund_of_the_second(
    block_gas_limit: u64,
    txs: &[Recovered<OpTxEnvelope>; 2],
) -> Vec<SDMGasEntry> {
    let mut probe =
        Block::jovian(block_gas_limit).executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));
    probe.execute_transaction(&txs[0]).unwrap();
    let gas_used = probe.execute_transaction(&txs[1]).unwrap().tx_gas_used();
    vec![entry(1, gas_used)]
}

/// A verifier that applied the refunds of the first transactions, with the gas that the EVM
/// left of the block gas limit.
fn verifier_after_a_full_refund() -> (OpBlockExecutor<'static>, Vec<SDMGasEntry>, u64) {
    const BLOCK_GAS_LIMIT: u64 = 100_000;
    let txs = [legacy_call(0, TARGET, 50_000, 0), legacy_call(1, TARGET, 50_000, 0)];
    let entries = full_refund_of_the_second(BLOCK_GAS_LIMIT, &txs);
    let mut verifier = Block::verifier(BLOCK_GAS_LIMIT, entries.clone())
        .executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));
    for tx in &txs {
        verifier.execute_transaction(tx).unwrap();
    }
    let evm_gas_available = BLOCK_GAS_LIMIT - verifier.evm_gas_used();
    assert!(evm_gas_available < BLOCK_GAS_LIMIT - verifier.gas_used());
    (verifier, entries, evm_gas_available)
}

/// A payload whose refunds leave room under the gas of the receipts cannot buy computation
/// beyond the block gas limit.
#[test]
fn refunds_do_not_admit_gas_beyond_the_block_gas_limit() {
    let (mut verifier, _, evm_gas_available) = verifier_after_a_full_refund();
    let gas_limit = evm_gas_available + 1;
    assert!(gas_limit <= 100_000 - verifier.gas_used());

    let err = verifier.execute_transaction(&legacy_call(2, TARGET, gas_limit, 0)).unwrap_err();

    assert_gas_limit_exceeded(&err, gas_limit, evm_gas_available);
}

#[test]
fn transaction_within_the_gas_before_refunds_is_accepted() {
    let (mut verifier, entries, evm_gas_available) = verifier_after_a_full_refund();

    verifier.execute_transaction(&legacy_call(2, TARGET, evm_gas_available, 0)).unwrap();
    verifier.execute_transaction(&post_exec_at_genesis(entries)).unwrap();
    verifier.finish().unwrap();
}

/// An EVM of Karst on a block with a gas limit above the EIP-7825 cap.
fn karst_evm(db: InMemoryDB, tx_gas_limit_cap: Option<u64>) -> OpEvm<'static> {
    let block = Block {
        chain_spec: hardforks(OpHardfork::Karst, &[]),
        timestamp: 0,
        ..Block::jovian(60_000_000)
    };
    let mut env = block.env();
    if let Some(cap) = tx_gas_limit_cap {
        env.version.version_mut().tx_gas_limit_cap = cap;
    }
    env.into_evm(db, op_precompiles)
}

#[test]
fn transaction_above_the_gas_cap_is_rejected() {
    let mut evm = karst_evm(InMemoryDB::default(), None);
    let tx = legacy_call(0, Address::repeat_byte(0x22), MAX_TX_GAS_LIMIT_OSAKA + 1, 0);
    let tx = Recovered::new_unchecked(OpTx::from(tx.inner().clone()), USER);

    let Err(err) = evm.transact(&tx).map(ExecutedTx::detach) else {
        panic!("a transaction above the cap executed")
    };

    assert!(matches!(err, HandlerError::TxGasLimitGreaterThanCap { .. }), "{err}");
}

/// A deposit is not capped by EIP-7825: it executes with its whole gas limit, and the cap
/// of the EVM stays.
#[test]
fn deposit_above_the_gas_cap_gets_its_whole_gas_limit() {
    const CAP: u64 = 30_000;
    let target = Address::repeat_byte(0x44);
    // Reads sixteen cold storage slots, which costs more than the cap leaves after the
    // intrinsic gas.
    let mut code = Vec::new();
    for slot in 0u8..16 {
        code.extend_from_slice(&[0x60, slot, 0x54, 0x50]);
    }
    code.push(0x00);
    let mut db = InMemoryDB::default();
    db.insert_account_info(&target, with_code(code));
    let mut evm = karst_evm(db, Some(CAP));
    let deposit = TxDeposit {
        source_hash: B256::repeat_byte(0x11),
        from: USER,
        to: TxKind::Call(target),
        gas_limit: 200_000,
        ..Default::default()
    };

    let result = evm.transact(&Recovered::new_unchecked(OpTx::from(deposit), USER));
    let result = result.map(ExecutedTx::detach).unwrap().result;

    assert!(result.status, "{result:?}");
    assert!(result.tx_gas_used() > CAP);
    assert_eq!(evm.version().tx_gas_limit_cap, CAP);
}

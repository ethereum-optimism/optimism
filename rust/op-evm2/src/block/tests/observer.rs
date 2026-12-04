//! Tests of the refund observer of a producer.
use super::*;

/// Only a producer takes a refund observer: any other executor would never consult it.
#[test]
fn refund_observer_needs_a_producer() {
    let observer = || Box::new(TestObserver::new(Proposal::Fixed(0)).0);
    let modes =
        [PostExecMode::Disabled, verify(vec![entry(0, 1)]), PostExecMode::Invalid("bad".into())];
    for mode in modes {
        let mut executor = executor(OpHardfork::Lagoon, mode.clone());

        let err = executor.set_refund_observer(observer()).unwrap_err();

        assert!(err.as_internal().is_some(), "{mode:?}");
    }
    let mut producer = executor(OpHardfork::Lagoon, PostExecMode::Produce);
    assert!(producer.set_refund_observer(observer()).is_ok());
}

/// A producer without an observer grants no refunds and runs no inspector.
#[test]
fn producer_without_an_observer_refunds_nothing() {
    let txs = [deposit(), call(0)];
    let plain = run(executor(OpHardfork::Lagoon, PostExecMode::Disabled), &txs).unwrap();

    let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Produce);
    executor.apply_pre_execution_changes().unwrap();
    for tx in &txs {
        executor.execute_transaction(tx).unwrap();
    }

    assert!(executor.post_exec_entries().is_empty());
    assert_eq!(executor.take_refund_events_by_tx(), [vec![], vec![]]);
    let output = executor.finish().unwrap();
    assert_eq!(output.result, plain.result);
    assert_eq!(output.state, plain.state);
}

/// The block that a producer builds with its observer's refunds is the block that a verifier
/// accepts with the produced entries.
#[test]
fn produced_block_verifies() {
    const REFUND: u64 = 1_000;
    let txs = [deposit(), call(0), call(1)];
    let (observer, observed) = TestObserver::new(Proposal::Fixed(REFUND));
    let mut producer = executor(OpHardfork::Lagoon, PostExecMode::Produce);
    producer.set_refund_observer(Box::new(observer)).unwrap();
    producer.apply_pre_execution_changes().unwrap();
    for tx in &txs {
        producer.execute_transaction(tx).unwrap();
    }

    // The deposit gets no refund, whatever the observer proposes.
    let entries = producer.take_post_exec_entries();
    assert_eq!(entries, [entry(1, REFUND), entry(2, REFUND)]);
    let events = producer.take_refund_events_by_tx();
    assert_eq!(events.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 1]);
    assert_eq!(events[2][0].claiming_tx_index, 2);
    producer.execute_transaction(&post_exec(entries.clone())).unwrap();
    let produced = producer.finish().unwrap();

    {
        let observed = seen(&observed);
        let kinds: Vec<_> = observed.begun.iter().map(|ctx| (ctx.tx_index, ctx.kind)).collect();
        assert_eq!(
            kinds,
            [
                (0, PostExecTxKind::Deposit),
                (1, PostExecTxKind::Normal),
                (2, PostExecTxKind::Normal)
            ]
        );
        assert_eq!(observed.finished, 3);
        // The fee vaults of the two transactions that pay fees.
        let vaults = [L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT];
        assert_eq!(observed.touches, [vaults, vaults].concat());
        assert!(observed.steps > 0);
        // One checkpoint for each transaction, the post-exec transaction included.
        assert_eq!((observed.checkpoints, observed.reverts), (4, 0));
    }

    let mut verified_txs = txs.to_vec();
    verified_txs.push(post_exec(entries.clone()));
    let verified = run(executor(OpHardfork::Lagoon, verify(entries)), &verified_txs).unwrap();
    assert_eq!(produced.result, verified.result);
    assert_eq!(produced.state, verified.state);
}

/// The observer's refund is a proposal: one above the gas that it saves is clipped, and the
/// reason is reported with the result.
#[test]
fn producer_contains_the_refund_of_its_observer() {
    let (observer, _) = TestObserver::new(Proposal::Fixed(u64::MAX));
    let mut producer = executor(OpHardfork::Lagoon, PostExecMode::Produce);
    producer.set_refund_observer(Box::new(observer)).unwrap();
    producer.apply_pre_execution_changes().unwrap();

    let deposit = producer.execute_transaction_without_commit(&deposit()).unwrap();
    assert_eq!(deposit.refund_correction(), Some(RefundCorrection::IneligibleTransaction));
    assert_eq!(deposit.canonical_gas_used(), deposit.evm_gas_used());
    assert_eq!(deposit.post_exec().map(|deltas| deltas.refund), Some(0));
    producer.commit_transaction(deposit).unwrap();

    let call = producer.execute_transaction_without_commit(&call(0)).unwrap();
    assert_eq!(call.refund_correction(), Some(RefundCorrection::ExceedsGasSpent));
    assert_eq!(call.canonical_gas_used(), call.evm_gas_used());
    producer.commit_transaction(call).unwrap();

    assert!(producer.post_exec_entries().is_empty());

    // A transfer is on its calldata floor, where a refund saves no gas.
    let block = Block { post_exec_mode: PostExecMode::Produce, ..Block::jovian(DEFAULT_GAS_LIMIT) };
    let (mut producer, _) = observing(&block, jovian_db(0), Proposal::Fixed(7));
    let transfer = legacy_call(0, Address::repeat_byte(0x33), 50_000, 0);
    let transfer = producer.execute_transaction_without_commit(&transfer).unwrap();
    assert_eq!(transfer.refund_correction(), Some(RefundCorrection::ExceedsNetSaving));
    assert_eq!(transfer.canonical_gas_used(), transfer.evm_gas_used());
}

/// An inspector of the caller keeps observing while the refund observer is active, comes back
/// as it was installed, and does not change the refunds.
#[test]
fn tracer_and_refund_observer_run_together() {
    const REFUND: u64 = 1_000;
    let txs = [deposit(), call(0), call(1)];
    let run_with = |with_tracer: bool, with_observer: bool| {
        let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Produce);
        let observed = with_observer.then(|| {
            let (observer, seen) = TestObserver::new(Proposal::Fixed(REFUND));
            executor.set_refund_observer(Box::new(observer)).unwrap();
            seen
        });
        if with_tracer {
            executor.evm_mut().set_inspector(Tracer::default());
        }
        executor.apply_pre_execution_changes().unwrap();
        for tx in &txs {
            executor.execute_transaction(tx).unwrap();
        }
        let tracer = executor.evm_mut().clear_inspector_as::<Tracer>();
        let entries = executor.take_post_exec_entries();
        (tracer.map(|tracer| tracer.steps), entries, observed, executor.finish().unwrap())
    };

    let (traced_steps, traced_entries, traced_observed, traced_output) = run_with(true, true);
    let (plain_steps, no_entries, _, _) = run_with(true, false);
    let (no_tracer, entries, observed, output) = run_with(false, true);

    let traced_observed = traced_observed.unwrap().take();
    assert!(traced_steps.is_some_and(|steps| steps > 0));
    assert_eq!(traced_steps, plain_steps);
    assert_eq!(traced_steps, Some(traced_observed.steps));
    assert_eq!(no_tracer, None);
    assert!(no_entries.is_empty());
    assert_eq!(traced_entries, [entry(1, REFUND), entry(2, REFUND)]);
    assert_eq!(traced_entries, entries);
    assert_eq!(traced_observed, observed.unwrap().take());
    assert_eq!(traced_output, output);
}

/// A transaction that is executed and not committed leaves no trace in the block-scoped state of
/// the observer: a declined, an invalid and an uncommitted transaction each revert the observer
/// to its checkpoint.
#[test]
fn uncommitted_transaction_reverts_the_refund_checkpoint() {
    let block = Block::at(OpHardfork::Lagoon, PostExecMode::Produce);
    let (mut producer, observed) = observing(&block, db(), Proposal::Finished);
    producer.apply_pre_execution_changes().unwrap();

    let declined = producer
        .execute_transaction_with_commit_condition(&call(0), |_, _| CommitChanges::No)
        .unwrap();
    assert!(declined.is_none());
    assert_eq!((seen(&observed).checkpoints, seen(&observed).reverts), (1, 1));

    // A nonce that is not the sender's makes the transaction invalid.
    let err = producer.execute_transaction(&call(5)).unwrap_err();
    assert!(matches!(err.as_validation(), Some(BlockValidationError::InvalidTx { .. })));
    assert_eq!((seen(&observed).checkpoints, seen(&observed).reverts), (2, 2));
    // The observer is told of the end of the invalid transaction as well.
    assert_eq!(seen(&observed).finished, 2);

    producer.refund_checkpoint();
    producer.execute_transaction_without_commit(&call(0)).unwrap();
    assert_eq!(seen(&observed).block_finished, 1);
    producer.revert_refund_checkpoint().unwrap();
    assert_eq!(seen(&observed).block_finished, 0);

    producer.execute_transaction(&call(0)).unwrap();
    assert_eq!((seen(&observed).checkpoints, seen(&observed).reverts), (4, 3));
    // The observer proposes the number of transactions that it finished in the block.
    assert_eq!(producer.post_exec_entries(), [entry(0, 1)]);
    assert_eq!(producer.receipts().len(), 1);
}

/// An observer that cannot revert ends the block, whatever happened to the transaction.
#[test]
fn failed_revert_outranks_the_transaction() {
    let (mut observer, _) = TestObserver::new(Proposal::Fixed(1_000));
    observer.revert_error = Some("lost the journal");
    let mut producer = executor(OpHardfork::Lagoon, PostExecMode::Produce);
    producer.set_refund_observer(Box::new(observer)).unwrap();
    producer.apply_pre_execution_changes().unwrap();

    let declined =
        producer.execute_transaction_with_commit_condition(&call(0), |_, _| CommitChanges::No);
    let invalid = producer.execute_transaction(&call(5));

    for err in [declined.unwrap_err(), invalid.unwrap_err()] {
        assert!(!is_invalid_payload_error(&err));
        let revert = RevertToCheckpointError::from_block_execution_error(&err);
        assert_eq!(revert.map(|err| err.reason()), Some("lost the journal"));
    }
}

/// The observer sees every kind of hook: step, call, call end, create, create end and
/// selfdestruct.
#[test]
fn observer_sees_every_hook() {
    let (mut producer, _) = observing(&Block::producer(), observer_db(), Proposal::Hooks);

    producer.execute_transaction(&observer_test_tx()).unwrap();

    assert_eq!(producer.post_exec_entries(), [entry(0, 63)]);
}

/// A faulty refund is dropped, and the block is the one that a verifier without refunds
/// accepts.
#[rstest]
#[case::above_the_gas_spent(observer_test_tx())]
#[case::of_a_deposit(l1_attributes_like_deposit())]
fn faulty_refund_is_dropped_and_the_block_verifies(#[case] tx: Recovered<OpTxEnvelope>) {
    // A refund above any gas for a transaction of a user, and one for a deposit.
    let faulty = Proposal::ByKind { user: u64::MAX, deposit: 1 };
    let (mut producer, observed) = observing(&Block::producer(), observer_db(), faulty);

    producer.execute_transaction(&tx).unwrap();

    assert!(producer.evm_gas_used() > 0);
    assert_eq!(producer.gas_used(), producer.evm_gas_used());
    assert!(producer.post_exec_entries().is_empty());
    // The transaction with the dropped refund is still in the block.
    assert_eq!(seen(&observed).block_finished, 1);
    let produced = producer.finish().unwrap();

    let verifier = Block { post_exec_mode: PostExecMode::Disabled, ..Block::producer() };
    let mut verifier = verifier.executor(observer_db());
    verifier.execute_transaction(&tx).unwrap();
    let verified = verifier.finish().unwrap();
    assert_eq!(verified.result.gas_used, produced.result.gas_used);
    assert_eq!(verified.result.receipts, produced.result.receipts);
}

/// A transaction that fails and is skipped while a producer builds a block, and the probe that
/// the block includes after it: the probe reads the balance of the sender of the failed
/// transaction, which costs it more if that account is cold.
mod skipped_transaction {
    use super::*;

    /// The sender of the failing transaction.
    const LEAK: Address = Address::repeat_byte(0xaa);

    const PROBE_SENDER: Address = Address::repeat_byte(0xbb);

    /// `PUSH20 <LEAK>; BALANCE; POP; STOP`
    const PROBE_CONTRACT: Address = Address::repeat_byte(0xcc);

    /// Block-scoped state that an observer holds before the block.
    const SENTINEL: Address = Address::repeat_byte(0xdd);

    fn db_with_leak_account(leak: AccountInfo) -> InMemoryDB {
        let mut db = jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR);
        db.insert_account_info(&LEAK, leak);
        let funds = U256::from(1_000_000_000_000_000_000u128);
        db.insert_account_info(&PROBE_SENDER, AccountInfo::default().with_balance(funds));
        let mut code = vec![0x73];
        code.extend_from_slice(LEAK.as_slice());
        code.extend_from_slice(&[0x31, 0x50, 0x00]);
        db.insert_account_info(&PROBE_CONTRACT, with_code(code));
        db
    }

    /// The failing transaction has nonce zero, below the nonce of its sender.
    fn nonce_too_low_db() -> InMemoryDB {
        let leak = AccountInfo::default().with_nonce(5).with_balance(U256::from(1_000_000_000u64));
        db_with_leak_account(leak)
    }

    /// The sender of the failing transaction has code, which EIP-3607 rejects.
    fn contract_sender_db() -> InMemoryDB {
        let leak = with_code([0x00]).with_balance(U256::from(1_000_000_000u64));
        db_with_leak_account(leak)
    }

    fn sender_tx(sender: Address, to: Address, gas_limit: u64) -> Recovered<OpTxEnvelope> {
        legacy_from(sender, TxLegacy { gas_limit, to: TxKind::Call(to), ..Default::default() })
    }

    fn failing_tx() -> Recovered<OpTxEnvelope> {
        sender_tx(LEAK, PROBE_SENDER, 50_000)
    }

    fn probe_tx() -> Recovered<OpTxEnvelope> {
        sender_tx(PROBE_SENDER, PROBE_CONTRACT, 200_000)
    }

    /// A block of Lagoon, which enables post-exec refunds.
    fn lagoon_block(post_exec_mode: PostExecMode) -> Block {
        Block { chain_spec: lagoon_hardforks(), post_exec_mode, ..Block::producer() }
    }

    /// The producer skips the failing transaction and includes the probe and the post-exec
    /// transaction. A verifier, which never sees the failing transaction, must get the same
    /// gas.
    #[rstest]
    #[case::nonce_too_low(nonce_too_low_db as fn() -> InMemoryDB)]
    #[case::sender_with_code(contract_sender_db as fn() -> InMemoryDB)]
    fn skipped_transaction_leaves_no_warm_account(#[case] db: fn() -> InMemoryDB) {
        let mut producer = observing(&lagoon_block(PostExecMode::Produce), db(), ONE_GAS).0;
        producer.execute_transaction(&failing_tx()).unwrap_err();
        producer.execute_transaction(&probe_tx()).unwrap();
        let entries = producer.take_post_exec_entries();
        let post_exec = post_exec_at_genesis(entries.clone());
        producer.execute_transaction(&post_exec).unwrap();
        let produced = producer.finish().unwrap();

        let mut verifier = lagoon_block(verify_at_genesis(entries)).executor(db());
        verifier.execute_transaction(&probe_tx()).unwrap();
        verifier.execute_transaction(&post_exec).unwrap();
        let verified = verifier.finish().unwrap();

        assert_eq!(produced.result.gas_used, verified.result.gas_used);
    }

    #[test]
    fn skipped_transaction_does_not_change_the_next_without_refunds() {
        let probe_gas = |with_failing_tx: bool| {
            let mut executor = lagoon_block(PostExecMode::Disabled).executor(nonce_too_low_db());
            if with_failing_tx {
                executor.execute_transaction(&failing_tx()).unwrap_err();
            }
            executor.execute_transaction(&probe_tx()).unwrap().tx_gas_used()
        };

        assert_eq!(probe_gas(true), probe_gas(false));
    }

    /// A producer of a Lagoon block with an observer that holds [`SENTINEL`].
    fn touch_producer(
        db: InMemoryDB,
        journaling: bool,
    ) -> (OpBlockExecutor<'static>, Rc<RefCell<Observed>>) {
        let (mut observer, observed) = TestObserver::new(Proposal::Fixed(0));
        observer.journaling = journaling;
        observed.borrow_mut().touched.insert(SENTINEL);
        let mut producer = lagoon_block(PostExecMode::Produce).executor(db);
        producer.set_refund_observer(Box::new(observer)).unwrap();
        (producer, observed)
    }

    /// The observer's state after a committed probe: the sentinel and the fee vaults.
    fn after_the_probe() -> BTreeSet<Address> {
        BTreeSet::from([SENTINEL, L1_FEE_RECIPIENT, BASE_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT])
    }

    /// A skipped transaction reverts the observer to its checkpoint: the fee vault touches
    /// of the transaction are gone and the state before stays. A committed transaction
    /// keeps its touches.
    #[rstest]
    #[case::nonce_too_low(
        nonce_too_low_db as fn() -> InMemoryDB,
        HandlerError::InvalidNonce { expected: 5, got: 0 }
    )]
    #[case::sender_with_code(
        contract_sender_db as fn() -> InMemoryDB,
        HandlerError::RejectCallerWithCode
    )]
    fn skipped_transaction_leaves_no_touch(
        #[case] db: fn() -> InMemoryDB,
        #[case] expected: HandlerError,
        #[values(false, true)] journaling: bool,
    ) {
        let (mut producer, touched) = touch_producer(db(), journaling);

        let err = producer.execute_transaction(&failing_tx()).unwrap_err();

        assert_eq!(handler_error(&err), &expected);
        assert_eq!(seen(&touched).touched, BTreeSet::from([SENTINEL]));
        producer.execute_transaction(&probe_tx()).unwrap();
        assert_eq!(seen(&touched).touched, after_the_probe());
    }

    #[test]
    fn declined_transaction_leaves_no_touch() {
        let (mut producer, touched) = touch_producer(nonce_too_low_db(), true);

        let declined = producer
            .execute_transaction_with_commit_condition(&probe_tx(), |_, _| CommitChanges::No);

        assert!(declined.unwrap().is_none());
        assert_eq!(seen(&touched).touched, BTreeSet::from([SENTINEL]));
        producer.execute_transaction(&probe_tx()).unwrap();
        assert_eq!(seen(&touched).touched, after_the_probe());
    }
}

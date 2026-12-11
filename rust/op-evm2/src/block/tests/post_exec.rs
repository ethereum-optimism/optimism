//! Tests of the post-exec payload of a block: its verification and the resumption of a
//! block.
use super::*;

#[rstest]
#[case::unconsumed_entry(
    vec![entry(5, 1)],
    vec![deposit(), call(0), post_exec(vec![entry(5, 1)])],
    "1 unconsumed post-exec payload entries for tx indexes [5]"
)]
#[case::missing_post_exec_tx(
    vec![entry(1, 1)],
    vec![deposit(), call(0)],
    "post-exec payload present but block carries no post-exec tx"
)]
#[case::deposit_entry(
    vec![entry(0, 1)],
    vec![deposit()],
    "payload entry targets deposit tx index 0"
)]
#[case::post_exec_entry(
    vec![entry(1, 1)],
    vec![deposit(), post_exec(vec![entry(1, 1)])],
    "payload entry targets post-exec tx index 1"
)]
#[case::refund_above_gas_used(
    vec![entry(1, 10_000_000)],
    vec![deposit(), call(0)],
    "payload refund 10000000 exceeds evm_gas_used"
)]
#[case::other_payload(
    vec![entry(1, 1)],
    vec![deposit(), call(0), post_exec(vec![entry(1, 2)])],
    "post-exec tx payload mismatch at index 2"
)]
#[case::empty_payload(vec![], vec![], "empty post-exec payload gas refund entries")]
fn invalid_post_exec_payload_fails_the_block(
    #[case] entries: Vec<SDMGasEntry>,
    #[case] txs: Vec<Recovered<OpTxEnvelope>>,
    #[case] reason: &str,
) {
    let err = run(executor(OpHardfork::Lagoon, verify(entries)), &txs).unwrap_err();

    assert!(is_invalid_payload_error(&err));
    assert!(invalid_payload_reason(&err).starts_with(reason), "{err}");
}

#[test]
fn post_exec_tx_needs_an_active_mode() {
    let txs = [deposit(), post_exec(vec![entry(0, 1)])];

    let err = run(executor(OpHardfork::Lagoon, PostExecMode::Disabled), &txs).unwrap_err();
    assert_eq!(
        invalid_payload_reason(&err),
        "unexpected post-exec tx at index 1: SDM not active for this block"
    );

    let mode = PostExecMode::Invalid("bad payload".into());
    let err = run(executor(OpHardfork::Lagoon, mode), &[]).unwrap_err();
    assert_eq!(invalid_payload_reason(&err), "bad payload");

    let mode =
        PostExecMode::Verify(build_post_exec_tx(BLOCK_NUMBER + 1, vec![entry(1, 1)]).payload);
    let err = run(executor(OpHardfork::Lagoon, mode), &[]).unwrap_err();
    assert_eq!(
        invalid_payload_reason(&err),
        "payload block number 8 does not match block number 7"
    );
}

#[rstest]
#[case::duplicate(
    vec![entry(3, 10), entry(3, 20)],
    "duplicate post-exec payload entry for tx index 3"
)]
#[case::empty(vec![], "empty post-exec payload gas refund entries")]
#[case::zero_refund(vec![entry(3, 0)], "zero post-exec payload refund for tx index 3")]
#[case::out_of_order(
    vec![entry(3, 10), entry(2, 20)],
    "post-exec payload entries not strictly increasing: tx index 2 follows 3"
)]
fn malformed_payload_fails_before_execution(
    #[case] entries: Vec<SDMGasEntry>,
    #[case] reason: &str,
) {
    let mut executor = Block::verifier(DEFAULT_GAS_LIMIT, entries)
        .executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));

    let err = executor.apply_pre_execution_changes().unwrap_err();

    assert_eq!(invalid_payload_reason(&err), reason);
}

fn verifier_with(entries: Vec<SDMGasEntry>) -> OpBlockExecutor<'static> {
    Block::verifier(DEFAULT_GAS_LIMIT, entries).executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR))
}

#[rstest]
#[case::deposit(0, OpTxType::Deposit, 21_000, "payload entry targets deposit tx index 0")]
#[case::post_exec(4, OpTxType::PostExec, 0, "payload entry targets post-exec tx index 4")]
fn payload_entry_for_a_transaction_without_refunds_is_rejected(
    #[case] tx_index: u64,
    #[case] tx_type: OpTxType,
    #[case] evm_gas_used: u64,
    #[case] reason: &str,
) {
    let verifier = verifier_with(vec![entry(tx_index, 1)]);

    let err = verifier.verifier_refund(tx_index, tx_type, evm_gas_used).unwrap_err();

    assert_eq!(invalid_payload_reason(&err), reason);
}

/// A refund may take the gas of a transaction to zero, and not below.
#[test]
fn payload_refund_is_at_most_the_gas_used() {
    let verifier = verifier_with(vec![entry(2, 50_000)]);

    let err = verifier.verifier_refund(2, OpTxType::Legacy, 40_000).unwrap_err();

    assert_eq!(
        invalid_payload_reason(&err),
        "payload refund 50000 exceeds evm_gas_used 40000 for tx index 2"
    );
    assert_eq!(verifier.verifier_refund(2, OpTxType::Legacy, 50_000).unwrap(), 50_000);
}

/// Every transaction without an entry gets no refund, also a deposit and a post-exec
/// transaction, which every block has.
#[rstest]
fn transaction_without_an_entry_gets_no_refund(
    #[values(OpTxType::Legacy, OpTxType::Deposit, OpTxType::PostExec)] tx_type: OpTxType,
) {
    let verifier = verifier_with(vec![entry(7, 42)]);

    assert_eq!(verifier.verifier_refund(3, tx_type, 21_000).unwrap(), 0);
}

#[test]
fn finish_reports_every_unconsumed_entry() {
    let verifier = verifier_with(vec![entry(2, 7), entry(5, 11)]);

    let Err(err) = verifier.finish() else { panic!("unconsumed entries must fail") };

    assert_eq!(
        invalid_payload_reason(&err),
        "2 unconsumed post-exec payload entries for tx indexes [2, 5]"
    );
}

/// Executes the deposit and the call that the entry `(1, 1)` refunds, and then the post-exec
/// transaction, which the caller declines with the commit condition or by dropping its result.
fn decline_post_exec_tx(dropped: bool) -> (OpBlockExecutor<'static>, Recovered<OpTxEnvelope>) {
    let entries = vec![entry(1, 1)];
    let mut executor = executor(OpHardfork::Lagoon, verify(entries.clone()));
    executor.apply_pre_execution_changes().unwrap();
    executor.execute_transaction(&deposit()).unwrap();
    executor.execute_transaction(&call(0)).unwrap();
    let tx = post_exec(entries);
    if dropped {
        drop(executor.execute_transaction_without_commit(&tx).unwrap());
    } else {
        let declined = executor
            .execute_transaction_with_commit_condition(&tx, |_, _| CommitChanges::No)
            .unwrap();
        assert!(declined.is_none());
    }
    (executor, tx)
}

/// A post-exec transaction that was executed and not committed is not in the block: it can be
/// executed again.
#[rstest]
fn declined_post_exec_tx_can_be_retried(#[values(false, true)] dropped: bool) {
    let (mut executor, tx) = decline_post_exec_tx(dropped);

    executor.execute_transaction(&tx).unwrap();

    executor.finish().unwrap();
}

/// A block whose post-exec transaction was executed and not committed lacks it.
#[rstest]
fn declined_post_exec_tx_is_missing_from_the_block(#[values(false, true)] dropped: bool) {
    let (executor, _) = decline_post_exec_tx(dropped);

    let Err(err) = executor.finish() else { panic!("the block lacks its post-exec tx") };

    assert_eq!(
        invalid_payload_reason(&err),
        "post-exec payload present but block carries no post-exec tx"
    );
}

/// A post-exec transaction executes nothing: its result is a success that uses no gas and changes
/// no state, and an inspector of the caller sees no instruction of it.
#[rstest]
fn post_exec_tx_executes_nothing(#[values(false, true)] traced: bool) {
    let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Produce);
    if traced {
        executor.evm_mut().set_inspector(Tracer::default());
    }
    let tx = post_exec(vec![entry(0, 1)]);

    let output = executor.execute_transaction_without_commit(&tx).unwrap();

    let result = output.result();
    assert!(result.result.status);
    assert_eq!(result.result.tx_gas_used(), 0);
    assert!(result.pending_state.is_empty());
    let tracer = executor.evm_mut().clear_inspector_as::<Tracer>();
    assert_eq!(tracer.map(|tracer| tracer.steps), traced.then_some(0));
}

/// A replay of a block through the EVM alone, as a tracer runs it, does not stop at the post-exec
/// transaction of the block.
#[test]
fn evm_replays_a_post_exec_tx_as_a_no_op() {
    let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Disabled);
    let evm = executor.evm_mut();
    evm.set_inspector(Tracer::default());
    let evm_tx = |tx: Recovered<OpTxEnvelope>| tx.map(OpTx::from);

    let call = evm.transact(&evm_tx(call(0))).unwrap().commit();
    let post_exec = evm.transact(&evm_tx(post_exec(vec![entry(0, 1)]))).unwrap().detach();

    assert!(call.status && post_exec.result.status);
    assert_eq!(post_exec.result.tx_gas_used(), 0);
    assert!(post_exec.pending_state.is_empty());
    // The instructions of the call.
    assert_eq!(evm.clear_inspector_as::<Tracer>().unwrap().steps, 3);
}

/// An executor that resumes a block counts its transactions from the resume point and applies
/// the entries of the payload from there.
#[test]
fn resumed_block_continues_the_payload() {
    const REFUND: u64 = 1_000;
    let entries = vec![entry(1, REFUND), entry(2, REFUND)];
    let mut prefix = executor(OpHardfork::Lagoon, verify(entries.clone()));
    prefix.apply_pre_execution_changes().unwrap();
    prefix.execute_transaction(&deposit()).unwrap();
    prefix.execute_transaction(&call(0)).unwrap();
    let prefix_gas = prefix.gas_used();
    let db = db_after(&prefix.into_state());

    let mut suffix = Block::at(OpHardfork::Lagoon, verify(entries.clone())).executor(db);
    suffix.resume_at_tx_index(2).unwrap();
    suffix.execute_transaction(&call(1)).unwrap();
    suffix.execute_transaction(&post_exec(entries.clone())).unwrap();
    let suffix = suffix.finish().unwrap();

    let mut whole = [deposit(), call(0), call(1)].to_vec();
    whole.push(post_exec(entries.clone()));
    let whole = run(executor(OpHardfork::Lagoon, verify(entries)), &whole).unwrap();
    assert_eq!(prefix_gas + suffix.result.gas_used, whole.result.gas_used);
    assert_eq!(balance(&suffix, SENDER), balance(&whole, SENDER));
}

#[test]
fn resume_checks_the_block_number_of_the_payload() {
    let block = Block {
        post_exec_mode: PostExecMode::Verify(build_post_exec_tx(42, vec![entry(0, 1)]).payload),
        ..Block::jovian(DEFAULT_GAS_LIMIT)
    };
    let mut executor = block.executor(jovian_db(DEFAULT_DA_FOOTPRINT_GAS_SCALAR));

    let err = executor.resume_at_tx_index(1).unwrap_err();

    assert_eq!(
        invalid_payload_reason(&err),
        "payload block number 42 does not match block number 0"
    );
}

#[test]
fn producer_cannot_resume_a_block() {
    let mut producer = executor(OpHardfork::Lagoon, PostExecMode::Produce);

    let err = producer.resume_at_tx_index(1).unwrap_err();

    assert!(err.as_internal().is_some());
    assert!(!is_invalid_payload_error(&err));

    let mode = PostExecMode::Invalid("bad payload".into());
    let err = executor(OpHardfork::Lagoon, mode).resume_at_tx_index(1).unwrap_err();
    assert_eq!(invalid_payload_reason(&err), "bad payload");
}

/// An executor that has committed a transaction cannot take the place of the one that ran the
/// prefix of the block.
#[test]
fn executor_with_transactions_cannot_resume_a_block() {
    let mut executor = executor(OpHardfork::Lagoon, PostExecMode::Disabled);
    executor.apply_pre_execution_changes().unwrap();
    executor.execute_transaction(&call(0)).unwrap();

    let err = executor.resume_at_tx_index(5).unwrap_err();

    assert!(err.as_internal().is_some());
    assert!(!is_invalid_payload_error(&err));
}

//! Runs the executor fixtures on `op-evm2` over the [`TrieDB`](crate::TrieDB).

use crate::{
    BlockBuildingOutcome, StatelessL2Builder,
    test_utils::{
        DiskTrieNodeProvider, ExecutorTestFixture, execute_loaded_fixture, load_test_fixture,
    },
};
use alloy_consensus::TxReceipt;
use alloy_evm::block::BlockExecutionResult;
use alloy_op_evm::{OpEvmFactory, block::OpAlloyReceiptBuilder};
use alloy_op_hardforks::OpHardforks;
use alloy_primitives::Sealable;
use evm2::{
    block::{BlockExecutor, bundle_state},
    evm::Db,
};
use kona_mpt::NoopTrieHinter;
use op_alloy_consensus::{OpReceiptEnvelope, parse_post_exec_payload_from_transactions};
use op_evm2::{
    NextBlockEnvAttributes, OpBlockExecutionCtx, OpBlockExecutor, OpEvmEnv, OpTx, PostExecMode,
    op_precompiles,
};
use revm::database::{BundleAccount, BundleState, states::StorageSlot};
use rstest::rstest;
use std::path::PathBuf;

type AlloyBuilder<'a> = StatelessL2Builder<
    'a,
    DiskTrieNodeProvider,
    NoopTrieHinter,
    OpEvmFactory<alloy_op_evm::OpTx>,
    OpAlloyReceiptBuilder,
>;

/// Builds the block of a fixture with `op-evm2`: the EVM environment and the header come from
/// the same derivation as the `alloy-op-evm` builder, only the execution differs.
fn execute_with_evm2(
    fixture: &ExecutorTestFixture,
    provider: DiskTrieNodeProvider,
) -> BlockBuildingOutcome<OpReceiptEnvelope> {
    let ExecutorTestFixture { rollup_config, parent_header, executing_payload: attrs, .. } =
        fixture;
    let mut builder = AlloyBuilder::new(
        rollup_config,
        OpEvmFactory::default(),
        OpAlloyReceiptBuilder::default(),
        provider,
        NoopTrieHinter,
        parent_header.clone().seal_slow(),
    );

    let parent = builder.trie_db.parent_block_header().clone();
    let timestamp = attrs.payload_attributes.timestamp;
    let (base_fee_params, min_base_fee) =
        AlloyBuilder::active_base_fee_params(rollup_config, &parent, timestamp).unwrap();
    let revm_env = builder.evm_env(&parent, attrs, &base_fee_params, min_base_fee).unwrap();
    let block_env = revm_env.block_env().clone();
    let env = OpEvmEnv::for_next_block(
        parent.inner(),
        NextBlockEnvAttributes {
            timestamp,
            suggested_fee_recipient: attrs.payload_attributes.suggested_fee_recipient,
            prev_randao: attrs.payload_attributes.prev_randao,
            gas_limit: attrs.gas_limit.expect("the payload has a gas limit"),
        },
        block_env.basefee,
        rollup_config,
        rollup_config.l2_chain_id.id(),
    );

    let transactions = attrs
        .recovered_transactions()
        .collect::<Result<Vec<_>, _>>()
        .expect("the transactions recover");
    let post_exec_mode = parse_post_exec_payload_from_transactions(
        transactions.iter().map(|tx| tx.inner()),
        parent.number + 1,
        rollup_config.is_sdm_active(timestamp),
    )
    .expect("the post-exec payload is valid")
    .map(|parsed| PostExecMode::Verify(parsed.payload))
    .unwrap_or_default();
    let ctx = OpBlockExecutionCtx {
        parent_hash: parent.seal(),
        no_user_tx_activation_block: rollup_config
            .is_no_user_tx_activation_block(parent.timestamp, timestamp),
        parent_beacon_block_root: attrs.payload_attributes.parent_beacon_block_root,
        extra_data: Default::default(),
        post_exec_mode,
    };

    let evm = env.into_evm::<OpTx, _>(Db::new(&mut builder.trie_db), op_precompiles);
    let mut executor = OpBlockExecutor::new(evm, ctx, rollup_config);
    executor.apply_pre_execution_changes().expect("the pre-execution changes apply");
    for (index, tx) in transactions.iter().enumerate() {
        executor
            .execute_transaction(tx)
            .unwrap_or_else(|err| panic!("transaction {index} executes: {err}"));
    }
    let output = executor.finish().expect("the block finishes");

    let result = BlockExecutionResult {
        receipts: output
            .result
            .receipts
            .into_iter()
            .map(|receipt| receipt.into_with_bloom().into())
            .collect(),
        requests: output.result.requests,
        gas_used: output.result.gas_used,
        blob_gas_used: output.result.blob_gas_used,
    };
    let header = builder
        .seal_block(attrs, parent.seal(), &block_env, &result, revm_bundle(&output.state))
        .expect("the block seals");
    BlockBuildingOutcome { header, execution_result: result }
}

/// Converts the account changes of an evm2 bundle, the part of it that
/// [`TrieDB::state_root`](crate::TrieDB::state_root) reads.
fn revm_bundle(bundle: &bundle_state::BundleState) -> BundleState {
    let state = bundle
        .state
        .iter()
        .map(|(address, account)| {
            let storage = account
                .storage
                .iter()
                .map(|(slot, value)| {
                    let value = StorageSlot::new_changed(
                        value.previous_or_original_value,
                        value.present_value,
                    );
                    (*slot, value)
                })
                .collect();
            let account = BundleAccount::new(
                account.original_info.as_ref().map(revm_account_info),
                account.info.as_ref().map(revm_account_info),
                storage,
                revm_account_status(account.status),
            );
            (*address, account)
        })
        .collect();
    BundleState { state, ..Default::default() }
}

fn revm_account_info(info: &evm2::evm::AccountInfo) -> revm::state::AccountInfo {
    revm::state::AccountInfo {
        balance: info.balance,
        nonce: info.nonce,
        code_hash: info.code_hash,
        ..Default::default()
    }
}

const fn revm_account_status(status: bundle_state::AccountStatus) -> revm::database::AccountStatus {
    use bundle_state::AccountStatus as S;
    use revm::database::AccountStatus as R;
    match status {
        S::LoadedNotExisting => R::LoadedNotExisting,
        S::Loaded => R::Loaded,
        S::LoadedEmptyEIP161 => R::LoadedEmptyEIP161,
        S::InMemoryChange => R::InMemoryChange,
        S::Changed => R::Changed,
        S::Destroyed => R::Destroyed,
        S::DestroyedChanged => R::DestroyedChanged,
        S::DestroyedAgain => R::DestroyedAgain,
    }
}

/// `op-evm2` on the [`TrieDB`](crate::TrieDB) reproduces the recorded block of every fixture,
/// with the receipts of the `alloy-op-evm` builder.
#[rstest]
#[tokio::test]
async fn evm2_reproduces_the_fixture_block(
    #[base_dir = "./testdata"]
    #[files("*.tar.gz")]
    path: PathBuf,
) {
    let loaded = load_test_fixture(path).await;
    let expected_block_hash = loaded.fixture.expected_block_hash;
    let outcome = execute_with_evm2(&loaded.fixture, loaded.provider.clone());
    let expected = execute_loaded_fixture(loaded, None).unwrap();

    let receipts = &outcome.execution_result.receipts;
    let expected_receipts = &expected.execution_result.receipts;
    assert_eq!(receipts.len(), expected_receipts.len(), "receipt count");
    for (index, (receipt, expected)) in receipts.iter().zip(expected_receipts).enumerate() {
        assert_eq!(receipt, expected, "receipt of transaction {index}");
    }
    assert_eq!(outcome.header.inner(), expected.header.inner());
    assert_eq!(outcome.header.hash(), expected_block_hash);
}

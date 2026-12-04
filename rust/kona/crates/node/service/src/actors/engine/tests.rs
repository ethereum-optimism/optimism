use super::{EngineActor, QueuedEngineDerivationClient};
use crate::{DerivationActorRequest, NodeActor};
use alloy_primitives::B256;
use alloy_rpc_types_engine::{ForkchoiceUpdated, PayloadStatus, PayloadStatusEnum};
use kona_engine::{
    Engine, EngineActorRequest, EngineState, EngineSyncStateUpdate, FinalizeBlockId, NoopBlockSink,
    test_utils::{TestAttributesBuilder, source_safe_heads, test_engine_client},
};
use kona_genesis::RollupConfig;
use kona_protocol::{BlockInfo, L2BlockInfo};
use kona_rpc::{AdminApiServer, AdminRpc};
use std::sync::Arc;
use tokio::{
    sync::mpsc,
    time::{self, Duration},
};

/// Deterministic INVALID responses must discard the failed work and reset derivation, so a
/// later safe signal can advance the chain. Cover both a rebuild and a head-only FCU rejection.
#[rstest::rstest]
#[case::build_pre_holocene(true, false)]
#[case::build_holocene(true, true)]
#[case::synchronize(false, true)]
#[tokio::test(start_paused = true)]
async fn invalid_forkchoice_resets_and_resumes(#[case] rebuild: bool, #[case] holocene: bool) {
    let block: <op_alloy_network::Optimism as alloy_provider::Network>::BlockResponse =
        Default::default();
    let mut config = RollupConfig::default();
    config.genesis.l2.hash = block.header.inner.hash_slow();
    config.genesis.l1.hash = alloy_consensus::Header::default().hash_slow();
    config.hardforks.ecotone_time = Some(0);
    config.hardforks.holocene_time = holocene.then_some(0);
    let genesis =
        L2BlockInfo::from_block_and_genesis(&block.clone().into_consensus(), &config.genesis)
            .unwrap();
    let config = Arc::new(config);
    let (client, l1, l2) = test_engine_client(config.clone());
    let client = Arc::new(client);
    let rejected_number = if rebuild { "0xa" } else { "0x1" };
    l2.expect_params("eth_getBlockByNumber", serde_json::json!([rejected_number, true]), &block);
    l2.expect(
        "engine_forkchoiceUpdatedV3",
        ForkchoiceUpdated::new(PayloadStatus::from_status(PayloadStatusEnum::Invalid {
            validation_error: "invalid unsafe chain".into(),
        })),
    );
    // Derived attributes build on the local-safe head, which the rebuild case puts on the
    // rejected branch.
    let local_safe = if rebuild { l2_block(9) } else { genesis };
    let state = EngineState {
        sync_state: EngineState::default().sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(l2_block(10)),
            local_safe_head: Some(local_safe),
            safe_head: Some(genesis),
            finalized_head: Some(genesis),
        }),
        el_sync_finished: true,
        ..Default::default()
    };
    let (derivation_tx, mut derivation_rx) = mpsc::channel(8);
    let derivation = QueuedEngineDerivationClient { derivation_actor_request_tx: derivation_tx };
    let (requests, request_rx) = mpsc::channel(8);
    let (state_tx, mut state_rx) = tokio::sync::watch::channel(state);
    let mut actor = EngineActor::new(
        client.clone(),
        config,
        derivation,
        Engine::new(state, state_tx),
        None,
        request_rx,
        Arc::new(NoopBlockSink),
    );
    let signal = if rebuild {
        // The queued attributes still build on the rejected branch. Reset must reload the
        // canonical EL head instead of retrying this parent with different transactions.
        TestAttributesBuilder::new()
            .with_parent(l2_block(9))
            .with_transactions(vec![alloy_primitives::Bytes::from_static(&[0x02])])
            .build()
            .into()
    } else {
        source_safe_heads(l2_block(1), l2_block(1))
    };
    requests.send(EngineActorRequest::ProcessSafeL2Signal(signal)).await.unwrap();
    actor.step().await.unwrap();
    actor.step().await.unwrap();
    assert_eq!(state_rx.borrow().sync_state.safe_head(), genesis);

    for tag in ["finalized", "safe", "latest"] {
        l2.expect_params("eth_getBlockByNumber", serde_json::json!([tag, true]), &block);
    }
    // The L1 genesis, the L2 genesis's origin, is canonical and is also the L1 head.
    let mut l1_genesis = alloy_rpc_types_eth::Block::<alloy_rpc_types_eth::Transaction>::default();
    l1_genesis.header.hash = l1_genesis.header.inner.hash_slow();
    for number in ["latest", "0x0"] {
        l1.expect_params("eth_getBlockByNumber", serde_json::json!([number, false]), &l1_genesis);
    }
    l2.expect(
        "engine_forkchoiceUpdatedV3",
        ForkchoiceUpdated::new(PayloadStatus::from_status(PayloadStatusEnum::Valid)),
    );
    l2.expect(
        "engine_forkchoiceUpdatedV3",
        ForkchoiceUpdated::new(PayloadStatus::from_status(PayloadStatusEnum::Valid)),
    );
    let recovered = l2_block(2);
    requests
        .send(EngineActorRequest::ProcessSafeL2Signal(source_safe_heads(recovered, recovered)))
        .await
        .unwrap();
    actor.step().await.unwrap();
    assert_eq!(state_rx.borrow().sync_state.unsafe_head(), genesis, "publish the reset head");
    assert_eq!(state_rx.borrow().sync_state.safe_head(), genesis);
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        loop {
            actor.step().await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), crate::EngineError>(())
    });
    time::timeout(Duration::from_secs(1), async {
        loop {
            if let DerivationActorRequest::ProcessEngineSignalRequest(signal) =
                derivation_rx.recv().await.unwrap()
            {
                let kona_derive::Signal::Reset(reset) = *signal else {
                    panic!("expected derivation reset");
                };
                assert_eq!(reset.l2_safe_head, genesis);
                break;
            }
        }
        while state_rx.borrow_and_update().sync_state.safe_head() != recovered {
            state_rx.changed().await.unwrap();
        }
        let DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(confirmed) =
            derivation_rx.recv().await.unwrap()
        else {
            panic!("expected confirmation of the recovered block");
        };
        assert_eq!(*confirmed, recovered, "reset must not send a separate stale confirmation");
    })
    .await
    .expect("derivation must reset and safe processing must resume");
    // The scripted RPC sequence allows only the rejected FCU, reset FCU and recovered
    // FCU. Retrying the invalid task or building a replacement would fail the expectations.
    l1.assert_finished();
    l2.assert_finished();
    tasks.abort_all();
}

/// How the first reset attempt fails.
#[derive(Debug, Clone, Copy)]
enum ResetFailure {
    /// The L1 RPC fails.
    L1Error,
    /// The L2 execution layer's RPC fails.
    L2Error,
    /// The L2 execution layer has no `latest` block, as after a restart that lost its blocks.
    L2MissingBlock,
}

/// L1 and L2 outages, and an execution layer that lost its blocks, during a reset must retain the
/// original request and finish it after recovery, without a new reset request or L1 head to wake
/// the actor.
#[rstest::rstest]
#[case(ResetFailure::L1Error, Duration::ZERO)]
#[case(ResetFailure::L2Error, Duration::ZERO)]
#[case(ResetFailure::L2Error, Duration::from_secs(4))]
#[case(ResetFailure::L2MissingBlock, Duration::ZERO)]
#[tokio::test(start_paused = true)]
async fn admin_reset_recovers_and_completes_original_request(
    #[case] failure: ResetFailure,
    #[case] read_delay: Duration,
) {
    let block: <op_alloy_network::Optimism as alloy_provider::Network>::BlockResponse =
        Default::default();
    let mut config = RollupConfig::default();
    config.genesis.l2.hash = block.header.inner.hash_slow();
    config.genesis.l1.hash = alloy_consensus::Header::default().hash_slow();
    let config = Arc::new(config);
    let (client, l1, l2) = test_engine_client(config.clone());
    let client = Arc::new(client);
    match failure {
        ResetFailure::L1Error => {
            for tag in ["finalized", "safe", "latest"] {
                l2.expect_params("eth_getBlockByNumber", serde_json::json!([tag, true]), &block);
            }
            l1.expect_error("eth_getBlockByNumber");
        }
        ResetFailure::L2Error => l2.expect_error("eth_getBlockByNumber"),
        ResetFailure::L2MissingBlock => {
            for tag in ["finalized", "safe"] {
                l2.expect_params("eth_getBlockByNumber", serde_json::json!([tag, true]), &block);
            }
            l2.expect_params(
                "eth_getBlockByNumber",
                serde_json::json!(["latest", true]),
                None::<<op_alloy_network::Optimism as alloy_provider::Network>::BlockResponse>,
            );
        }
    }
    let (derivation_tx, mut derivation_rx) = mpsc::channel(1);
    // Derivation waits for the reset reply and cannot drain its full queue until then.
    derivation_tx
        .send(DerivationActorRequest::ProcessL1HeadUpdateRequest(Box::default()))
        .await
        .unwrap();
    let derivation = QueuedEngineDerivationClient { derivation_actor_request_tx: derivation_tx };
    let (requests, request_rx) = mpsc::channel(8);
    let (state_tx, state_rx) = tokio::sync::watch::channel(EngineState::default());
    let (unsafe_head_tx, unsafe_head_rx) =
        tokio::sync::watch::channel(kona_protocol::L2BlockInfo::default());
    let mut actor = EngineActor::new(
        client,
        config,
        derivation,
        Engine::new(EngineState::default(), state_tx),
        Some(unsafe_head_tx),
        request_rx,
        Arc::new(NoopBlockSink),
    );
    // Validators have no sequencer; admin reset goes directly to the engine.
    let rpc = AdminRpc::new(None, requests, mpsc::channel(1).0);
    let reset = tokio::spawn(async move { rpc.admin_reset_derivation_pipeline().await });
    actor.step().await.unwrap(); // retain the reset
    actor.step().await.unwrap(); // failed attempt, then wait for backoff
    assert!(!reset.is_finished());
    for _ in 0..3 {
        l2.expect_with_delay("eth_getBlockByNumber", &block, read_delay);
    }
    // The L1 genesis, the L2 genesis's origin, is canonical and is also the L1 head.
    let mut l1_genesis = alloy_rpc_types_eth::Block::<alloy_rpc_types_eth::Transaction>::default();
    l1_genesis.header.hash = l1_genesis.header.inner.hash_slow();
    for number in ["latest", "0x0"] {
        l1.expect_params("eth_getBlockByNumber", serde_json::json!([number, false]), &l1_genesis);
    }
    l2.expect(
        "engine_forkchoiceUpdatedV3",
        ForkchoiceUpdated::new(PayloadStatus::from_status(PayloadStatusEnum::Valid)),
    );
    // A step performs recovery and then waits for another message; the response arrives first.
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        loop {
            actor.step().await?;
        }
        #[allow(unreachable_code)]
        Ok::<(), crate::EngineError>(())
    });
    time::timeout(Duration::from_secs(20), reset).await.unwrap().unwrap().unwrap();
    // Reset acknowledgement must make the recovered heads visible to RPC readers, even
    // when stopped sequencing leaves the engine task queue empty.
    let published = *state_rx.borrow();
    for head in [
        published.sync_state.unsafe_head(),
        published.sync_state.local_safe_head(),
        published.sync_state.safe_head(),
        published.sync_state.finalized_head(),
    ] {
        assert_eq!(head.hash(), block.header.inner.hash_slow());
    }
    assert_eq!(unsafe_head_rx.borrow().hash(), block.header.inner.hash_slow());
    assert!(matches!(
        derivation_rx.recv().await.unwrap(),
        DerivationActorRequest::ProcessL1HeadUpdateRequest(_)
    ));
    let DerivationActorRequest::ProcessEngineSignalRequest(signal) =
        derivation_rx.recv().await.unwrap()
    else {
        panic!("expected reset signal carrying the recovered safe head");
    };
    assert!(matches!(*signal, kona_derive::Signal::Reset(reset)
        if reset.l2_safe_head == published.sync_state.local_safe_head()));
    assert!(matches!(
        derivation_rx.recv().await.unwrap(),
        DerivationActorRequest::ProcessEngineSyncCompletionRequest(_)
    ));
    assert!(
        derivation_rx.try_recv().is_err(),
        "reset must not send a separate safe-head acknowledgement"
    );
    tasks.abort_all();
    l1.assert_finished();
    l2.assert_finished();
}

fn l2_block(number: u64) -> L2BlockInfo {
    L2BlockInfo {
        block_info: BlockInfo {
            hash: B256::with_last_byte(number as u8),
            number,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Derivation must be handed the local-safe head, not the safe head, on both the safe head
/// update and the sync completion. The two differ here so a label mix-up cannot pass.
#[tokio::test(start_paused = true)]
async fn derivation_is_handed_the_local_safe_head() {
    let local_safe_head = l2_block(30);
    let safe_head = l2_block(20);
    let config = Arc::new(RollupConfig::default());
    let (client, _l1, _l2) = test_engine_client(config.clone());
    let client = Arc::new(client);
    let state = EngineState {
        sync_state: EngineState::default().sync_state.apply_update(EngineSyncStateUpdate {
            unsafe_head: Some(l2_block(40)),
            local_safe_head: Some(local_safe_head),
            safe_head: Some(safe_head),
            finalized_head: Some(l2_block(10)),
        }),
        el_sync_finished: true,
        ..Default::default()
    };
    let (derivation_tx, mut derivation_rx) = mpsc::channel(8);
    let derivation = QueuedEngineDerivationClient { derivation_actor_request_tx: derivation_tx };
    let (requests, request_rx) = mpsc::channel(8);
    let (state_tx, _state_rx) = tokio::sync::watch::channel(state);
    let mut actor = EngineActor::new(
        client,
        config,
        derivation,
        Engine::new(state, state_tx),
        None,
        request_rx,
        Arc::new(NoopBlockSink),
    );
    // Any request lets the step return once the drain has notified derivation.
    requests
        .send(EngineActorRequest::ProcessFinalizedL2Block(Box::new(FinalizeBlockId::ByNumber(10))))
        .await
        .unwrap();

    actor.step().await.unwrap();

    let Some(DerivationActorRequest::ProcessEngineSafeHeadUpdateRequest(sent)) =
        derivation_rx.recv().await
    else {
        panic!("expected a safe head update first");
    };
    assert_eq!(*sent, local_safe_head);
    let Some(DerivationActorRequest::ProcessEngineSyncCompletionRequest(sent)) =
        derivation_rx.recv().await
    else {
        panic!("expected the sync completion second");
    };
    assert_eq!(*sent, local_safe_head);
}

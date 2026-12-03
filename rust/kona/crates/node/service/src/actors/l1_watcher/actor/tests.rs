use super::*;
use crate::{DerivationActorRequest, QueuedL1WatcherDerivationClient};
use alloy_json_rpc::{RequestPacket, Response, ResponsePacket, ResponsePayload};
use alloy_primitives::{Address, B256, U256};
use alloy_provider::RootProvider;
use alloy_rpc_client::ClientBuilder;
use alloy_transport::{TransportError, TransportErrorKind};
use kona_genesis::RollupConfig;
use kona_providers_alloy::AlloyChainProvider;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    sync::{Notify, mpsc},
    time::{self, Duration},
};
use tokio_stream::wrappers::ReceiverStream;

#[derive(Debug, Default)]
struct RpcState {
    fail: AtomicBool,
    stall: AtomicBool,
    started: Notify,
    release: Notify,
    cancelled: Notify,
}

fn provider(state: Arc<RpcState>) -> AlloyChainProvider {
    let transport = tower::service_fn(
        move |request: RequestPacket| -> alloy_transport::TransportFut<'static> {
            let state = state.clone();
            Box::pin(async move {
                let RequestPacket::Single(request) = request else { panic!("unexpected batch") };
                let params: serde_json::Value =
                    serde_json::from_str(request.params().unwrap().get()).unwrap();
                let result = match request.method() {
                    "eth_getStorageAt" => {
                        let address: Address = serde_json::from_value(params[0].clone()).unwrap();
                        let hash: B256 =
                            serde_json::from_value(params[2]["blockHash"].clone()).unwrap();
                        assert_eq!(params[2]["requireCanonical"], true);
                        if address == Address::ZERO {
                            state.started.notify_one();
                            if state.stall.load(Ordering::SeqCst) {
                                struct OnDrop<'a>(&'a Notify);
                                impl Drop for OnDrop<'_> {
                                    fn drop(&mut self) {
                                        self.0.notify_one();
                                    }
                                }
                                let _on_drop = OnDrop(&state.cancelled);
                                state.release.notified().await;
                            }
                            if state.fail.load(Ordering::SeqCst) {
                                return Err(TransportErrorKind::custom_str("L1 unavailable"));
                            }
                        }
                        let signer = Address::repeat_byte(hash[0] + address[0]);
                        serde_json::to_string(&U256::from_be_slice(signer.as_slice())).unwrap()
                    }
                    method => panic!("unexpected RPC {method}"),
                };
                Ok::<_, TransportError>(ResponsePacket::Single(Response {
                    id: request.id().clone(),
                    payload: ResponsePayload::Success(
                        serde_json::value::RawValue::from_string(result).unwrap(),
                    ),
                }))
            })
        },
    );
    // Bound requests as production's L1 transport does, so a stalled read fails and is retried.
    let rpc = RootProvider::new(
        ClientBuilder::default()
            .layer(tower::util::MapFutureLayer::new(|request| {
                kona_sources::rpc::with_deadline(kona_sources::rpc::TIMEOUT, request)
            }))
            .transport(transport, false),
    );
    kona_engine::test_utils::trusted_l1_provider(rpc)
}

struct ChainHandles {
    signer: watch::Receiver<Address>,
    derivation: mpsc::Receiver<DerivationActorRequest>,
}
impl ChainHandles {
    /// Waits for the next signer the watcher publishes for this chain.
    async fn next_signer(&mut self) -> Address {
        self.signer.changed().await.unwrap();
        *self.signer.borrow_and_update()
    }
}
struct Harness {
    heads: mpsc::Sender<BlockInfo>,
    safe: mpsc::Sender<BlockInfo>,
    finalized: mpsc::Sender<BlockInfo>,
    /// The latest head, safe and finalized blocks the watcher publishes.
    published: [watch::Receiver<Option<BlockInfo>>; 3],
    chains: Vec<ChainHandles>,
    tasks: JoinSet<Result<(), L1WatcherActorError<BlockInfo>>>,
    rpc: Arc<RpcState>,
}
fn head(number: u64) -> BlockInfo {
    BlockInfo::new(B256::repeat_byte(number as u8), number, B256::ZERO, number * 12)
}
impl Harness {
    fn new(count: u8) -> Self {
        let rpc = Arc::new(RpcState::default());
        let mut configs = Vec::new();
        let mut chains = Vec::new();
        for index in 0..count {
            let (signer_tx, signer) = watch::channel(Address::ZERO);
            let (derivation_tx, derivation) = mpsc::channel(1);
            configs.push(L1WatcherChain::new(
                Arc::new(RollupConfig {
                    l2_chain_id: u64::from(index).into(),
                    l1_system_config_address: Address::repeat_byte(index),
                    ..Default::default()
                }),
                QueuedL1WatcherDerivationClient { derivation_actor_request_tx: derivation_tx },
                signer_tx,
            ));
            chains.push(ChainHandles { signer, derivation });
        }
        let feed = || {
            let (blocks_tx, blocks) = mpsc::channel(4);
            let (latest, published) = watch::channel(None);
            (blocks_tx, published, L1Feed { blocks: ReceiverStream::new(blocks), latest })
        };
        let (heads, head_published, head_feed) = feed();
        let (safe, safe_published, safe_feed) = feed();
        let (finalized, finalized_published, finalized_feed) = feed();
        let mut actor = L1WatcherActor::new(
            provider(rpc.clone()),
            head_feed,
            safe_feed,
            finalized_feed,
            configs,
        );
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            loop {
                actor.step().await?;
            }
            #[allow(unreachable_code)]
            Ok(())
        });
        Self {
            heads,
            safe,
            finalized,
            published: [head_published, safe_published, finalized_published],
            chains,
            tasks,
            rpc,
        }
    }

    async fn send_head_and_receive(&mut self, block: BlockInfo, chain: usize) {
        self.heads.send(block).await.unwrap();
        match time::timeout(Duration::from_secs(1), self.chains[chain].derivation.recv())
            .await
            .unwrap()
            .unwrap()
        {
            DerivationActorRequest::ProcessL1HeadUpdateRequest(received) => {
                assert_eq!(*received, block)
            }
            other => panic!("unexpected request {other:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn slow_chain_does_not_block_subsequent_heads_or_finality() {
    let mut h = Harness::new(2);
    // Chain 0's derivation queue fills. Healthy chain 1 still receives later heads.
    for number in 1..=5 {
        h.send_head_and_receive(head(number), 1).await;
        assert_eq!(h.chains[1].next_signer().await, Address::repeat_byte(number as u8 + 1));
    }
    h.finalized.send(head(4)).await.unwrap();
    assert!(
        matches!(h.chains[1].derivation.recv().await.unwrap(), DerivationActorRequest::ProcessFinalizedL1Block(block) if *block == head(4))
    );
    // When it resumes, the slow chain eventually receives the latest observation.
    time::timeout(Duration::from_secs(1), async {
        loop {
            if matches!(h.chains[0].derivation.recv().await.unwrap(), DerivationActorRequest::ProcessL1HeadUpdateRequest(block) if *block == head(5)) { break; }
        }
    }).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stalled_rpc_is_isolated_and_retried_without_a_new_head() {
    let mut h = Harness::new(2);
    h.rpc.stall.store(true, Ordering::SeqCst);
    h.send_head_and_receive(head(7), 1).await;
    h.rpc.started.notified().await;
    assert_eq!(h.chains[1].next_signer().await, Address::repeat_byte(8));
    h.send_head_and_receive(head(8), 1).await;
    assert_eq!(h.chains[1].next_signer().await, Address::repeat_byte(9));
    h.rpc.stall.store(false, Ordering::SeqCst);
    time::advance(Duration::from_secs(10)).await;
    assert_eq!(
        time::timeout(Duration::from_secs(1), h.chains[0].next_signer()).await.unwrap(),
        Address::repeat_byte(8)
    );
}

#[tokio::test(start_paused = true)]
async fn failed_snapshot_recovers_and_same_height_reorg_restores_signer() {
    let mut h = Harness::new(1);
    h.rpc.fail.store(true, Ordering::SeqCst);
    h.send_head_and_receive(head(7), 0).await;
    h.rpc.started.notified().await;
    assert!(!h.chains[0].signer.has_changed().unwrap());
    h.rpc.fail.store(false, Ordering::SeqCst);
    time::advance(Duration::from_secs(10)).await;
    assert_eq!(h.chains[0].next_signer().await, Address::repeat_byte(7));
    let mut reorg = head(7);
    reorg.hash = B256::repeat_byte(3);
    h.send_head_and_receive(reorg, 0).await;
    assert_eq!(h.chains[0].next_signer().await, Address::repeat_byte(3));
}

#[tokio::test(start_paused = true)]
async fn detaching_every_chain_stops_the_watcher() {
    let mut h = Harness::new(2);
    for chain in &mut h.chains {
        chain.derivation.close();
    }
    h.heads.send(head(1)).await.unwrap();
    assert!(h.tasks.join_next().await.unwrap().unwrap().is_err());
}

/// The RPC serves the L1 part of `optimism_syncStatus` from what the watcher publishes, so
/// publishing must not wait on in-flight L1 reads.
#[tokio::test(start_paused = true)]
async fn publishes_head_safe_and_finalized_while_l1_reads_stall() {
    let mut h = Harness::new(1);
    h.rpc.stall.store(true, Ordering::SeqCst);
    h.send_head_and_receive(head(9), 0).await;
    h.rpc.started.notified().await;
    h.safe.send(head(8)).await.unwrap();
    h.finalized.send(head(7)).await.unwrap();

    let [head_l1, safe_l1, finalized_l1] = &mut h.published;
    time::timeout(Duration::from_secs(1), async {
        safe_l1.wait_for(Option::is_some).await.unwrap();
        finalized_l1.wait_for(Option::is_some).await.unwrap();
    })
    .await
    .expect("published blocks waited on L1");
    let config = Arc::new(RollupConfig::default());
    let (engine, _l1, _l2) = kona_engine::test_utils::test_engine_client(config.clone());
    let rpc = kona_rpc::RollupRpc::new(
        "test".to_owned(),
        config,
        None,
        watch::channel(kona_engine::EngineState::default()).1,
        engine.query_client(),
        kona_rpc::L1StateReceiver {
            current_l1: watch::channel(None).1,
            head_l1: head_l1.clone(),
            safe_l1: safe_l1.clone(),
            finalized_l1: finalized_l1.clone(),
        },
        None,
    );
    let status = kona_rpc::RollupNodeApiServer::op_sync_status(&rpc).await.unwrap();
    assert_eq!([status.head_l1, status.safe_l1, status.finalized_l1], [head(9), head(8), head(7)]);
}

#[tokio::test(start_paused = true)]
async fn obsolete_in_flight_snapshot_cannot_overwrite_new_head() {
    let mut h = Harness::new(1);
    h.rpc.stall.store(true, Ordering::SeqCst);
    h.send_head_and_receive(head(7), 0).await;
    h.rpc.started.notified().await;
    h.send_head_and_receive(head(8), 0).await;
    h.rpc.stall.store(false, Ordering::SeqCst);
    h.rpc.release.notify_one();
    assert_eq!(h.chains[0].next_signer().await, Address::repeat_byte(8));
}

#[tokio::test(start_paused = true)]
async fn closed_derivation_receiver_detaches_only_that_chain() {
    let mut h = Harness::new(2);
    h.chains[0].derivation.close();
    for number in 1..=3 {
        h.send_head_and_receive(head(number), 1).await;
        assert_eq!(h.chains[1].next_signer().await, Address::repeat_byte(number as u8 + 1));
    }
}

#[tokio::test(start_paused = true)]
async fn unchanged_signer_does_not_notify_subscribers() {
    let mut h = Harness::new(1);
    h.send_head_and_receive(head(1), 0).await;
    h.rpc.started.notified().await;
    assert_eq!(h.chains[0].next_signer().await, Address::repeat_byte(1));
    // A later head whose state holds the same signer is read, but publishes nothing.
    let mut same_signer = head(2);
    same_signer.hash = B256::repeat_byte(1);
    h.send_head_and_receive(same_signer, 0).await;
    h.rpc.started.notified().await;
    time::sleep(Duration::from_millis(10)).await;
    assert!(!h.chains[0].signer.has_changed().unwrap());
}

#[tokio::test(start_paused = true)]
async fn watcher_shutdown_cancels_outstanding_chain_rpc() {
    let mut h = Harness::new(1);
    h.rpc.stall.store(true, Ordering::SeqCst);
    h.send_head_and_receive(head(1), 0).await;
    h.rpc.started.notified().await;
    h.tasks.abort_all();
    assert!(h.tasks.join_next().await.unwrap().unwrap_err().is_cancelled());
    time::timeout(Duration::from_secs(1), h.rpc.cancelled.notified()).await.unwrap();
}

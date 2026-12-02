//! Tests for the [`AuthorityActor`].

use super::{AuthorityActor, actor::UNDO_TIMEOUT};
use crate::NodeActor;
use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use async_trait::async_trait;
use jsonrpsee::{
    core::RpcResult,
    http_client::{HttpClient, HttpClientBuilder},
    server::{Server, ServerHandle},
};
use kona_engine::{EngineActorRequest, EngineState, VerifierHead, VerifierStatus};
use kona_genesis::RollupConfig;
use kona_rpc::InteropAuthorityApiServer;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time,
};

const EPOCH: B256 = B256::repeat_byte(0xe1);

/// An authority answering a fixed status, recording the height denied blocks were asked from.
struct FixedAuthority {
    status: VerifierStatus,
    denied_from: Arc<Mutex<Option<u64>>>,
}

#[async_trait]
impl InteropAuthorityApiServer for FixedAuthority {
    async fn chain_status(&self, _chain_id: u64, denied_from: u64) -> RpcResult<VerifierStatus> {
        *self.denied_from.lock().unwrap() = Some(denied_from);
        Ok(self.status.clone())
    }
}

fn status(heads: bool) -> VerifierStatus {
    let head = |number: u64| VerifierHead::Verified {
        block: BlockNumHash { number, hash: B256::repeat_byte(number as u8) },
        timestamp: 2 * number,
        l1: BlockNumHash { number: 3, hash: B256::repeat_byte(3) },
    };
    VerifierStatus {
        epoch: EPOCH,
        verified: heads.then(|| head(9)),
        finalized: heads.then(|| head(4)),
        denied: vec![BlockNumHash { number: 11, hash: B256::repeat_byte(11) }],
    }
}

async fn serve(status: VerifierStatus) -> (HttpClient, ServerHandle, Arc<Mutex<Option<u64>>>) {
    let denied_from = Arc::new(Mutex::new(None));
    let authority = FixedAuthority { status, denied_from: denied_from.clone() };
    let server = Server::builder().build("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let handle = server.start(authority.into_rpc());
    (HttpClientBuilder::default().build(url).unwrap(), handle, denied_from)
}

/// An actor polling `authority`, with the engine's request queue and state.
fn actor(
    authority: HttpClient,
) -> (AuthorityActor<HttpClient>, mpsc::Receiver<EngineActorRequest>, watch::Sender<EngineState>) {
    let (engine_request_tx, engine_request_rx) = mpsc::channel(8);
    let (engine_state_tx, engine_state_rx) = watch::channel(EngineState::default());
    let rollup = Arc::new(RollupConfig { block_time: 2, ..Default::default() });
    (
        AuthorityActor::new(
            authority,
            rollup,
            engine_request_tx,
            engine_state_rx,
            Duration::from_millis(1),
        ),
        engine_request_rx,
        engine_state_tx,
    )
}

fn apply(engine_state: &watch::Sender<EngineState>, epoch: B256) {
    engine_state.send_modify(|state| state.applied_epoch = Some(epoch));
}

/// A node that applied the authority's epoch hands the engine the denied blocks above its
/// finalized head, then the verified head to promote and the finalized head, which the engine
/// bounds by its own L1 finality.
#[tokio::test]
async fn poll_forwards_the_denied_blocks_and_the_verified_and_finalized_heads() {
    let (client, _server, denied_from) = serve(status(true)).await;
    let (mut actor, mut requests, engine_state) = actor(client);
    apply(&engine_state, EPOCH);

    actor.step().await.unwrap();

    assert_eq!(*denied_from.lock().unwrap(), Some(1), "asked from above the finalized genesis");
    match requests.try_recv().unwrap() {
        EngineActorRequest::ProcessDeniedBlocks(blocks) => assert_eq!(blocks, status(true).denied),
        other => panic!("expected the denied blocks, got {other:?}"),
    }
    match requests.try_recv().unwrap() {
        EngineActorRequest::ProcessVerifiedSafeHead(head) => {
            assert_eq!(Some(*head), status(true).verified)
        }
        other => panic!("expected the verified head, got {other:?}"),
    }
    match requests.try_recv().unwrap() {
        EngineActorRequest::ProcessVerifiedFinalizedHead(head) => {
            assert_eq!(Some(*head), status(true).finalized)
        }
        other => panic!("expected the finalized head, got {other:?}"),
    }
    assert!(requests.try_recv().is_err());
}

/// An authority that answers no heads yet still hands the engine its denied blocks, and moves no
/// label.
#[tokio::test]
async fn authority_without_heads_forwards_only_the_denied_blocks() {
    let (client, _server, _) = serve(status(false)).await;
    let (mut actor, mut requests, engine_state) = actor(client);
    apply(&engine_state, EPOCH);

    actor.step().await.unwrap();

    match requests.try_recv().unwrap() {
        EngineActorRequest::ProcessDeniedBlocks(blocks) => assert_eq!(blocks, status(true).denied),
        other => panic!("expected the denied blocks, got {other:?}"),
    }
    assert!(requests.try_recv().is_err());
}

/// An unreachable authority moves no label and sends the engine nothing: it keeps the last denied
/// blocks it heard.
#[tokio::test]
async fn unreachable_authority_moves_no_label() {
    let (client, server, _) = serve(status(true)).await;
    server.stop().unwrap();
    server.stopped().await;
    let (mut actor, mut requests, _engine_state) = actor(client);

    actor.step().await.unwrap();

    assert!(requests.try_recv().is_err());
}

/// On another epoch than the engine's, also on none, the node first has the engine derive again
/// from its finalized head with the new denied blocks under the new epoch, and follows the
/// authority once the engine took the epoch on. A restarted node holds no epoch, so its first
/// answer undoes again.
#[tokio::test]
async fn another_epoch_derives_again_before_anything_else() {
    let (client, _server, _) = serve(status(true)).await;
    for applied in [None, Some(B256::repeat_byte(0xe0))] {
        let (mut actor, mut requests, engine_state) = actor(client.clone());
        if let Some(applied) = applied {
            apply(&engine_state, applied);
        }
        let engine = tokio::spawn(async move {
            match requests.recv().await.unwrap() {
                EngineActorRequest::UndoVerifications(request) => {
                    assert_eq!(request.denied, status(true).denied);
                    assert_eq!(request.epoch, EPOCH);
                    apply(&engine_state, request.epoch);
                }
                other => panic!("expected the undo, got {other:?}"),
            }
            (requests, engine_state)
        });
        actor.step().await.unwrap();
        let (mut requests, _engine_state) = engine.await.unwrap();

        assert!(requests.try_recv().is_err(), "nothing else of the answer is followed");
        actor.step().await.unwrap();
        assert!(matches!(requests.try_recv().unwrap(), EngineActorRequest::ProcessDeniedBlocks(_)));
    }
}

/// Until the engine took the epoch on, the node follows nothing of the authority's answers: every
/// poll undoes again, and no head reaches the engine, so the labels hold.
#[tokio::test]
async fn heads_wait_until_the_epoch_is_applied() {
    let (client, _server, _) = serve(status(true)).await;
    let (actor, mut requests, _engine_state) = actor(client);
    let mut actor = Some(actor);
    for _ in 0..2 {
        let mut polling = actor.take().unwrap();
        let poll = tokio::spawn(async move {
            polling.step().await.unwrap();
            polling
        });
        assert!(matches!(requests.recv().await.unwrap(), EngineActorRequest::UndoVerifications(_)));
        time::pause();
        time::advance(UNDO_TIMEOUT).await;
        time::resume();
        actor = Some(poll.await.unwrap());
        assert!(requests.try_recv().is_err(), "no head while the epoch is not applied");
    }
}

/// An engine that stopped publishing its state stops the actor, as one that stopped taking
/// requests does.
#[tokio::test]
async fn a_closed_engine_state_stops_the_actor() {
    let (client, _server, _) = serve(status(true)).await;
    let (mut actor, _requests, engine_state) = actor(client);
    drop(engine_state);

    assert!(actor.step().await.is_err());
}

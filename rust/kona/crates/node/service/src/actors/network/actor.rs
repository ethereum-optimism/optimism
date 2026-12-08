use async_trait::async_trait;
use discv5::Enr;
use kona_gossip::{GossipCommandReceiver, GossipQueryHandle, GossipState};
use op_alloy_rpc_types_engine::OpExecutionPayloadEnvelope;
use std::sync::Arc;
use thiserror::Error;
use tokio::{
    self, select,
    sync::{
        mpsc::{self, UnboundedReceiver, UnboundedSender},
        watch,
    },
};

use crate::{
    NetworkEngineClient, NodeActor, SignedPayload,
    actors::network::{
        driver::NetworkDriverError,
        error::NetworkBuilderError,
        handler::{NetworkHandler, RunningDiscovery},
    },
};

/// The network actor handles two core networking components of the rollup node:
/// - *discovery*: Peer discovery over UDP using discv5, unless disabled.
/// - *gossip*: Block gossip over TCP using libp2p.
#[derive(Debug)]
pub struct NetworkActor<NetworkEngineClient_: NetworkEngineClient> {
    /// The live libp2p [`NetworkHandler`].
    handler: NetworkHandler,
    /// Gossip state published for readers outside the actor, after each command and when a
    /// reader asks for fresher state.
    gossip_state_tx: watch::Sender<Arc<GossipState>>,
    /// Handed to readers, to ask for fresher gossip state. Its capacity is one, so readers that
    /// ask at the same time share one snapshot.
    gossip_refresh_tx: mpsc::Sender<()>,
    /// Receives the readers' requests for fresher gossip state.
    gossip_refresh_rx: mpsc::Receiver<()>,
    /// A channel to receive gossip commands.
    gossip_command_rx: GossipCommandReceiver,
    /// A channel to receive unsafe payloads submitted through admin RPC.
    admin_payload_rx: mpsc::Receiver<OpExecutionPayloadEnvelope>,
    /// A channel to receive signed unsafe blocks and publish them through the gossip layer.
    publish_rx: mpsc::Receiver<SignedPayload>,
    /// A client to use to interact with the engine actor.
    engine_client: NetworkEngineClient_,
    // Purely-internal channel: loops gossip-swarm events back into this actor's own select. It
    // never crosses an actor boundary, so it lives here rather than being injected.
    unsafe_block_tx: UnboundedSender<OpExecutionPayloadEnvelope>,
    unsafe_block_rx: UnboundedReceiver<OpExecutionPayloadEnvelope>,
}

impl<NetworkEngineClient_: NetworkEngineClient> NetworkActor<NetworkEngineClient_> {
    /// Constructs a new [`NetworkActor`].
    ///
    /// `handler` must already be live — i.e. the libp2p swarm it wraps must already have been
    /// built and started — before being passed in. Passing an unstarted handler will cause
    /// `step()` to hang or fail on its first poll of the gossip swarm. Keeping the constructor
    /// sync and treating the "is this live?" invariant as the caller's responsibility is the
    /// deliberate trade-off over an `init()`-style trait method.
    pub fn new(
        engine_client: NetworkEngineClient_,
        handler: NetworkHandler,
        gossip_command_rx: GossipCommandReceiver,
        admin_payload_rx: mpsc::Receiver<OpExecutionPayloadEnvelope>,
        publish_rx: mpsc::Receiver<SignedPayload>,
    ) -> Self {
        let (gossip_state_tx, _) = watch::channel(Arc::new(handler.gossip.snapshot()));
        let (gossip_refresh_tx, gossip_refresh_rx) = mpsc::channel(1);
        let (unsafe_block_tx, unsafe_block_rx) = mpsc::unbounded_channel();
        Self {
            handler,
            gossip_state_tx,
            gossip_refresh_tx,
            gossip_refresh_rx,
            gossip_command_rx,
            admin_payload_rx,
            publish_rx,
            engine_client,
            unsafe_block_tx,
            unsafe_block_rx,
        }
    }

    /// Returns a read-only handle to the actor's published gossip state.
    pub fn gossip_query_handle(&self) -> GossipQueryHandle {
        GossipQueryHandle::new(self.gossip_state_tx.subscribe(), self.gossip_refresh_tx.clone())
    }

    /// Publishes a new snapshot of the gossip state, unless nobody reads it.
    fn publish_gossip_state(&self) {
        if self.gossip_state_tx.receiver_count() > 0 {
            self.gossip_state_tx.send_replace(Arc::new(self.handler.gossip.snapshot()));
        }
    }
}

/// What the network actor does next for discovery.
enum ForDiscovery {
    /// Dial the peer of an ENR discovery handed over, or `None` once discovery stopped.
    Dial(Option<Enr>),
    /// Ask discovery for peers to dial.
    RequestPeers,
}

/// Waits for what to do next for `discovery`: an ENR it handed over, or the time to ask it for
/// peers. Never completes if discovery is disabled. Cancel safe, as both waits are.
async fn next_for_discovery(discovery: Option<&mut RunningDiscovery>) -> ForDiscovery {
    let Some(discovery) = discovery else {
        return std::future::pending().await;
    };
    tokio::select! {
        enr = discovery.enr_receiver.recv() => ForDiscovery::Dial(enr),
        _ = discovery.peer_requests.tick() => ForDiscovery::RequestPeers,
    }
}

/// An error from the network actor.
#[derive(Debug, Error)]
pub enum NetworkActorError {
    /// Network builder error.
    #[error(transparent)]
    NetworkBuilder(#[from] NetworkBuilderError),
    /// Network driver error.
    #[error(transparent)]
    NetworkDriver(#[from] NetworkDriverError),
    /// Channel closed unexpectedly.
    #[error("Channel closed unexpectedly")]
    ChannelClosed,
}

#[async_trait]
impl<NetworkEngineClient_: NetworkEngineClient + 'static> NodeActor
    for NetworkActor<NetworkEngineClient_>
{
    type Error = NetworkActorError;

    async fn step(&mut self) -> Result<(), Self::Error> {
        select! {
            block = self.unsafe_block_rx.recv() => {
                let Some(block) = block else {
                    error!(target: "node::p2p", "The unsafe block receiver channel has closed");
                    return Err(NetworkActorError::ChannelClosed);
                };

                if self.engine_client.send_unsafe_block(block).await.is_err() {
                    warn!(target: "network", "Failed to forward unsafe block to engine");
                    return Err(NetworkActorError::ChannelClosed);
                }
                Ok(())
            }
            Some(signed) = self.publish_rx.recv(), if !self.publish_rx.is_closed() => {
                // Published even if the signer rotated since signing: peers then reject the block,
                // which is harmless.
                let timestamp = signed.payload.timestamp();
                let selector = |handler: &kona_gossip::BlockHandler| handler.topic(timestamp);
                match self.handler.gossip.publish(selector, signed.payload, signed.signature) {
                    Ok(id) => info!("Published unsafe payload | {:?}", id),
                    Err(e) => warn!("Failed to publish unsafe payload: {:?}", e),
                }
                Ok(())
            }
            event = self.handler.gossip.next() => {
                let Some(event) = event else {
                    error!(target: "node::p2p", "The gossip swarm stream has ended");
                    return Err(NetworkActorError::ChannelClosed);
                };
                // Published on the actor's next turn, after events already waiting. A full
                // channel already holds a request, which covers this change too.
                if GossipState::changed_by(&event) {
                    let _ = self.gossip_refresh_tx.try_send(());
                }
                // Before `handle_event`, which takes the event. Discovery records it in the bootstore.
                if let Some((peer_id, addr)) = self.handler.gossip.reached_peer(&event) &&
                    let Some(discovery) = &self.handler.discovery &&
                    let Some(node_id) = kona_peers::peer_id_to_node_id(&peer_id)
                {
                    discovery.handler.tcp_verified(node_id, addr);
                }

                if let Some(payload) = self.handler.gossip.handle_event(event) &&
                    self.unsafe_block_tx.send(payload).is_err()
                {
                    warn!(target: "node::p2p", "Failed to send unsafe block to network handler");
                }
                Ok(())
            }
            next = next_for_discovery(self.handler.discovery.as_mut()) => match next {
                ForDiscovery::Dial(None) => {
                    error!(target: "node::p2p", "The enr receiver channel has closed");
                    Err(NetworkActorError::ChannelClosed)
                }
                ForDiscovery::Dial(Some(enr)) => {
                    let gossip = &mut self.handler.gossip;
                    if let Some(peer) = gossip.enr_to_peer_addr(&enr) {
                        gossip.dial_discovered(peer);
                    }
                    Ok(())
                }
                ForDiscovery::RequestPeers => {
                    self.handler.request_peers();
                    Ok(())
                }
            },
            _ = self.handler.peer_score_inspector.tick(), if self.handler.gossip.config().peer_monitoring.is_some() => {
                self.handler.handle_peer_monitoring().await;
                Ok(())
            }
            Some(payload) = self.admin_payload_rx.recv(), if !self.admin_payload_rx.is_closed() => {
                self.engine_client.send_unsafe_block(payload).await.map_err(|_| {
                    warn!(target: "network", "Failed to forward unsafe block to engine");
                    NetworkActorError::ChannelClosed
                })
            }
            Some((req, applied_tx)) = self.gossip_command_rx.recv(), if !self.gossip_command_rx.is_closed() => {
                req.handle(&mut self.handler.gossip);
                // Before the acknowledgement, so that a read after it sees what the command
                // changed. What it sets off, such as a dial, shows once the swarm reports it.
                self.publish_gossip_state();
                let _ = applied_tx.send(());
                Ok(())
            }
            // The actor holds a sender, so the channel never closes.
            Some(()) = self.gossip_refresh_rx.recv() => {
                self.publish_gossip_state();
                Ok(())
            }
        }
    }
}

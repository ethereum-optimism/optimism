//! Tests for the gate's caps on inbound connections.

use super::*;
use libp2p::core::{
    Endpoint, Transport,
    transport::{DialOpts as TransportDialOpts, MemoryTransport, PortUse},
};

/// At `hi` 1, a connection that never completes its handshake holds the only slot: a peer that
/// dials meanwhile is refused before its handshake. Once that connection closes, the peer connects.
#[tokio::test]
async fn test_a_stalled_handshake_holds_the_only_slot() {
    let mut hub = hub_at_hi_one().await;
    let mut peer = memory_driver().start().await.expect("listen");
    let hub_addr = Multiaddr::from(hub.peer_addr());

    // A bare memory connection, without the upgrades, so it never answers the hub's handshake.
    let opts = TransportDialOpts { role: Endpoint::Dialer, port_use: PortUse::New };
    let stalled = MemoryTransport::default().dial(hub_addr.clone(), opts).expect("dial");
    let stalled = stalled.await.expect("connected");

    peer.dial_multiaddr(hub_addr.clone()).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut peer).await;
    assert!(matches!(refusal, Some(DialError::InboundHandshakeLimit { limit: 1 })), "{refusal:?}");

    drop(stalled);
    let failed = async {
        loop {
            if let Some(event) = hub.next().await {
                let failed = match &event {
                    SwarmEvent::IncomingConnectionError { error, .. } => {
                        !matches!(error, ListenError::Denied { .. })
                    }
                    _ => false,
                };
                hub.handle_event(event);
                if failed {
                    break;
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), failed).await.expect("the handshake failed");

    peer.dial_multiaddr(hub_addr).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut peer).await;
    assert!(refusal.is_none(), "{refusal:?}");
}

/// At `hi` 1, with one unprotected peer that dialed in, a new one is refused once its handshake
/// completes, while a protected peer is let in, and the hub can still dial the refused one.
#[tokio::test]
async fn test_inbound_peers_are_capped_at_hi() {
    let (mut hub, _peer) = hub_with_one_inbound_peer().await;
    let mut other = memory_driver().start().await.expect("listen");
    let mut protected = memory_driver().start().await.expect("listen");
    hub.protect_peer(*protected.local_peer_id());

    other.dial_multiaddr(hub.peer_addr()).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut other).await;
    assert!(matches!(refusal, Some(DialError::InboundPeerLimit { limit: 1 })), "{refusal:?}");

    protected.dial_multiaddr(hub.peer_addr()).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut protected).await;
    assert!(refusal.is_none(), "{refusal:?}");

    hub.dial_multiaddr(other.peer_addr()).expect("dial");
    poll_until_connected(&mut hub, &mut other).await;
}

/// Once an unprotected peer that dialed in disconnects, another can dial in.
#[tokio::test]
async fn test_a_peer_that_disconnects_frees_its_slot() {
    let (mut hub, mut peer) = hub_with_one_inbound_peer().await;
    let peer_id = *peer.local_peer_id();
    hub.disconnect_peer(peer_id);
    poll_until(&mut hub, &mut peer, |hub, _| !hub.is_connected(&peer_id)).await;

    let mut other = memory_driver().start().await.expect("listen");
    other.dial_multiaddr(hub.peer_addr()).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut other).await;
    assert!(refusal.is_none(), "{refusal:?}");
}

/// At `hi` 1, with one unprotected peer that dialed in, a peer the hub dialed that dials back is
/// refused, and stays connected through the hub's own connection.
#[tokio::test]
async fn test_a_peer_we_dialed_counts_as_new_when_it_dials_in() {
    let (mut hub, _peer) = hub_with_one_inbound_peer().await;
    let mut other = memory_driver().start().await.expect("listen");
    hub.dial_multiaddr(other.peer_addr()).expect("dial");
    poll_until_connected(&mut hub, &mut other).await;

    dial_again(&mut other, &hub);
    let refusal = incoming_refusal(&mut hub, &mut other).await;

    assert!(matches!(refusal, DialError::InboundPeerLimit { limit: 1 }), "{refusal:?}");
    assert!(hub.is_connected(other.local_peer_id()));
}

/// A peer that dialed in may dial again, but not a third time while both connections are open.
#[tokio::test]
async fn test_a_peer_may_dial_in_twice() {
    let (mut hub, mut peer) = hub_with_one_inbound_peer().await;
    let peer_id = *peer.local_peer_id();

    dial_again(&mut peer, &hub);
    poll_until(&mut hub, &mut peer, |hub, _| hub.connections[&peer_id].open.len() == 2).await;
    dial_again(&mut peer, &hub);
    let refusal = incoming_refusal(&mut hub, &mut peer).await;

    assert!(
        matches!(refusal, DialError::InboundConnectionsPerPeerLimit { limit: 2, .. }),
        "{refusal:?}"
    );
}

/// A hub at `hi` 1.
async fn hub_at_hi_one() -> GossipDriver<ConnectionGater> {
    let limits = PeerLimits::new(1, 1, Duration::from_secs(30)).expect("valid limits");
    let builder = memory_driver_builder().with_peer_limits(limits);
    builder.build().expect("build").start().await.expect("listen")
}

/// A hub at `hi` 1, and a peer connected to it that dialed in.
async fn hub_with_one_inbound_peer()
-> (GossipDriver<ConnectionGater>, GossipDriver<ConnectionGater>) {
    let mut hub = hub_at_hi_one().await;
    let mut peer = memory_driver().start().await.expect("listen");
    peer.dial_multiaddr(hub.peer_addr()).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut peer).await;
    assert!(refusal.is_none(), "{refusal:?}");
    (hub, peer)
}

/// Has `dialer` dial `listener` though they are connected, through the swarm, as `dial_peer`
/// refuses a connected peer.
fn dial_again(
    dialer: &mut GossipDriver<ConnectionGater>,
    listener: &GossipDriver<ConnectionGater>,
) {
    let opts = DialOpts::peer_id(*listener.local_peer_id())
        .addresses(vec![listener.peer_addr().into()])
        .condition(libp2p::swarm::dial_opts::PeerCondition::Always)
        .allocate_new_port()
        .build();
    dialer.swarm.dial(opts).expect("dial");
}

/// Polls both drivers until `listener` refuses an inbound connection, and returns the refusal.
async fn incoming_refusal(
    listener: &mut GossipDriver<ConnectionGater>,
    dialer: &mut GossipDriver<ConnectionGater>,
) -> DialError {
    let poll = async {
        loop {
            tokio::select! {
                Some(event) = listener.next() => {
                    let refusal = match &event {
                        SwarmEvent::IncomingConnectionError {
                            error: ListenError::Denied { cause }, ..
                        } => cause.downcast_ref::<DialError>().cloned(),
                        _ => None,
                    };
                    listener.handle_event(event);
                    if let Some(refusal) = refusal {
                        return refusal;
                    }
                }
                Some(event) = dialer.next() => { dialer.handle_event(event); }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), poll).await.expect("refused")
}

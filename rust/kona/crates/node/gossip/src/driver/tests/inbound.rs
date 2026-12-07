//! Tests for the gate's caps on inbound connections.

use super::*;
use libp2p::core::{
    Endpoint, Transport,
    transport::{DialOpts as TransportDialOpts, MemoryTransport, PortUse},
};

/// At `hi` 1, a connection that never starts its handshake holds the only slot: a peer that dials
/// meanwhile is refused before its handshake. Once that connection closes, the peer connects.
#[tokio::test]
async fn test_a_stalled_handshake_holds_the_only_slot() {
    let limits = PeerLimits::new(1, 1, Duration::from_secs(30)).expect("valid limits");
    let builder = memory_driver_builder().with_peer_limits(limits);
    let mut hub = builder.build().expect("build").start().await.expect("listen");
    let mut peer = memory_driver().start().await.expect("listen");
    let hub_addr = Multiaddr::from(hub.peer_addr());

    // A bare memory connection, without the upgrades, so its handshake never starts.
    let opts = TransportDialOpts { role: Endpoint::Dialer, port_use: PortUse::New };
    let stalled = MemoryTransport::default().dial(hub_addr.clone(), opts).expect("dial");
    let stalled = stalled.await.expect("connected");

    peer.dial_multiaddr(hub_addr.clone()).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut peer).await;
    assert!(matches!(refusal, Some(DialError::PendingInboundLimit { limit: 1 })), "{refusal:?}");

    drop(stalled);
    let failed = async {
        loop {
            let Some(event) = hub.next().await else { continue };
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
    };
    tokio::time::timeout(Duration::from_secs(10), failed).await.expect("the handshake failed");

    peer.dial_multiaddr(hub_addr).expect("dial");
    let refusal = inbound_refusal(&mut hub, &mut peer).await;
    assert!(refusal.is_none(), "{refusal:?}");
}

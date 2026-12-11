//! Tests for trimming the connected peers down to `lo` once `hi` of them have settled.

use super::*;
use crate::builder::tests::memory_driver_builder_at;
use rstest::rstest;

/// How long the hubs in these tests leave a new peer alone, unless a test sets its own.
const GRACE: Duration = Duration::from_secs(30);

/// Starts a hub with `lo`, `hi` and `grace`, and `peers` other drivers.
async fn hub_and_peers(
    lo: usize,
    hi: usize,
    grace: Duration,
    peers: usize,
) -> Vec<GossipDriver<ConnectionGater>> {
    let limits = PeerLimits::new(lo, hi, grace).expect("valid limits");
    let hub = memory_driver_builder().with_peer_limits(limits).build().expect("build");
    let mut drivers = vec![hub.start().await.expect("listen")];
    for _ in 0..peers {
        drivers.push(memory_driver().start().await.expect("listen"));
    }
    drivers
}

/// Has the drivers at `peers` dial the hub at index 0, and polls all until they are connected.
async fn dial_hub(drivers: &mut [GossipDriver<ConnectionGater>], peers: &[usize]) {
    let hub = drivers[0].peer_addr();
    for &index in peers {
        drivers[index].dial_multiaddr(hub.clone()).expect("dial");
    }
    let ids: Vec<_> = peers.iter().map(|&index| *drivers[index].local_peer_id()).collect();
    poll_all_until(drivers, |drivers| ids.iter().all(|id| drivers[0].is_connected(id))).await;
}

/// The peers the hub at index 0 is connected to, by their index in `drivers`.
fn hub_peers(drivers: &[GossipDriver<ConnectionGater>]) -> Vec<usize> {
    (1..drivers.len())
        .filter(|&index| drivers[0].is_connected(drivers[index].local_peer_id()))
        .collect()
}

/// Once `hi` peers have settled, the first trim closes peers until `lo` remain. With one peer
/// fewer, nothing is closed.
#[rstest]
#[case::at_hi(3, 2)]
#[case::below_hi(2, 2)]
#[tokio::test(start_paused = true)]
async fn test_trim_closes_settled_peers_down_to_lo(#[case] peers: usize, #[case] left: usize) {
    let mut drivers = hub_and_peers(2, 3, GRACE, peers).await;
    let all: Vec<_> = (1..=peers).collect();
    dial_hub(&mut drivers, &all).await;

    // Past the first trim, by which the peers have settled.
    poll_all_for(&mut drivers, TRIM_INTERVAL + Duration::from_secs(1)).await;

    assert_eq!(hub_peers(&drivers).len(), left);
}

/// Protected peers aren't counted toward `hi`, and aren't closed. With two protected peers at
/// `hi` 2 and `lo` 1, one unprotected peer sets off no trim, and of two, one is closed.
#[rstest]
#[case::below_hi(1, 3)]
#[case::at_hi(2, 3)]
#[tokio::test(start_paused = true)]
async fn test_trim_leaves_protected_peers_alone(#[case] unprotected: usize, #[case] left: usize) {
    let mut drivers = hub_and_peers(1, 2, GRACE, 2 + unprotected).await;
    for index in [1, 2] {
        let peer_id = *drivers[index].local_peer_id();
        drivers[0].protect_peer(peer_id);
    }
    // In turn: the hub runs at most `hi` inbound handshakes at once, protected peers' too.
    for index in 1..drivers.len() {
        dial_hub(&mut drivers, &[index]).await;
    }

    poll_all_for(&mut drivers, TRIM_INTERVAL + Duration::from_secs(1)).await;

    let peers = hub_peers(&drivers);
    assert_eq!(peers.len(), left, "{peers:?}");
    assert!(peers.starts_with(&[1, 2]), "{peers:?}");
}

/// Peers in grace neither set off a trim nor are closed. At `hi` 2, with one settled peer and
/// two in grace, the first trim closes none, and the one after they settle closes them down to
/// `lo`.
#[tokio::test(start_paused = true)]
async fn test_trim_waits_for_peers_to_settle() {
    let start = Instant::now();
    let grace = Duration::from_secs(40);
    let mut drivers = hub_and_peers(1, 2, grace, 3).await;
    // The hub dials peer 1: at most `hi` unprotected peers may dial in.
    let (addr, peer_id) = (drivers[1].peer_addr(), *drivers[1].local_peer_id());
    drivers[0].dial_multiaddr(addr).expect("dial");
    poll_all_until(&mut drivers, |drivers| drivers[0].is_connected(&peer_id)).await;
    // Peer 1 has settled by the first trim, and the others are still in grace.
    poll_all_for(&mut drivers, TRIM_INTERVAL - grace + Duration::from_secs(10)).await;
    dial_hub(&mut drivers, &[2, 3]).await;

    let first_trim = start + TRIM_INTERVAL + Duration::from_secs(1);
    poll_all_for(&mut drivers, first_trim - Instant::now()).await;
    assert_eq!(hub_peers(&drivers).len(), 3);

    poll_all_for(&mut drivers, TRIM_INTERVAL).await;
    assert_eq!(hub_peers(&drivers).len(), 1);
}

/// A peer that dialed in is closed before one we dialed. That includes a peer we dialed while it
/// dialed us, whose connection from us was then closed as the duplicate: for a pair, both close
/// the connection the larger peer ID dialed, so the hub has the larger ID here.
#[rstest]
#[case::we_dialed(false)]
#[case::our_duplicate_closed(true)]
#[tokio::test(start_paused = true)]
async fn test_trim_closes_peers_that_dialed_in_first(#[case] cross_dial: bool) {
    let (smaller, larger) = ordered_keypairs();
    let memory = || Multiaddr::empty().with(Protocol::Memory(0));
    let limits = PeerLimits::new(1, 2, GRACE).expect("valid limits");
    let hub = memory_driver_builder_at(larger, memory()).with_peer_limits(limits);
    let chosen = memory_driver_builder_at(smaller, memory());
    let mut drivers = Vec::new();
    for builder in [hub, chosen, memory_driver_builder()] {
        let mut starter = builder.build().expect("build");
        starter.config.duplicate_connection_grace = Duration::from_millis(100);
        drivers.push(starter.start().await.expect("listen"));
    }
    let (hub_id, chosen_id) = (*drivers[0].local_peer_id(), *drivers[1].local_peer_id());

    let chosen_addr = drivers[1].peer_addr();
    drivers[0].dial_multiaddr(chosen_addr).expect("dial");
    if cross_dial {
        let hub_addr = drivers[0].peer_addr();
        drivers[1].dial_multiaddr(hub_addr).expect("dial");
    }
    // Once duplicates are closed, the hub keeps only the connection the chosen peer dialed, if
    // it dialed one, and still records that it dialed the chosen peer.
    let dialer = if cross_dial { chosen_id } else { hub_id };
    poll_all_until(&mut drivers, |drivers| {
        let only = |peer: &PeerConnections| {
            peer.open.len() == 1 && peer.open.values().all(|c| c.dialer == dialer)
        };
        drivers[0].connections.get(&chosen_id).is_some_and(|peer| only(peer) && peer.dialed) &&
            drivers[1].connections.get(&hub_id).is_some_and(only)
    })
    .await;
    dial_hub(&mut drivers, &[2]).await;

    poll_all_for(&mut drivers, TRIM_INTERVAL + Duration::from_secs(1)).await;

    assert_eq!(hub_peers(&drivers), vec![1]);
}

/// A peer's grace runs from its first connection, and closing that connection as a duplicate
/// while a later one stays open doesn't restart it. Otherwise a peer could stay in grace, out of
/// the trim's reach, by dialing again now and then. For a pair, both close the connection the
/// larger peer ID dialed, so the hub has the larger ID and dials first.
#[tokio::test(start_paused = true)]
async fn test_a_closed_duplicate_does_not_restart_a_peers_grace() {
    let (smaller, larger) = ordered_keypairs();
    let memory = || Multiaddr::empty().with(Protocol::Memory(0));
    let mut drivers = Vec::new();
    for keypair in [larger, smaller] {
        let mut starter = memory_driver_builder_at(keypair, memory()).build().expect("build");
        starter.config.duplicate_connection_grace = Duration::from_millis(100);
        drivers.push(starter.start().await.expect("listen"));
    }
    let (hub_id, peer_id) = (*drivers[0].local_peer_id(), *drivers[1].local_peer_id());
    let peer_addr = drivers[1].peer_addr();
    drivers[0].dial_multiaddr(peer_addr).expect("dial");
    poll_all_until(&mut drivers, |drivers| drivers[0].is_connected(&peer_id)).await;
    let first = drivers[0].connections[&peer_id].first_established;

    // Later, the peer dials too. `dial_peer` refuses a connected peer, so through the swarm.
    poll_all_for(&mut drivers, GRACE / 2).await;
    let opts = DialOpts::peer_id(hub_id)
        .addresses(vec![drivers[0].peer_addr().into()])
        .condition(libp2p::swarm::dial_opts::PeerCondition::Always)
        .allocate_new_port()
        .build();
    drivers[1].swarm.dial(opts).expect("dial");
    // The hub's own connection, the first, is closed as the duplicate.
    poll_all_until(&mut drivers, |drivers| {
        let open = &drivers[0].connections[&peer_id].open;
        open.len() == 1 && open.values().all(|connection| connection.dialer == peer_id)
    })
    .await;

    let peer = &drivers[0].connections[&peer_id];
    let open = peer.open.values().next().expect("one connection");
    assert!(open.established > first, "the open connection is the later one");
    assert_eq!(peer.first_established, first);
}

/// Two keypairs, the one with the smaller peer ID first.
fn ordered_keypairs() -> (Keypair, Keypair) {
    let (a, b) = (Keypair::generate_secp256k1(), Keypair::generate_secp256k1());
    if a.public().to_peer_id() < b.public().to_peer_id() { (a, b) } else { (b, a) }
}

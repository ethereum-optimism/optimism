//! Tests for dialing the peers discovery hands over only while the node needs peers.

use super::*;
use rstest::rstest;

/// A peer no one listens for, so a dial to it stays in flight until the driver is polled.
fn unreachable_peer() -> PeerAddr {
    PeerAddr::try_from(unused_memory_addr(PeerId::random())).expect("a peer address")
}

/// A memory driver with `lo` and a `hi` that no test reaches.
fn driver_with_lo(lo: usize) -> GossipDriverBuilder {
    let limits = PeerLimits::new(lo, 100, Duration::from_secs(30)).expect("valid limits");
    memory_driver_builder().with_peer_limits(limits)
}

/// Hands `count` unreachable peers to `driver` as discovery would, without polling, and returns
/// how many it started dialing.
fn dial_discovered(driver: &mut GossipDriver<ConnectionGater>, count: usize) -> usize {
    let before = driver.connection_gate.current_dials.len();
    for _ in 0..count {
        driver.dial_discovered(unreachable_peer());
    }
    driver.connection_gate.current_dials.len() - before
}

/// A burst of discovered peers is dialed only up to `lo`, counting the dials in flight, and the
/// rest are counted as not dialed.
#[tokio::test]
async fn test_a_burst_of_discovered_peers_is_dialed_up_to_lo() {
    let mut driver = driver_with_lo(3).build().expect("build").start().await.expect("listen");

    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let dialed = metrics::with_local_recorder(&recorder, || dial_discovered(&mut driver, 5));

    assert_eq!(dialed, 3);
    let not_dialed: Vec<_> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == crate::Metrics::DISCOVERED_PEERS_NOT_DIALED)
        .map(|(.., value)| value)
        .collect();
    assert_eq!(not_dialed, vec![metrics_util::debugging::DebugValue::Counter(2)]);
}

/// How many of a burst of 3 discovered peers are dialed at `lo` 4, given the peers the node
/// dialed, the unprotected peers that dialed in, and the protected peers that dialed in. Below
/// `lo`, up to `lo`; at `lo`, only while fewer than half of `lo`, rounded up, are peers it
/// dialed. Protected peers don't count.
#[rstest]
#[case::none(0, 0, 0, 3)]
#[case::below_lo(2, 0, 0, 2)]
#[case::at_lo(4, 0, 0, 0)]
#[case::protected_peers_dont_count(2, 0, 3, 2)]
#[case::all_dialed_in(0, 4, 0, 2)]
#[case::below_half_dialed(1, 3, 0, 1)]
#[case::half_dialed(2, 2, 0, 0)]
#[tokio::test]
async fn test_discovered_peers_are_dialed_while_the_node_needs_peers(
    #[case] dialed: usize,
    #[case] dialed_in: usize,
    #[case] protected: usize,
    #[case] expected: usize,
) {
    let mut drivers =
        vec![driver_with_lo(4).build().expect("build").start().await.expect("listen")];
    for _ in 0..dialed + dialed_in + protected {
        drivers.push(memory_driver().start().await.expect("listen"));
    }
    for index in dialed + dialed_in + 1..drivers.len() {
        let peer_id = *drivers[index].local_peer_id();
        drivers[0].protect_peer(peer_id);
    }
    let hub_addr = drivers[0].peer_addr();
    for index in 1..drivers.len() {
        if index <= dialed {
            let addr = drivers[index].peer_addr();
            drivers[0].dial_multiaddr(addr).expect("dial");
        } else {
            drivers[index].dial_multiaddr(hub_addr.clone()).expect("dial");
        }
    }
    let ids: Vec<_> = drivers[1..].iter().map(|driver| *driver.local_peer_id()).collect();
    poll_all_until(&mut drivers, |drivers| {
        ids.iter().all(|id| drivers[0].is_connected(id)) &&
            drivers[0].connection_gate.current_dials.is_empty()
    })
    .await;

    assert_eq!(dial_discovered(&mut drivers[0], 3), expected);
}

/// At `lo`, static peers and peers added with `opp2p_connectPeer` are still dialed.
#[rstest]
#[case::static_peer(true)]
#[case::connect_peer(false)]
#[tokio::test]
async fn test_static_and_connected_peers_are_dialed_at_lo(#[case] static_peer: bool) {
    let extra = unreachable_peer();
    let mut builder = driver_with_lo(1);
    if static_peer {
        builder = builder.with_static_peers(vec![extra.clone()]);
    }
    let mut driver_1 = builder.build().expect("build").start().await.expect("listen");
    let mut driver_2 = memory_driver().start().await.expect("listen");
    driver_1.dial_multiaddr(driver_2.peer_addr()).expect("dial");
    // Also until the static peer's first dial, at startup, has failed.
    poll_until(&mut driver_1, &mut driver_2, |driver_1, driver_2| {
        driver_1.is_connected(driver_2.local_peer_id()) &&
            driver_1.connection_gate.current_dials.is_empty()
    })
    .await;
    assert_eq!(driver_1.discovered_dials_wanted(), 0, "not at lo");

    if static_peer {
        driver_1.dial_static_peers();
    } else {
        driver_1.connect_peer(extra.clone(), oneshot::channel().0);
    }

    assert!(driver_1.connection_gate.current_dials.contains(&extra.peer_id()));
}

/// A dial in flight to a static peer, which is protected, doesn't take a discovered peer's slot.
#[tokio::test]
async fn test_a_static_peer_dial_leaves_the_slot_to_discovered_peers() {
    let static_peer = unreachable_peer();
    let builder = driver_with_lo(1).with_static_peers(vec![static_peer.clone()]);
    let mut driver = builder.build().expect("build").start().await.expect("listen");
    driver.dial_static_peers();
    assert!(driver.connection_gate.current_dials.contains(&static_peer.peer_id()));

    assert_eq!(dial_discovered(&mut driver, 2), 1);
}

/// The counts behind [`GossipDriver::discovered_dials_wanted`] leave protected peers out, count a
/// connected peer we dialed toward both, and count a dial only to a peer that isn't connected.
#[rstest]
#[case::nothing(&[], &[], (0, 0, 0))]
#[case::dialed_in(&[(1, false)], &[], (1, 0, 0))]
#[case::we_dialed(&[(1, true)], &[], (1, 1, 0))]
#[case::protected_connected(&[(1, true), (9, true)], &[], (1, 1, 0))]
#[case::dialing(&[], &[2], (0, 0, 1))]
#[case::protected_dialing(&[], &[2, 9], (0, 0, 1))]
#[case::dialing_a_connected_peer(&[(1, false)], &[1, 2], (1, 0, 1))]
fn test_unprotected_counts(
    #[case] connected: &[(u8, bool)],
    #[case] dials: &[u8],
    #[case] counts: (usize, usize, usize),
) {
    // Peer 9 is the protected one.
    let ids: Vec<_> = (0..10).map(|_| PeerId::random()).collect();
    let connections: HashMap<_, _> = connected
        .iter()
        .map(|&(index, dialed)| {
            let peer =
                PeerConnections { first_established: Instant::now(), dialed, open: HashMap::new() };
            (ids[usize::from(index)], peer)
        })
        .collect();
    let dials = dials.iter().map(|&index| &ids[usize::from(index)]);

    let actual = unprotected_counts(&connections, dials, |peer_id| *peer_id == ids[9]);

    assert_eq!(actual, counts);
}

/// Discovery's filter leaves out the peers the driver is connected to or dialing, as their records
/// lead discovery's answer, and lets others through.
#[tokio::test]
async fn test_the_dial_filter_leaves_out_connected_and_dialing_peers() {
    let mut driver_1 = driver_with_lo(4).build().expect("build").start().await.expect("listen");
    let mut driver_2 = memory_driver().start().await.expect("listen");
    driver_1.dial_multiaddr(driver_2.peer_addr()).expect("dial");
    poll_until(&mut driver_1, &mut driver_2, |driver_1, driver_2| {
        driver_1.is_connected(driver_2.local_peer_id())
    })
    .await;
    let dialing = unreachable_peer();
    driver_1.dial_discovered(dialing.clone());
    let ip: CanonicalIp = "1.2.3.4".parse().unwrap();

    let mut would_dial = driver_1.discovered_dial_filter();

    assert!(!would_dial(*driver_2.local_peer_id(), ip), "a connected peer");
    assert!(!would_dial(dialing.peer_id(), ip), "a peer being dialed");
    assert!(would_dial(PeerId::random(), ip), "a new peer");
}

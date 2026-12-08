//! Tests for the records the driver hands gossip when it asks for peers.

use super::*;
use rstest::rstest;
use std::sync::{Arc, Mutex};

/// When the driver of these tests started: two days before [`fixed_now`], so that the peers
/// gossip reached since include some it reached longer ago than [`REDIAL_MAX_AGE`].
fn driver_started_at() -> SystemTime {
    fixed_now() - 2 * REDIAL_MAX_AGE
}

/// A record of a node on the public IP `1.1.<subnet>.<host>`, of [`TEST_CHAIN_ID`].
fn public_enr(subnet: u8, host: u8) -> Enr {
    enr_at(IpAddr::V4(Ipv4Addr::new(1, 1, subnet, host)), TEST_CHAIN_ID)
}

/// Notes in `store` that a session with the node of `record`, which it holds, started at `at`,
/// from the record's UDP address.
fn start_session(store: &mut BootStore, record: &Enr, at: SystemTime) {
    let socket = record.udp4_socket().expect("the record has a UDP address");
    store.session_started(record.node_id(), SocketAddr::V4(socket), at, SESSION_GRACE);
}

/// A request for `want` records that gossip would dial whatever they are.
fn request(want: usize) -> PeerRequest {
    PeerRequest::new(want, |_, _| true)
}

/// The records the driver picks at [`fixed_now`], having handed out none before.
fn pick(request: PeerRequest, store: &BootStore, bootnodes: &[Enr]) -> Vec<Enr> {
    let mut handed_out = HashMap::new();
    pick_peers(
        request,
        store,
        TEST_CHAIN_ID,
        bootnodes,
        &mut handed_out,
        fixed_now(),
        driver_started_at(),
    )
}

/// Gossip should dial the peers it reached before the nodes it only had a session with, which
/// anyone can make under fresh keys, and those before the bootnodes, which the saved records of
/// the bootnodes that answer discovery cover. Within a tier, the most recent come first: the peers
/// gossip lost last, and the sessions that started last. The request caps how many it gets.
#[rstest]
#[case::none(0, 0)]
#[case::some(3, 3)]
#[case::all(10, 5)]
fn test_requested_records_come_by_tier_and_recency(#[case] want: usize, #[case] expected: usize) {
    let [reached_last, reached_first, session_last, session_first, bootnode] =
        [1, 2, 3, 4, 5].map(|host| public_enr(1, host));
    let mut store = BootStore::in_memory();
    for record in [&reached_first, &reached_last, &session_first, &session_last] {
        store.add_enr(record.clone());
    }
    let minutes_ago = |minutes: u64| fixed_now() - Duration::from_secs(minutes * 60);
    reach(&mut store, &reached_first, minutes_ago(30));
    reach(&mut store, &reached_last, minutes_ago(20));
    start_session(&mut store, &session_first, minutes_ago(10));
    start_session(&mut store, &session_last, minutes_ago(5));

    let picked = pick(request(want), &store, std::slice::from_ref(&bootnode));

    let order = [reached_last, reached_first, session_last, session_first, bootnode];
    assert_eq!(picked, order[..expected]);
}

/// Why a record is left out of the answer to a request.
#[derive(std::fmt::Debug)]
enum Unusable {
    /// Gossip wouldn't dial it.
    RejectedByGossip,
    /// The driver handed it out less than [`HANDED_OUT_COOLDOWN`] ago.
    HandedOutLately,
    /// Gossip reached it before the driver started, and it had no session since.
    ReachedBeforeStart,
    /// Gossip reached it longer than [`REDIAL_MAX_AGE`] ago, and it had no session since.
    ReachedADayAgo,
    /// Only a session before the driver started confirmed it.
    CandidateWithoutSession,
    /// It is a bootnode without a TCP address, which gossip can't dial.
    WithoutTcpAddress,
    /// It is of another chain.
    OtherChain,
}

/// The driver should hand gossip only the records it can use, and which aren't a waste of a dial:
/// gossip asks every few seconds while it needs peers. Each case holds one record that would be
/// handed out but for the reason given.
#[rstest]
#[case::rejected_by_gossip(Unusable::RejectedByGossip)]
#[case::handed_out_lately(Unusable::HandedOutLately)]
#[case::reached_before_start(Unusable::ReachedBeforeStart)]
#[case::reached_a_day_ago(Unusable::ReachedADayAgo)]
#[case::candidate_without_session(Unusable::CandidateWithoutSession)]
#[case::without_tcp_address(Unusable::WithoutTcpAddress)]
#[case::other_chain(Unusable::OtherChain)]
fn test_unusable_records_are_left_out(#[case] unusable: Unusable) {
    let mut record = public_enr(1, 1);
    let mut reached_at = fixed_now();
    let mut request = request(1);
    let mut handed_out = HashMap::new();
    let mut bootnodes = Vec::new();
    match unusable {
        Unusable::RejectedByGossip => request = PeerRequest::new(1, |_, _| false),
        Unusable::HandedOutLately => {
            handed_out.insert(record.node_id(), fixed_now() - Duration::from_secs(30));
        }
        Unusable::ReachedBeforeStart => reached_at = driver_started_at() - Duration::from_secs(60),
        Unusable::ReachedADayAgo => {
            reached_at = fixed_now() - REDIAL_MAX_AGE - Duration::from_secs(60);
        }
        Unusable::CandidateWithoutSession => {}
        Unusable::WithoutTcpAddress => {
            bootnodes.push(enr_with(TEST_CHAIN_ID, |builder| {
                builder.ip4(Ipv4Addr::new(1, 1, 1, 1)).udp4(9223);
            }));
        }
        Unusable::OtherChain => record = enr_at(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 1),
    }
    let mut store = BootStore::in_memory();
    store.add_enr(record.clone());
    if !matches!(unusable, Unusable::CandidateWithoutSession | Unusable::WithoutTcpAddress) {
        reach(&mut store, &record, reached_at);
    }

    let picked = pick_peers(
        request,
        &store,
        TEST_CHAIN_ID,
        &bootnodes,
        &mut handed_out,
        fixed_now(),
        driver_started_at(),
    );

    assert_eq!(picked, [], "handed out a record that is {unusable:?}");
}

/// The driver should hand out a record again once [`HANDED_OUT_COOLDOWN`] has passed, as it
/// handed out the saved records every store interval before gossip asked for them: a peer that
/// didn't answer may have restarted since, and gossip keeps asking only while it needs peers.
#[test]
fn test_a_record_is_handed_out_again_after_the_cooldown() {
    let record = public_enr(1, 1);
    let store = store_with_tiers(std::slice::from_ref(&record), &[]);
    let mut handed_out = HashMap::new();
    let mut pick_at = |now: SystemTime| {
        pick_peers(
            request(1),
            &store,
            TEST_CHAIN_ID,
            &[],
            &mut handed_out,
            now,
            driver_started_at(),
        )
    };

    assert_eq!(pick_at(fixed_now()), std::slice::from_ref(&record), "first request");
    let almost = fixed_now() + HANDED_OUT_COOLDOWN - Duration::from_secs(1);
    assert_eq!(pick_at(almost), [], "within the cooldown");
    assert_eq!(pick_at(fixed_now() + HANDED_OUT_COOLDOWN), [record], "after the cooldown");
}

/// Gossip should be asked only about the records the driver would hand out, in the order of its
/// answer, and only until it has the records gossip wants: gossip may count the ones it accepts,
/// as toward their subnets, so it should hear of no other.
///
/// The store holds four peers gossip reached, in the order `0` to `3`, the most recent first, a
/// more recent one the driver handed out lately, and a node without a TCP address that had a
/// session. Gossip rejects the first record it is asked about.
#[rstest]
#[case::until_it_has_enough(2, 3)]
#[case::past_the_records_it_leaves_out(10, 4)]
fn test_gossip_is_asked_only_about_records_to_hand_out(#[case] want: usize, #[case] asked: usize) {
    let reached: Vec<Enr> = (1..=4).map(|host| public_enr(1, host)).collect();
    let handed_out_lately = public_enr(2, 1);
    let without_tcp = enr_with(TEST_CHAIN_ID, |builder| {
        builder.ip4(Ipv4Addr::new(1, 1, 3, 1)).udp4(9223);
    });
    let mut store = BootStore::in_memory();
    let minutes_ago = |minutes: u64| fixed_now() - Duration::from_secs(minutes * 60);
    for (minutes, record) in reached.iter().enumerate() {
        store.add_enr(record.clone());
        reach(&mut store, record, minutes_ago(10 * (minutes as u64 + 1)));
    }
    store.add_enr(handed_out_lately.clone());
    reach(&mut store, &handed_out_lately, minutes_ago(5));
    store.add_enr(without_tcp.clone());
    start_session(&mut store, &without_tcp, minutes_ago(1));
    let mut handed_out = HashMap::from([(handed_out_lately.node_id(), minutes_ago(0))]);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let request = PeerRequest::new(want, {
        let calls = Arc::clone(&calls);
        move |peer_id, _| {
            let mut calls = calls.lock().unwrap();
            calls.push(peer_id);
            calls.len() > 1
        }
    });

    let picked = pick_peers(
        request,
        &store,
        TEST_CHAIN_ID,
        &[],
        &mut handed_out,
        fixed_now(),
        driver_started_at(),
    );

    let peer_ids: Vec<_> =
        reached.iter().map(|record| enr_to_peer_id(record).expect("a secp256k1 key")).collect();
    assert_eq!(*calls.lock().unwrap(), peer_ids[..asked], "gossip was asked about other records");
    assert_eq!(picked, reached[1..asked]);
}

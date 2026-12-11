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

/// Notes in `store` that a session with the node of `record`, which it holds, started at `at`.
fn start_session(store: &mut BootStore, record: &Enr, at: SystemTime) {
    store.session_started(record.node_id(), at, SESSION_GRACE);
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
/// the bootnodes that answer discovery cover. The request caps how many it gets.
#[rstest]
#[case::none(0, 0)]
#[case::some(3, 3)]
#[case::all(10, 5)]
fn test_requested_records_come_by_tier(#[case] want: usize, #[case] expected: usize) {
    let [reached_1, reached_2, session_1, session_2, bootnode] =
        [1, 2, 3, 4, 5].map(|host| public_enr(1, host));
    let mut store = BootStore::in_memory();
    for record in [&reached_1, &reached_2, &session_1, &session_2] {
        store.add_enr(record.clone());
    }
    for record in [&reached_1, &reached_2] {
        reach(&mut store, record, fixed_now());
    }
    for record in [&session_1, &session_2] {
        start_session(&mut store, record, fixed_now());
    }
    let tier = |record: &Enr| {
        [[&reached_1, &reached_2], [&session_1, &session_2], [&bootnode, &bootnode]]
            .iter()
            .position(|tier| tier.contains(&record))
            .expect("a record of the store or a bootnode")
    };

    let picked = pick(request(want), &store, std::slice::from_ref(&bootnode));

    let tiers: Vec<_> = picked.iter().map(tier).collect();
    assert_eq!(tiers, [0, 0, 1, 1, 2][..expected]);
}

/// A tier of the answer to a request.
#[derive(std::fmt::Debug, Clone, Copy)]
enum Tier {
    /// The peers gossip reached since the driver started.
    Reached,
    /// The nodes discovery had a session with since the driver started.
    Sessions,
    /// The bootnodes.
    Bootnodes,
}

/// Within a tier, the records should come in a random order. Not the most recent first: a peer
/// decides when its connection drops, and anyone when sessions start, so the most recent could all
/// be an attacker's. Nor the bootnodes in the order given: every node with the same bootnodes
/// would dial the first one first.
///
/// The chance that one of three records never comes first in 50 requests is `3 * (2/3)^50`, about
/// 5 in a billion.
#[rstest]
#[case::reached(Tier::Reached)]
#[case::sessions(Tier::Sessions)]
#[case::bootnodes(Tier::Bootnodes)]
fn test_each_tier_comes_in_a_random_order(#[case] tier: Tier) {
    let records: Vec<_> = (1..=3).map(|host| public_enr(1, host)).collect();
    let mut store = BootStore::in_memory();
    let mut bootnodes = Vec::new();
    for (minutes_ago, record) in (1..).zip(&records) {
        let at = fixed_now() - Duration::from_secs(minutes_ago * 60);
        match tier {
            Tier::Reached => {
                store.add_enr(record.clone());
                reach(&mut store, record, at);
            }
            Tier::Sessions => {
                store.add_enr(record.clone());
                start_session(&mut store, record, at);
            }
            Tier::Bootnodes => bootnodes.push(record.clone()),
        }
    }

    let mut first = Vec::new();
    for _ in 0..50 {
        let [record] = pick(request(1), &store, &bootnodes).try_into().expect("one record");
        if !first.contains(&record) {
            first.push(record);
        }
    }
    assert_eq!(first.len(), records.len(), "a record never came first");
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
    let record = public_enr(1, 1);
    let mut store = BootStore::in_memory();
    let mut save_reached = |record: &Enr, at: SystemTime| {
        store.add_enr(record.clone());
        reach(&mut store, record, at);
    };
    let mut request = request(1);
    let mut handed_out = HashMap::new();
    let mut bootnodes = Vec::new();
    match unusable {
        Unusable::RejectedByGossip => {
            save_reached(&record, fixed_now());
            request = PeerRequest::new(1, |_, _| false);
        }
        Unusable::HandedOutLately => {
            save_reached(&record, fixed_now());
            handed_out.insert(record.node_id(), fixed_now() - Duration::from_secs(30));
        }
        Unusable::ReachedBeforeStart => {
            save_reached(&record, driver_started_at() - Duration::from_secs(60));
        }
        Unusable::ReachedADayAgo => {
            save_reached(&record, fixed_now() - REDIAL_MAX_AGE - Duration::from_secs(60));
        }
        Unusable::CandidateWithoutSession => {
            store.add_enr(record);
        }
        Unusable::WithoutTcpAddress => {
            bootnodes.push(enr_with(TEST_CHAIN_ID, |builder| {
                builder.ip4(Ipv4Addr::new(1, 1, 1, 1)).udp4(9223);
            }));
        }
        Unusable::OtherChain => {
            save_reached(&enr_at(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 1), fixed_now());
        }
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

/// A bootnode whose record the store holds too, as a peer gossip reached, should be handed out
/// once, in the first tier it is in.
#[test]
fn test_a_saved_bootnode_is_handed_out_once() {
    let bootnode = public_enr(1, 1);
    let mut store = BootStore::in_memory();
    store.add_enr(bootnode.clone());
    reach(&mut store, &bootnode, fixed_now());

    let picked = pick(request(10), &store, std::slice::from_ref(&bootnode));

    assert_eq!(picked, [bootnode]);
}

/// A peer gossip reached too long ago to redial, which discovery had a session with since, should
/// still be handed out, with the nodes discovery had a session with: before the bootnodes.
#[rstest]
#[case::before_the_driver_started(driver_started_at() - Duration::from_secs(60))]
#[case::a_day_ago(fixed_now() - REDIAL_MAX_AGE - Duration::from_secs(60))]
fn test_a_peer_reached_long_ago_comes_with_the_sessions(#[case] reached_at: SystemTime) {
    let [peer, bootnode] = [1, 2].map(|host| public_enr(1, host));
    let mut store = BootStore::in_memory();
    store.add_enr(peer.clone());
    reach(&mut store, &peer, reached_at);
    start_session(&mut store, &peer, fixed_now());

    let picked = pick(request(1), &store, std::slice::from_ref(&bootnode));

    assert_eq!(picked, [peer]);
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
/// The store holds four peers gossip reached, another the driver handed out lately, and a node
/// without a TCP address that had a session. Gossip rejects the first record it is asked about.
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
    for record in reached.iter().chain([&handed_out_lately]) {
        store.add_enr(record.clone());
        reach(&mut store, record, fixed_now());
    }
    store.add_enr(without_tcp.clone());
    start_session(&mut store, &without_tcp, fixed_now());
    let mut handed_out = HashMap::from([(handed_out_lately.node_id(), fixed_now())]);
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

    let peer_id = |record: &Enr| enr_to_peer_id(record).expect("a secp256k1 key");
    let reached_ids: Vec<_> = reached.iter().map(peer_id).collect();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), asked, "gossip was asked about {calls:?}");
    assert!(
        calls.iter().all(|id| reached_ids.contains(id)),
        "gossip was asked about other records"
    );
    let picked_ids: Vec<_> = picked.iter().map(peer_id).collect();
    assert_eq!(picked_ids, calls[1..], "the records gossip accepted, in the order it was asked");
}

use std::collections::HashSet;

use discv5::Enr;
use kona_disc::{Discv5Handler, HandlerRequest, PeerRequest};
use kona_gossip::{ConnectionGater, GossipDriver};
use tokio::sync::mpsc;

/// A network handler used to communicate with the network once it is started.
#[derive(Debug)]
pub struct NetworkHandler {
    /// The gossip driver.
    pub gossip: GossipDriver<ConnectionGater>,
    /// The discovery service, or `None` if discovery is disabled.
    pub discovery: Option<RunningDiscovery>,
    /// The peer score inspector. Is used to ban peers that are below a given threshold.
    pub peer_score_inspector: tokio::time::Interval,
    /// When to ask discovery for peers to dial, if gossip wants more: at discovery's interval, at
    /// most a minute, or `None` if discovery is disabled. The first tick is due at once, so that
    /// gossip asks for peers as soon as it starts. A missed tick is delayed, not made up for.
    pub peer_requests: Option<tokio::time::Interval>,
}

/// A discovery service that was started.
#[derive(Debug)]
pub struct RunningDiscovery {
    /// The handler to send requests to the discovery service.
    pub handler: Discv5Handler,
    /// The receiver of the ENRs it discovers.
    pub enr_receiver: mpsc::Receiver<Enr>,
}

impl NetworkHandler {
    /// Asks discovery for the records of peers to dial, as many as gossip wants, see
    /// [`GossipDriver::discovered_dials_wanted`], and only those it would dial, see
    /// [`GossipDriver::discovered_dial_filter`]. Does nothing if gossip wants none, or discovery
    /// is disabled.
    pub(super) fn request_peers(&self) {
        let Some(discovery) = &self.discovery else {
            return;
        };
        let want = self.gossip.discovered_dials_wanted();
        if want == 0 {
            return;
        }
        let request = PeerRequest::new(want, self.gossip.discovered_dial_filter());
        discovery.handler.request_peers(request);
    }

    pub(super) async fn handle_peer_monitoring(&mut self) {
        // Inspect peer scores and ban peers that are below the threshold.
        let Some(ban_duration) =
            self.gossip.config().peer_monitoring.as_ref().map(|m| m.ban_duration)
        else {
            return;
        };

        // Record the score of every connected peer in the metrics.
        for peer_id in self.gossip.connected_peers() {
            metrics::histogram!(kona_gossip::Metrics::PEER_SCORES)
                .record(self.gossip.peer_score(peer_id));
        }

        // Disconnect the peers, and ban them in discovery too, so it doesn't find them again.
        let peer_ids: HashSet<_> = self.gossip.peers_to_ban().into_iter().collect();
        if peer_ids.is_empty() {
            return;
        }
        for peer_id in &peer_ids {
            self.gossip.ban_peer(*peer_id);
        }

        if let Some(discovery) = &self.discovery &&
            let Err(send_err) = discovery
                .handler
                .sender
                .send(HandlerRequest::BanPeers { peer_ids, ban_duration })
                .await
        {
            warn!(err = ?send_err, "Impossible to send a request to the discovery handler. The channel connection is dropped.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetworkBuilder;
    use alloy_primitives::Address;
    use discv5::ConfigBuilder;
    use enr::CombinedKey;
    use kona_disc::LocalNode;
    use kona_genesis::RollupConfig;
    use kona_gossip::PeerLimits;
    use libp2p::{Multiaddr, identity::Keypair};
    use std::{
        net::{IpAddr, Ipv4Addr, SocketAddr},
        time::Duration,
    };

    /// A network on loopback, with discovery and an in-memory bootstore.
    fn loopback_network() -> NetworkBuilder {
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let gossip_addr: Multiaddr = "/ip4/127.0.0.1/tcp/0".parse().unwrap();
        NetworkBuilder::new(
            RollupConfig::default(),
            Address::random(),
            gossip_addr,
            Keypair::generate_secp256k1(),
            LocalNode::new(secret_key, loopback, 0, 0),
            ConfigBuilder::new(SocketAddr::new(loopback, 0).into()).build(),
        )
    }

    /// A started network on loopback, without discovery, whose gossip wants up to `lo` peers.
    async fn network_with_lo(lo: usize) -> NetworkHandler {
        let limits = PeerLimits::new(lo, 10, Duration::from_secs(30)).expect("valid limits");
        loopback_network()
            .with_discovery_enabled(false)
            .with_peer_limits(limits)
            .build()
            .expect("the network builds")
            .start()
            .await
            .expect("the network starts")
    }

    /// Gives `network` a stand-in for discovery, and returns the receiver of the requests sent to
    /// it.
    fn with_discovery(network: &mut NetworkHandler) -> mpsc::Receiver<HandlerRequest> {
        let (sender, requests) = mpsc::channel(1);
        let (_, enr_receiver) = mpsc::channel(1);
        network.discovery =
            Some(RunningDiscovery { handler: Discv5Handler::new(0, sender), enr_receiver });
        requests
    }

    /// Gossip asks discovery for as many peers as it wants, and nothing without discovery.
    #[tokio::test]
    async fn test_gossip_asks_discovery_for_the_peers_it_wants() {
        let mut network = network_with_lo(3).await;
        network.request_peers();
        let mut requests = with_discovery(&mut network);

        network.request_peers();

        let Ok(HandlerRequest::RequestPeers(request)) = requests.try_recv() else {
            panic!("gossip didn't ask discovery for peers");
        };
        assert_eq!(request.want(), 3);
    }

    /// Gossip asks discovery for no peers once it has `lo` peers it dialed.
    #[tokio::test]
    async fn test_gossip_asks_for_no_peers_at_lo() {
        let mut network = network_with_lo(1).await;
        let mut peer = network_with_lo(1).await;
        let peer_id = *peer.gossip.local_peer_id();
        network.gossip.dial_multiaddr(peer.gossip.peer_addr()).expect("dial");
        let connect = async {
            while !network.gossip.is_connected(&peer_id) {
                tokio::select! {
                    Some(event) = network.gossip.next() => { network.gossip.handle_event(event); }
                    Some(event) = peer.gossip.next() => { peer.gossip.handle_event(event); }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), connect).await.expect("the peers connect");
        let mut requests = with_discovery(&mut network);

        network.request_peers();

        assert!(requests.try_recv().is_err(), "gossip asked for peers at lo");
    }

    /// Gossip asks discovery for peers at discovery's interval, but at least once a minute, as
    /// often as discovery handed over its saved records before gossip asked for them.
    #[rstest::rstest]
    #[case::discovery_interval(5, 5)]
    #[case::at_most_a_minute(300, 60)]
    #[tokio::test]
    async fn test_gossip_asks_for_peers_at_least_once_a_minute(
        #[case] discovery_secs: u64,
        #[case] request_secs: u64,
    ) {
        let network = loopback_network()
            .with_discovery_interval(Duration::from_secs(discovery_secs))
            .build()
            .expect("the network builds")
            .start()
            .await
            .expect("the network starts");

        let period = network.peer_requests.as_ref().map(tokio::time::Interval::period);

        assert_eq!(period, Some(Duration::from_secs(request_secs)));
    }
}

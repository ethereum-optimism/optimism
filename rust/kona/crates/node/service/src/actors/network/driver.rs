use kona_disc::{AdvertiseTcpPortError, Discv5Driver};
use kona_gossip::{ConnectionGater, GossipDriverStarter, StartError};
use std::time::Duration;
use tokio::time::MissedTickBehavior;

use crate::actors::network::handler::{NetworkHandler, RunningDiscovery};

/// How often the network inspects peer scores and bans the peers below the threshold, see
/// [`NetworkHandler::handle_peer_monitoring`], while peer monitoring is enabled.
const PEER_SCORE_INSPECT_INTERVAL: Duration = Duration::from_secs(15);

/// The longest gossip waits between requests for peers while it wants more, whatever discovery's
/// interval: as often as discovery handed gossip its saved records before gossip asked for them,
/// so that a slower lookup interval doesn't slow down redialing the peers gossip lost.
const PEER_REQUEST_MAX_INTERVAL: Duration = Duration::from_secs(60);

/// A network driver. This is the driver that is used to start the network.
#[derive(Debug)]
pub struct NetworkDriver {
    /// The gossip driver, started with the network.
    pub gossip: GossipDriverStarter<ConnectionGater>,
    /// The discovery driver, or `None` if discovery is disabled.
    pub discovery: Option<Discv5Driver>,
}

/// An error from the [`NetworkDriver`].
#[derive(Debug, thiserror::Error)]
pub enum NetworkDriverError {
    /// An error occurred starting the libp2p Swarm.
    #[error("error starting libp2p Swarm")]
    GossipStartError(#[from] StartError),
    /// The TCP port gossip bound could not be advertised in the ENR.
    #[error("error advertising the gossip TCP port")]
    AdvertiseTcpPort(#[from] AdvertiseTcpPortError),
}

impl NetworkDriver {
    /// Starts the network.
    pub async fn start(self) -> Result<NetworkHandler, NetworkDriverError> {
        // Gossip asks discovery for peers as often as discovery looks for them, or more often.
        let peer_request_interval = self
            .discovery
            .as_ref()
            .map(|discovery| discovery.interval.min(PEER_REQUEST_MAX_INTERVAL));

        // Start the libp2p Swarm.
        let gossip = self.gossip.start().await?;
        let gossip_listen_addr = gossip.peer_addr().transport_addr();

        // Start the discovery service, advertising the TCP port gossip bound.
        let discovery = match self.discovery {
            Some(discovery) => {
                discovery.advertise_gossip_tcp_port(&gossip_listen_addr)?;
                let (handler, enr_receiver) = discovery.start();
                Some(RunningDiscovery { handler, enr_receiver })
            }
            None => {
                info!(target: "node::p2p", "Discovery is disabled");
                None
            }
        };

        let peer_score_inspector = tokio::time::interval(PEER_SCORE_INSPECT_INTERVAL);

        let peer_requests = peer_request_interval.map(|period| {
            let mut peer_requests = tokio::time::interval(period);
            peer_requests.set_missed_tick_behavior(MissedTickBehavior::Delay);
            peer_requests
        });

        Ok(NetworkHandler { gossip, discovery, peer_score_inspector, peer_requests })
    }
}

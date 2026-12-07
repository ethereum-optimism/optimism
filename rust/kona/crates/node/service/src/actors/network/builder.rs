//! Network Builder Module.

use alloy_primitives::Address;
use discv5::Config as Discv5Config;
use kona_disc::{Discv5Builder, LocalNode};
use kona_genesis::RollupConfig;
use kona_gossip::{GaterConfig, GossipDriverBuilder, GossipTransport, PeerAddr, PeerLimits};
use kona_peers::{AllowedSubnets, BootNodes, BootStoreFile, PeerMonitoring, PeerScoreLevel};
use libp2p::{Multiaddr, identity::Keypair};
use std::time::Duration;
use tokio::sync::watch;

use crate::{
    NetworkBuilderError,
    actors::network::{NetworkConfig, NetworkDriver},
};

/// Constructs a [`NetworkDriver`] for the OP Stack Consensus Layer.
#[derive(Debug)]
pub struct NetworkBuilder {
    /// The discovery driver.
    pub(super) discovery: Discv5Builder,
    /// Whether to build and run discovery.
    pub(super) discovery_enabled: bool,
    /// The gossip driver.
    pub(super) gossip: GossipDriverBuilder,
}

impl From<NetworkConfig> for NetworkBuilder {
    fn from(config: NetworkConfig) -> Self {
        Self::new(
            config.rollup_config,
            config.unsafe_block_signer,
            config.gossip_address,
            config.keypair,
            config.discovery_address,
            config.discovery_config,
        )
        .with_discovery_enabled(config.discovery_enabled)
        .with_discovery_randomize(config.discovery_randomize)
        .with_bootstore(config.bootstore)
        .with_bootnodes(config.bootnodes)
        .with_static_peers(config.static_peers)
        .with_allowed_subnets(config.allowed_subnets)
        .with_discovery_interval(config.discovery_interval)
        .with_gossip_config(config.gossip_config)
        .with_peer_scoring(config.scoring)
        .with_peer_monitoring(config.monitor_peers)
        .with_topic_scoring(config.topic_scoring)
        .with_gater_config(config.gater_config)
        .with_peer_limits(config.peer_limits)
    }
}

impl NetworkBuilder {
    /// Creates a new [`NetworkBuilder`].
    pub fn new(
        rollup_config: RollupConfig,
        unsafe_block_signer: Address,
        gossip_addr: Multiaddr,
        keypair: Keypair,
        discovery_address: LocalNode,
        discovery_config: discv5::Config,
    ) -> Self {
        Self {
            discovery: Discv5Builder::new(
                discovery_address,
                rollup_config.l2_chain_id.id(),
                discovery_config,
            ),
            discovery_enabled: true,
            gossip: GossipDriverBuilder::new(
                rollup_config,
                unsafe_block_signer,
                gossip_addr,
                keypair,
            ),
        }
    }

    /// Sets whether to build and run discovery. Without it, the node binds no UDP socket, and the
    /// discovery settings are ignored.
    pub fn with_discovery_enabled(self, discovery_enabled: bool) -> Self {
        Self { discovery_enabled, ..self }
    }

    /// Sets the [`GossipTransport`] the gossip swarm listens and dials on.
    pub fn with_gossip_transport(self, transport: GossipTransport) -> Self {
        Self { gossip: self.gossip.with_transport(transport), ..self }
    }

    /// Sets the configuration for the connection gater.
    pub fn with_gater_config(self, config: GaterConfig) -> Self {
        Self { gossip: self.gossip.with_gater_config(config), ..self }
    }

    /// Sets how many unprotected peers gossip keeps connected.
    pub fn with_peer_limits(self, peer_limits: PeerLimits) -> Self {
        Self { gossip: self.gossip.with_peer_limits(peer_limits), ..self }
    }

    /// Sets the receiver of the unsafe block signer [`Address`] that gossiped blocks must be signed
    /// by, so that validation follows its current value instead of the address given to
    /// [`Self::new`].
    pub fn with_unsafe_block_signer(self, signer: watch::Receiver<Address>) -> Self {
        Self { gossip: self.gossip.with_unsafe_block_signer_receiver(signer), ..self }
    }

    /// Sets the bootstore path for the [`Discv5Builder`].
    pub fn with_bootstore(self, bootstore: Option<BootStoreFile>) -> Self {
        Self { discovery: self.discovery.with_bootstore_file(bootstore), ..self }
    }

    /// Sets the interval at which to randomize discovery peers.
    pub fn with_discovery_randomize(self, randomize: Option<Duration>) -> Self {
        Self { discovery: self.discovery.with_discovery_randomize(randomize), ..self }
    }

    /// Sets the peers to dial at startup and keep connected.
    pub fn with_static_peers(self, static_peers: Vec<PeerAddr>) -> Self {
        Self { gossip: self.gossip.with_static_peers(static_peers), ..self }
    }

    /// Restricts the node to `allowed_subnets`: gossip connects only with addresses in them, in
    /// either direction, and discovery uses only records in them.
    pub fn with_allowed_subnets(self, allowed_subnets: AllowedSubnets) -> Self {
        Self {
            discovery: self.discovery.with_allowed_subnets(allowed_subnets.clone()),
            gossip: self.gossip.with_allowed_subnets(allowed_subnets),
            ..self
        }
    }

    /// Sets the initial bootnodes to add to the bootstore.
    pub fn with_bootnodes(self, bootnodes: BootNodes) -> Self {
        Self { discovery: self.discovery.with_bootnodes(bootnodes), ..self }
    }

    /// Sets the peer scoring based on the given [`PeerScoreLevel`].
    pub fn with_peer_scoring(self, level: PeerScoreLevel) -> Self {
        Self { gossip: self.gossip.with_peer_scoring(level), ..self }
    }

    /// Sets topic scoring for the [`GossipDriverBuilder`].
    pub fn with_topic_scoring(self, topic_scoring: bool) -> Self {
        Self { gossip: self.gossip.with_topic_scoring(topic_scoring), ..self }
    }

    /// Sets the peer monitoring for the [`GossipDriverBuilder`].
    pub fn with_peer_monitoring(self, peer_monitoring: Option<PeerMonitoring>) -> Self {
        Self { gossip: self.gossip.with_peer_monitoring(peer_monitoring), ..self }
    }

    /// Sets the discovery interval for the [`Discv5Builder`].
    pub fn with_discovery_interval(self, interval: tokio::time::Duration) -> Self {
        Self { discovery: self.discovery.with_interval(interval), ..self }
    }

    /// Sets how often the [`Discv5Builder`]'s driver saves the bootstore, and hands its records
    /// to gossip again.
    pub fn with_discovery_store_interval(self, interval: Duration) -> Self {
        Self { discovery: self.discovery.with_store_interval(interval), ..self }
    }

    /// Sets the address for the [`Discv5Builder`].
    pub fn with_discovery_address(self, address: LocalNode) -> Self {
        Self { discovery: self.discovery.with_local_node(address), ..self }
    }

    /// Sets the gossipsub config for the [`GossipDriverBuilder`].
    pub fn with_gossip_config(self, config: libp2p::gossipsub::Config) -> Self {
        Self { gossip: self.gossip.with_config(config), ..self }
    }

    /// Sets the [`Discv5Config`] for the [`Discv5Builder`].
    pub fn with_discovery_config(self, config: Discv5Config) -> Self {
        Self { discovery: self.discovery.with_discovery_config(config), ..self }
    }

    /// Sets the gossip address for the [`GossipDriverBuilder`].
    pub fn with_gossip_address(self, addr: Multiaddr) -> Self {
        Self { gossip: self.gossip.with_address(addr), ..self }
    }

    /// Sets the timeout for the [`GossipDriverBuilder`].
    pub fn with_timeout(self, timeout: Duration) -> Self {
        Self { gossip: self.gossip.with_timeout(timeout), ..self }
    }

    /// Builds the [`NetworkDriver`].
    pub fn build(self) -> Result<NetworkDriver, NetworkBuilderError> {
        let Self { discovery, discovery_enabled, gossip } = self;
        let gossip = gossip.build()?;
        // Not even built when disabled, since building can bind the UDP socket.
        let discovery = discovery_enabled.then(|| discovery.build()).transpose()?;

        Ok(NetworkDriver { gossip, discovery })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_chains::Chain;
    use discv5::{ConfigBuilder, ListenConfig};
    use enr::CombinedKey;
    use libp2p::gossipsub::IdentTopic;
    use rstest::rstest;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[derive(Debug)]
    struct NetworkBuilderParams {
        rollup_config: RollupConfig,
        signer: Address,
    }

    impl Default for NetworkBuilderParams {
        fn default() -> Self {
            Self { rollup_config: RollupConfig::default(), signer: Address::random() }
        }
    }

    fn network_builder(params: NetworkBuilderParams) -> NetworkBuilder {
        let keypair = Keypair::generate_secp256k1();
        let signer = params.signer;
        let gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9099);
        let mut gossip_addr = Multiaddr::from(gossip.ip());
        gossip_addr.push(libp2p::multiaddr::Protocol::Tcp(gossip.port()));

        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };

        let discovery_address =
            LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098, 9098);

        let discovery_config =
            ConfigBuilder::new(ListenConfig::from_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098))
                .build();

        NetworkBuilder::new(
            params.rollup_config,
            signer,
            gossip_addr,
            keypair,
            discovery_address,
            discovery_config,
        )
    }

    #[test]
    fn test_build_simple_succeeds() {
        let signer = Address::random();
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let disc_listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9097);
        let disc_enr = LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098, 9098);
        let gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9099);
        let mut gossip_addr = Multiaddr::from(gossip.ip());
        gossip_addr.push(libp2p::multiaddr::Protocol::Tcp(gossip.port()));

        let driver = network_builder(NetworkBuilderParams {
            rollup_config: RollupConfig {
                l2_chain_id: Chain::optimism_mainnet(),
                ..Default::default()
            },
            signer,
        })
        .with_gossip_address(gossip_addr.clone())
        .with_discovery_address(disc_enr)
        .with_discovery_config(ConfigBuilder::new(disc_listen.into()).build())
        .build()
        .unwrap();

        // Driver Assertions
        let id = 10;
        assert_eq!(driver.gossip.addr(), &gossip_addr);
        let discovery = driver.discovery.unwrap();
        assert_eq!(discovery.chain_id, id);
        assert_eq!(discovery.disc.local_enr().tcp4().unwrap(), 9098);

        // Block Handler Assertions
        assert_eq!(driver.gossip.handler().rollup_config.l2_chain_id, id);
        let v1 = IdentTopic::new(format!("/optimism/{id}/0/blocks"));
        println!("{:?}", driver.gossip.handler().blocks_v1_topic);
        assert_eq!(driver.gossip.handler().blocks_v1_topic.hash(), v1.hash());
        let v2 = IdentTopic::new(format!("/optimism/{id}/1/blocks"));
        assert_eq!(driver.gossip.handler().blocks_v2_topic.hash(), v2.hash());
        let v3 = IdentTopic::new(format!("/optimism/{id}/2/blocks"));
        assert_eq!(driver.gossip.handler().blocks_v3_topic.hash(), v3.hash());
        let v4 = IdentTopic::new(format!("/optimism/{id}/3/blocks"));
        assert_eq!(driver.gossip.handler().blocks_v4_topic.hash(), v4.hash());
    }

    #[test]
    fn test_build_network_custom_configs() {
        let gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9099);
        let mut gossip_addr = Multiaddr::from(gossip.ip());
        gossip_addr.push(libp2p::multiaddr::Protocol::Tcp(gossip.port()));

        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };

        let disc = LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9097, 9097);
        let discovery_config =
            ConfigBuilder::new(ListenConfig::from_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098))
                .build();
        let driver = network_builder(Default::default())
            .with_gossip_address(gossip_addr)
            .with_discovery_address(disc)
            .with_discovery_config(discovery_config)
            .build()
            .unwrap();

        assert_eq!(driver.discovery.unwrap().disc.local_enr().tcp4().unwrap(), 9097);
    }

    /// Disabled discovery isn't built, so its settings don't matter: an advertised UDP port with a
    /// listen port of 0 fails the build only if discovery is enabled.
    #[test]
    fn test_build_without_discovery_ignores_its_settings() {
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let builder = || {
            network_builder(Default::default())
                .with_discovery_address(LocalNode::new(secret_key.clone(), ip, 9097, 9097))
                .with_discovery_config(ConfigBuilder::new(ListenConfig::from_ip(ip, 0)).build())
        };

        assert!(builder().build().is_err());
        let driver = builder().with_discovery_enabled(false).build().unwrap();
        assert!(driver.discovery.is_none());
    }

    /// Nor is its bootstore opened, so a bootstore that can't be opened, here a directory, fails
    /// the build only if discovery is enabled.
    #[test]
    fn test_build_without_discovery_ignores_its_bootstore() {
        let dir = tempfile::tempdir().unwrap();
        let builder = || {
            network_builder(Default::default())
                .with_bootstore(Some(BootStoreFile::Custom(dir.path().to_path_buf())))
        };

        let err = builder().build().unwrap_err();
        assert!(
            matches!(
                err,
                NetworkBuilderError::DiscoveryDriverBuilder(
                    kona_disc::Discv5BuilderError::Bootstore(_)
                )
            ),
            "{err}"
        );
        let driver = builder().with_discovery_enabled(false).build().unwrap();
        assert!(driver.discovery.is_none());
    }

    /// A network starts without discovery, and its handler then holds none.
    #[tokio::test]
    async fn test_start_without_discovery() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let handler = network_builder(Default::default())
            .with_gossip_address(Multiaddr::from(ip).with(libp2p::multiaddr::Protocol::Tcp(0)))
            .with_discovery_enabled(false)
            .build()
            .unwrap()
            .start()
            .await
            .unwrap();

        assert!(handler.discovery.is_none());
    }

    /// Once a node starts, its ENR advertises the TCP port gossip bound, and keeps the IP it
    /// listens on, if specific. A node listening on all interfaces doesn't know which of its
    /// addresses peers can reach, so it advertises no IP.
    #[rstest]
    #[case::all_interfaces(Ipv4Addr::UNSPECIFIED, None)]
    #[case::loopback(Ipv4Addr::LOCALHOST, Some(Ipv4Addr::LOCALHOST))]
    #[tokio::test]
    async fn test_start_advertises_only_a_specific_ip(
        #[case] ip: Ipv4Addr,
        #[case] advertised: Option<Ipv4Addr>,
    ) {
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let ip = IpAddr::V4(ip);
        let handler = network_builder(Default::default())
            .with_gossip_address(Multiaddr::from(ip).with(libp2p::multiaddr::Protocol::Tcp(0)))
            .with_discovery_address(LocalNode::new(secret_key, ip, 0, 0))
            .with_discovery_config(ConfigBuilder::new(ListenConfig::from_ip(ip, 0)).build())
            .build()
            .unwrap()
            .start()
            .await
            .unwrap();

        let bound_tcp_port = handler.gossip.peer_addr().tcp_port().expect("gossip listens on TCP");
        let enr = handler.discovery.unwrap().handler.local_enr().await.unwrap();

        assert_eq!(enr.ip4(), advertised);
        assert_eq!(enr.tcp4(), Some(bound_tcp_port));
    }
}

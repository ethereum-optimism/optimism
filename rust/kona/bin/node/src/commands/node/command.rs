//! Node Subcommand.

use crate::{
    cli_metrics::{CliMetrics, init_rollup_config_metrics},
    flags::{
        DerivationDelegateArgs, GlobalArgs, L1ClientArgs, L2ClientArgs, P2PArgs, RpcArgs,
        SequencerArgs,
    },
};
use alloy_provider::RootProvider;
use alloy_rpc_types_engine::JwtSecret;
use anyhow::{Context as _, Result, bail};
use backon::{ExponentialBuilder, Retryable};
use clap::Parser;
use kona_cli::{LogConfig, MetricsArgs};
use kona_genesis::{L1ChainConfig, RollupConfig};
use kona_interop::DependencySet;
use kona_node_service::{EngineConfig, L1ConfigBuilder, NodeMode, RollupNodeBuilder};
use kona_providers_alloy::AlloyChainProvider;
use kona_registry::{DEPENDENCY_SETS, L1Config, scr_rollup_config_by_alloy_ident};
use kona_safedb::{SafeDatabase, SafeDb};
use kona_sources::rpc;
use op_alloy_network::Optimism;
use op_alloy_provider::ext::engine::OpEngineApi;
use serde_json::{Value, from_reader, from_value};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use strum::IntoEnumIterator;
use tracing::{debug, error, info};
use url::Url;

/// How many headers, receipt sets and blocks the node's L1 client caches.
const L1_PROVIDER_CACHE_SIZE: NonZeroUsize = NonZeroUsize::new(1024).unwrap();

/// Builds the node's one L1 client. Every component reads L1 through a clone, sharing its caches
/// and trust setting.
///
/// Every request is bounded by [`rpc::TIMEOUT`], so a stalled endpoint fails its
/// caller instead of hanging it. This is the only bound on L1 reads: the components do not bound
/// their own. Metrics wrap the deadline, so a timeout is recorded as a transport error.
pub(super) fn l1_client(url: Url, trust_rpc: bool) -> AlloyChainProvider {
    AlloyChainProvider::new(rpc::l1(url), L1_PROVIDER_CACHE_SIZE, trust_rpc)
}

/// A JWT token validation error.
#[derive(Debug, thiserror::Error)]
pub(super) enum JwtValidationError {
    #[error("JWT signature is invalid")]
    InvalidSignature,
    #[error("Failed to exchange capabilities with engine: {0}")]
    CapabilityExchange(String),
}

/// Command-line interface for running a Kona rollup node.
///
/// The `NodeCommand` struct defines all the configuration options needed to start and run
/// a rollup node in the Kona ecosystem. It supports multiple node modes including validator
/// and sequencer modes, and provides comprehensive networking and RPC configuration options.
///
/// # Node Modes
///
/// The node can operate in different modes:
/// - **Validator**: Validates L2 blocks and participates in consensus
/// - **Sequencer**: Sequences transactions and produces L2 blocks
///
/// # Configuration Sources
///
/// Configuration can be provided through:
/// - Command-line arguments
/// - Environment variables (prefixed with `KONA_NODE_`)
/// - Configuration files (for rollup config)
///
/// # Examples
///
/// ```bash
/// # Run as validator with default settings
/// kona node --l1-eth-rpc http://localhost:8545 \
///           --l1-beacon http://localhost:5052 \
///           --l2-engine-rpc http://localhost:8551
///
/// # Run as sequencer with custom JWT secret. The sequencer boots stopped and builds no
/// # blocks until it is started with the `admin_startSequencer` RPC, unless
/// # `--sequencer.start` is set.
/// kona node --mode sequencer \
///           --l1-eth-rpc http://localhost:8545 \
///           --l1-beacon http://localhost:5052 \
///           --l2-engine-rpc http://localhost:8551 \
///           --l2-engine-jwt-secret /path/to/jwt.hex \
///           --p2p.sequencer.key.path /path/to/p2p-sequencer.key
/// ```
#[derive(Parser, Debug, Clone)]
#[command(about = "Runs the consensus node")]
pub struct NodeCommand {
    /// The mode to run the node in.
    #[arg(
        long = "mode",
        default_value_t = NodeMode::Validator,
        env = "KONA_NODE_MODE",
        help = format!(
            "The mode to run the node in. Supported modes are: {}",
            NodeMode::iter()
                .map(|mode| format!("\"{}\"", mode.to_string()))
                .collect::<Vec<_>>()
                .join(", ")
        )
    )]
    pub node_mode: NodeMode,

    /// L1 RPC CLI arguments.
    #[clap(flatten)]
    pub l1_rpc_args: L1ClientArgs,

    /// L2 engine CLI arguments.
    #[clap(flatten)]
    pub l2_client_args: L2ClientArgs,

    /// Optional derivation delegation client.
    #[clap(flatten)]
    pub derivation_delegate_args: DerivationDelegateArgs,

    /// Path to a custom L2 rollup configuration file
    /// (overrides the default rollup configuration from the registry)
    #[arg(long, visible_alias = "rollup-cfg", env = "KONA_NODE_ROLLUP_CONFIG")]
    pub l2_config_file: Option<PathBuf>,
    /// Path to a custom L1 chain configuration or genesis file
    /// (overrides the default L1 configuration from the registry)
    #[arg(long, visible_alias = "rollup-l1-cfg", env = "KONA_NODE_L1_CHAIN_CONFIG")]
    pub l1_config_file: Option<PathBuf>,
    /// Path to a JSON file describing the interop dependency set for this
    /// chain. Mirrors op-node's `--interop.dependency-set`. When unset, the
    /// dependency set comes from the superchain-registry. Required when the
    /// rollup config schedules the Lagoon hardfork and the registry has no
    /// dependency set for the chain; the node refuses to start otherwise,
    /// rather than risk silent state divergence at Lagoon activation.
    #[arg(long = "interop.dependency-set", env = "KONA_NODE_INTEROP_DEPENDENCY_SET")]
    pub interop_dependency_set: Option<PathBuf>,
    /// Path of the database recording the L2 safe head reached as of each L1 block, as served
    /// by `optimism_safeHeadAtL1Block`. Nothing is recorded when unset.
    #[arg(long = "safedb.path", env = "KONA_NODE_SAFEDB_PATH")]
    pub safedb_path: Option<PathBuf>,
    /// Number of L1 blocks to keep behind the L1 head before deriving L2 data.
    /// Reorgs are supported, but may be slow to recover from.
    #[arg(long = "verifier.l1-confs", env = "KONA_NODE_VERIFIER_L1_CONFS", default_value_t = 0)]
    pub verifier_l1_confs: u64,
    /// P2P CLI arguments.
    #[command(flatten)]
    pub p2p_flags: P2PArgs,
    /// RPC CLI arguments.
    #[command(flatten)]
    pub rpc_flags: RpcArgs,
    /// SEQUENCER CLI arguments.
    #[command(flatten)]
    pub sequencer_flags: SequencerArgs,
}

impl Default for NodeCommand {
    fn default() -> Self {
        Self {
            l1_rpc_args: L1ClientArgs::default(),
            l2_client_args: L2ClientArgs::default(),
            derivation_delegate_args: DerivationDelegateArgs::default(),
            l2_config_file: None,
            l1_config_file: None,
            interop_dependency_set: None,
            safedb_path: None,
            verifier_l1_confs: 0,
            node_mode: NodeMode::Validator,
            p2p_flags: P2PArgs::default(),
            rpc_flags: RpcArgs::default(),
            sequencer_flags: SequencerArgs::default(),
        }
    }
}

impl NodeCommand {
    /// Initializes the logging system based on global arguments.
    pub fn init_logs(&self, args: &GlobalArgs) -> anyhow::Result<()> {
        // Filter out discovery warnings since they're very very noisy.
        let filter = tracing_subscriber::EnvFilter::from_default_env()
            .add_directive("discv5=error".parse()?);

        LogConfig::new(args.log_args.clone()).init_tracing_subscriber(Some(filter))?;
        Ok(())
    }

    /// Initializes CLI metrics for the Node subcommand.
    pub fn init_cli_metrics(&self, args: &MetricsArgs) -> anyhow::Result<()> {
        if !args.enabled {
            debug!("CLI metrics are disabled");
            return Ok(());
        }
        metrics::gauge!(
            CliMetrics::IDENTIFIER,
            &[
                (CliMetrics::P2P_PEER_SCORING_LEVEL, self.p2p_flags.scoring.to_string()),
                (CliMetrics::P2P_TOPIC_SCORING_ENABLED, self.p2p_flags.topic_scoring.to_string()),
                (CliMetrics::P2P_BANNING_ENABLED, self.p2p_flags.ban_enabled.to_string()),
                (
                    CliMetrics::P2P_PEER_REDIALING,
                    self.p2p_flags.peer_redial.unwrap_or(0).to_string()
                ),
                (CliMetrics::P2P_FLOOD_PUBLISH, self.p2p_flags.gossip_flood_publish.to_string()),
                (CliMetrics::P2P_DISCOVERY_INTERVAL, self.p2p_flags.discovery_interval.to_string()),
                (
                    CliMetrics::P2P_ADVERTISE_IP,
                    self.p2p_flags
                        .advertise_ip
                        .map(|ip| ip.to_string())
                        .unwrap_or_else(|| String::from("0.0.0.0"))
                ),
                (
                    CliMetrics::P2P_ADVERTISE_TCP_PORT,
                    self.p2p_flags
                        .advertise_tcp_port
                        .filter(|&p| p != 0)
                        .map_or_else(|| "auto".to_string(), |p| p.to_string())
                ),
                (
                    CliMetrics::P2P_ADVERTISE_UDP_PORT,
                    self.p2p_flags
                        .advertise_udp_port
                        .filter(|&p| p != 0)
                        .map_or_else(|| "auto".to_string(), |p| p.to_string())
                ),
                (CliMetrics::P2P_PEERS_LO, self.p2p_flags.peers_lo.to_string()),
                (CliMetrics::P2P_PEERS_HI, self.p2p_flags.peers_hi.to_string()),
                (CliMetrics::P2P_GOSSIP_MESH_D, self.p2p_flags.gossip_mesh_d.to_string()),
                (CliMetrics::P2P_GOSSIP_MESH_D_LO, self.p2p_flags.gossip_mesh_dlo.to_string()),
                (CliMetrics::P2P_GOSSIP_MESH_D_HI, self.p2p_flags.gossip_mesh_dhi.to_string()),
                (CliMetrics::P2P_GOSSIP_MESH_D_LAZY, self.p2p_flags.gossip_mesh_dlazy.to_string()),
                (CliMetrics::P2P_BAN_DURATION, self.p2p_flags.ban_duration.to_string()),
            ]
        )
        .set(1);
        Ok(())
    }

    /// Check if the error is related to JWT signature validation
    pub(super) fn is_jwt_signature_error(error: &dyn std::error::Error) -> bool {
        let mut source = Some(error);
        while let Some(err) = source {
            let err_str = err.to_string().to_lowercase();
            if err_str.contains("signature invalid") ||
                (err_str.contains("jwt") && err_str.contains("invalid")) ||
                err_str.contains("unauthorized") ||
                err_str.contains("authentication failed")
            {
                return true;
            }
            source = err.source();
        }
        false
    }

    /// Helper to check JWT signature error from `anyhow::Error` (for retry condition)
    pub(super) fn is_jwt_signature_error_from_anyhow(error: &anyhow::Error) -> bool {
        Self::is_jwt_signature_error(error.as_ref() as &dyn std::error::Error)
    }

    /// Builds the node's one authenticated engine connection, bounding each request by
    /// `--l2-engine-timeout`.
    fn engine_connection(&self) -> anyhow::Result<RootProvider<Optimism>> {
        let jwt_secret = self.l2_jwt_secret()?;
        let timeout = Duration::from_millis(self.l2_client_args.l2_engine_timeout);
        Ok(rpc::engine(self.l2_client_args.l2_engine_rpc.clone(), jwt_secret, timeout))
    }

    /// Builds the node's one authenticated engine connection and validates the JWT secret by
    /// exchanging capabilities over it. Since the engine rejects a request signed with the wrong
    /// secret, this ensures that the secret passed as a cli arg is correct before the node starts.
    pub async fn connect_engine(&self) -> anyhow::Result<RootProvider<Optimism>> {
        let engine = self.engine_connection()?;

        let exchange = || async {
            match engine.exchange_capabilities(vec![]).await {
                Ok(_) => {
                    debug!("Successfully exchanged capabilities with engine");
                    Ok(())
                }
                Err(e) => {
                    if Self::is_jwt_signature_error(&e) {
                        error!(
                            "Engine API JWT secret differs from the one specified by --l2.jwt-secret/--l2.jwt-secret-encoded"
                        );
                        error!(
                            "Ensure that the JWT secret file specified is correct (by default it is `{DEFAULT_L2_JWT_SECRET_FILE}` in the current directory)"
                        );
                        return Err(JwtValidationError::InvalidSignature.into());
                    }
                    Err(JwtValidationError::CapabilityExchange(e.to_string()).into())
                }
            }
        };

        exchange
            .retry(ExponentialBuilder::default())
            .when(|e| !Self::is_jwt_signature_error_from_anyhow(e))
            .notify(|_, duration| {
                debug!("Retrying engine capability handshake after {duration:?}");
            })
            .await?;
        Ok(engine)
    }

    /// Run the Node subcommand.
    pub async fn run(self, args: &GlobalArgs) -> anyhow::Result<()> {
        let sequencer_config = self.sequencer_flags.config()?;
        let cfg = self.get_l2_config(args)?;
        if cfg.is_alt_da_enabled() {
            bail!("kona-node does not support alt-DA chains");
        }

        info!(
            target: "rollup_node",
            chain_id = cfg.l2_chain_id.id(),
            "Starting rollup node services"
        );
        info!(
            target: "rollup_node",
            hardforks = %cfg.hardforks,
            "Hardfork schedule"
        );

        rpc::describe();
        let l1_provider =
            l1_client(self.l1_rpc_args.l1_eth_rpc.clone(), self.l1_rpc_args.l1_trust_rpc);
        let l1_config = L1ConfigBuilder {
            chain_config: self.get_l1_config(cfg.l1_chain_id)?,
            provider: l1_provider.clone(),
            beacon: self.l1_rpc_args.l1_beacon.clone(),
            slot_duration_override: self.l1_rpc_args.l1_slot_duration_override,
            epoch_poll_interval: Duration::from_secs(self.l1_rpc_args.l1_epoch_poll_interval),
        };

        // If metrics are enabled, initialize the global cli metrics.
        args.metrics.enabled.then(|| init_rollup_config_metrics(&cfg));

        let engine = self.connect_engine().await?;

        self.p2p_flags.check_ports()?;
        let p2p_config = self.p2p_flags.clone().config(&cfg, args, Some(&l1_provider)).await?;
        let rpc_config = self.rpc_flags.clone().into();

        let engine_config =
            EngineConfig { config: Arc::new(cfg.clone()), mode: self.node_mode, provider: engine };

        let dependency_set = self.load_dependency_set(&cfg)?;
        let safe_db = self.open_safe_db()?;
        let derivation_delegate_url = self.derivation_delegate_args.l2_follow_source;
        if safe_db.is_some() && derivation_delegate_url.is_some() {
            bail!(
                "--safedb.path cannot be combined with --l2-follow-source: a Light CL derives \
                 nothing itself, so the record would never be written and would be served stale"
            );
        }

        RollupNodeBuilder::new(
            crate::version::version().to_owned(),
            cfg,
            l1_config,
            engine_config,
            p2p_config,
            rpc_config,
        )
        .with_sequencer_config(sequencer_config)
        .with_derivation_delegate_url(derivation_delegate_url)
        .with_dependency_set(dependency_set)
        .with_safe_db(safe_db)
        .with_verifier_l1_confs(self.verifier_l1_confs)
        .build()
        .start()
        .await
        .map_err(|e| {
            error!(target: "rollup_node", "Failed to start rollup node service: {e}");
            anyhow::anyhow!("{e}")
        })?;

        Ok(())
    }

    /// Opens the safe head database when `--safedb.path` is configured.
    pub(super) fn open_safe_db(&self) -> Result<Option<Arc<dyn SafeDb>>> {
        let Some(path) = &self.safedb_path else {
            return Ok(None);
        };
        info!(target: "rollup_node", path = %path.display(), "Opening the safe head database");
        let db = SafeDatabase::new(path)
            .inspect_err(|error| {
                error!(target: "rollup_node", %error, path = %path.display(), "Failed to open the safe head database");
            })
            .with_context(|| format!("failed to open the safe head db at {}", path.display()))?;
        info!(target: "rollup_node", path = %path.display(), "Recording the safe head history");
        Ok(Some(Arc::new(db)))
    }

    /// Loads the interop [`DependencySet`] from `--interop.dependency-set`, or else from the
    /// superchain-registry, as op-node does.
    ///
    /// Enforces the invariant that when the rollup config schedules the
    /// Lagoon hardfork, a chain without a registry dependency set needs a
    /// dependency-set JSON file. Errors rather than panicking so the operator
    /// sees a clear message.
    pub(super) fn load_dependency_set(
        &self,
        cfg: &RollupConfig,
    ) -> Result<Option<Arc<DependencySet>>> {
        if let Some(path) = &self.interop_dependency_set {
            let file = File::open(path).map_err(|e| {
                anyhow::anyhow!("Failed to open interop dependency-set file {path:?}: {e}")
            })?;
            let dep_set: DependencySet = from_reader(file).map_err(|e| {
                anyhow::anyhow!("Failed to parse interop dependency-set {path:?}: {e}")
            })?;
            return Ok(Some(Arc::new(dep_set)));
        }
        if let Some(dep_set) = DEPENDENCY_SETS.get(&cfg.l2_chain_id.id()) {
            return Ok(Some(Arc::new(dep_set.clone())));
        }
        if let Some(lagoon_time) = cfg.hardforks.lagoon_time {
            bail!(
                "Lagoon is scheduled for chain {} (lagoon_time = {lagoon_time}), but the \
                 superchain-registry has no dependency set for it and --interop.dependency-set \
                 was not provided. Supply the dependency-set JSON file matching op-node's \
                 --interop.dependency-set to avoid silent state divergence on Lagoon activation.",
                cfg.l2_chain_id.id(),
            );
        }
        Ok(None)
    }

    /// Parses an L1 chain config from either a direct config or a genesis document.
    fn parse_l1_config(reader: impl Read) -> serde_json::Result<L1ChainConfig> {
        let mut value: Value = from_reader(reader)?;
        if let Value::Object(object) = &mut value &&
            let Some(config) = object.remove("config")
        {
            return from_value(config);
        }
        from_value(value)
    }

    /// Get the L1 config, either from a file or the known chains.
    pub fn get_l1_config(&self, l1_chain_id: u64) -> Result<L1ChainConfig> {
        match &self.l1_config_file {
            Some(path) => {
                debug!("Loading l1 config from file: {:?}", path);
                let file = File::open(path)
                    .map_err(|e| anyhow::anyhow!("Failed to open l1 config file: {e}"))?;
                Self::parse_l1_config(file)
                    .map_err(|e| anyhow::anyhow!("Failed to parse l1 config: {e}"))
            }
            None => {
                debug!("Loading l1 config from known chains");
                let cfg = L1Config::get_l1_genesis(l1_chain_id).map_err(|e| {
                    anyhow::anyhow!("Failed to find l1 config for chain ID {l1_chain_id}: {e}")
                })?;
                Ok(cfg.into())
            }
        }
    }

    /// Get the L2 rollup config, either from a file or the superchain registry, with the fork
    /// override flags applied. Fails if the resulting forks are out of order, as op-node does.
    pub fn get_l2_config(&self, args: &GlobalArgs) -> Result<RollupConfig> {
        let cfg = args.apply_overrides(self.load_l2_config(args)?);
        cfg.check_fork_order().context("Invalid hardfork schedule")?;
        Ok(cfg)
    }

    /// Loads the L2 rollup config, either from a file or the superchain registry.
    fn load_l2_config(&self, args: &GlobalArgs) -> Result<RollupConfig> {
        match &self.l2_config_file {
            Some(path) => {
                debug!("Loading l2 config from file: {:?}", path);
                let file = File::open(path)
                    .map_err(|e| anyhow::anyhow!("Failed to open l2 config file: {e}"))?;
                from_reader(file).map_err(|e| anyhow::anyhow!("Failed to parse l2 config: {e}"))
            }
            None => {
                debug!("Loading l2 config from superchain registry");
                let Some(cfg) = scr_rollup_config_by_alloy_ident(&args.l2_chain_id) else {
                    bail!("Failed to find l2 config for chain ID {}", args.l2_chain_id);
                };
                Ok(cfg.clone())
            }
        }
    }

    /// Returns the L2 JWT secret for the engine API.
    ///
    /// The secret comes from the file passed with `--l2.jwt-secret`, else from the value passed
    /// with `--l2.jwt-secret-encoded`, else from the `l2_jwt.hex` file in the current
    /// directory (see [`Self::default_jwt_secret`]). A `--l2.jwt-secret` file that cannot be read
    /// or parsed is an error: the node does not fall back to another secret, which the execution
    /// client would reject.
    pub fn l2_jwt_secret(&self) -> anyhow::Result<JwtSecret> {
        if let Some(path) = &self.l2_client_args.l2_engine_jwt_secret {
            return read_jwt_secret(path);
        }

        if let Some(secret) = &self.l2_client_args.l2_engine_jwt_encoded {
            return Ok(*secret);
        }

        Self::default_jwt_secret(DEFAULT_L2_JWT_SECRET_FILE)
    }

    /// Reads the JWT secret from the file named `file_name` in the current directory.
    ///
    /// If the file does not exist, generates a random JWT secret and writes it to a new file that
    /// only its owner can read and write. Any other error reading the file, or a file that does
    /// not hold a valid secret, is returned rather than replaced with a new secret.
    pub fn default_jwt_secret(file_name: &str) -> anyhow::Result<JwtSecret> {
        let cur_dir = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("Failed to get current directory: {e}"))?;
        load_or_create_jwt_secret(&cur_dir.join(file_name))
    }
}

/// The file in the current directory that holds the L2 JWT secret when neither `--l2.jwt-secret`
/// nor `--l2.jwt-secret-encoded` is set.
const DEFAULT_L2_JWT_SECRET_FILE: &str = "l2_jwt.hex";

/// Reads a hex-encoded JWT secret from the file at `path`.
fn read_jwt_secret(path: &Path) -> anyhow::Result<JwtSecret> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("Failed to read JWT secret file {path:?}: {e}"))?;
    parse_jwt_secret(path, &contents)
}

/// Parses the hex-encoded JWT secret read from the file at `path`.
fn parse_jwt_secret(path: &Path, contents: &str) -> anyhow::Result<JwtSecret> {
    JwtSecret::from_hex(contents)
        .map_err(|e| anyhow::anyhow!("Failed to parse JWT secret file {path:?}: {e}"))
}

/// Reads the JWT secret from the file at `path`, or, if there is no such file, generates a random
/// secret and writes it to a new file at `path` that only its owner can read and write.
fn load_or_create_jwt_secret(path: &Path) -> anyhow::Result<JwtSecret> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_jwt_secret(path, &contents),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let secret = JwtSecret::random();

            let mut options = OpenOptions::new();
            // `create_new` fails rather than overwriting a file created after the read above.
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options
                .open(path)
                .map_err(|e| anyhow::anyhow!("Failed to create JWT secret file {path:?}: {e}"))?;
            file.write_all(alloy_primitives::hex::encode(secret.as_bytes()).as_bytes())
                .map_err(|e| anyhow::anyhow!("Failed to write JWT secret file {path:?}: {e}"))?;

            info!(target: "rollup_node", path = %path.display(), "Generated a new JWT secret");
            Ok(secret)
        }
        Err(e) => Err(anyhow::anyhow!("Failed to read JWT secret file {path:?}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_provider::Provider;
    use kona_providers_alloy::BlockLabel;
    use std::net::TcpListener;
    use tokio::time::{self, Instant};

    #[tokio::test(start_paused = true)]
    async fn l1_requests_to_a_stalled_endpoint_fail_at_the_deadline() {
        // Nothing ever answers, so the request fails at its deadline at whatever stage it is
        // pending: connecting, sending, or waiting for the response.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let provider = l1_client(url, true);

        let started = Instant::now();
        let result =
            time::timeout(rpc::TIMEOUT * 2, provider.block_info_by_label(BlockLabel::Latest))
                .await
                .expect("L1 request has no deadline");

        let error = result.unwrap_err().to_string();
        assert!(error.contains("deadline has elapsed"), "{error}");
        // Timers round up to the next millisecond.
        let waited = started.elapsed();
        assert!(
            waited >= rpc::TIMEOUT && waited <= rpc::TIMEOUT + Duration::from_millis(1),
            "{waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn engine_requests_to_a_stalled_endpoint_fail_at_the_configured_deadline() {
        // Nothing ever answers, as in the L1 test above. The configured deadline exceeds
        // `rpc::TIMEOUT`, so the test also fails if that constant still caps engine requests.
        let deadline = Duration::from_secs(30);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let command = NodeCommand::parse_from([
            "node",
            "--l1=http://localhost:8545",
            "--l1.beacon=http://localhost:5052",
            &format!("--l2=http://{}", listener.local_addr().unwrap()),
            &format!("--l2.jwt-secret-encoded={}", "11".repeat(32)),
            "--l2.timeout=30000",
        ]);
        let engine = command.engine_connection().unwrap();

        let started = Instant::now();
        let result = time::timeout(deadline * 2, engine.get_block_number())
            .await
            .expect("engine request did not fail within twice its deadline");

        let error = result.unwrap_err().to_string();
        assert!(error.contains("deadline has elapsed"), "{error}");
        // Timers round up to the next millisecond.
        let waited = started.elapsed();
        assert!(waited >= deadline && waited <= deadline + Duration::from_millis(1), "{waited:?}");
    }

    const JWT_HEX: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn command_with_jwt_args(jwt_args: &[&str]) -> NodeCommand {
        let mut args =
            vec!["node", "--l1=http://localhost:8545", "--l1.beacon=http://localhost:5052"];
        args.push("--l2=http://localhost:8551");
        args.extend_from_slice(jwt_args);
        NodeCommand::parse_from(args)
    }

    #[test]
    fn l2_jwt_secret_reads_the_configured_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jwt.hex");
        std::fs::write(&path, format!("0x{JWT_HEX}\n")).unwrap();

        let command = command_with_jwt_args(&[&format!("--l2.jwt-secret={}", path.display())]);

        assert_eq!(command.l2_jwt_secret().unwrap(), JwtSecret::from_hex(JWT_HEX).unwrap());
    }

    #[test]
    fn l2_jwt_secret_fails_when_the_configured_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.hex");

        // The encoded secret must not stand in for the file the operator pointed at.
        let command = command_with_jwt_args(&[
            &format!("--l2.jwt-secret={}", path.display()),
            &format!("--l2.jwt-secret-encoded={JWT_HEX}"),
        ]);

        let error = command.l2_jwt_secret().unwrap_err().to_string();
        assert!(error.contains("Failed to read JWT secret file"), "{error}");
        assert!(error.contains("missing.hex"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn l2_jwt_secret_fails_when_the_configured_file_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jwt.hex");
        std::fs::write(&path, "not a secret").unwrap();

        let command = command_with_jwt_args(&[&format!("--l2.jwt-secret={}", path.display())]);

        let error = command.l2_jwt_secret().unwrap_err().to_string();
        assert!(error.contains("Failed to parse JWT secret file"), "{error}");
    }

    #[test]
    fn l2_jwt_secret_uses_the_encoded_secret_without_a_file() {
        let command = command_with_jwt_args(&[&format!("--l2.jwt-secret-encoded={JWT_HEX}")]);

        assert_eq!(command.l2_jwt_secret().unwrap(), JwtSecret::from_hex(JWT_HEX).unwrap());
    }

    #[test]
    fn load_or_create_jwt_secret_creates_a_missing_file_and_then_reuses_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DEFAULT_L2_JWT_SECRET_FILE);

        let created = load_or_create_jwt_secret(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            alloy_primitives::hex::encode(created.as_bytes())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }

        assert_eq!(load_or_create_jwt_secret(&path).unwrap(), created);
    }

    #[test]
    fn load_or_create_jwt_secret_keeps_an_invalid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DEFAULT_L2_JWT_SECRET_FILE);
        std::fs::write(&path, "not a secret").unwrap();

        let error = load_or_create_jwt_secret(&path).unwrap_err().to_string();

        assert!(error.contains("Failed to parse JWT secret file"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a secret");
    }

    #[test]
    fn load_or_create_jwt_secret_fails_when_the_file_cannot_be_read() {
        // A directory exists at the path, so reading it fails with an error other than
        // "not found", and no secret is generated in its place.
        let dir = tempfile::tempdir().unwrap();

        let error = load_or_create_jwt_secret(dir.path()).unwrap_err().to_string();

        assert!(error.contains("Failed to read JWT secret file"), "{error}");
        assert!(dir.path().is_dir());
    }
}

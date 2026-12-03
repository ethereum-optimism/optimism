//! Proposer service binary for the super-root ZK dispute game.
//!
//! Derived from op-succinct's `fault-proof/bin/proposer.rs` (@ 13716c2c).

use std::sync::Arc;

use alloy_provider::ProviderBuilder;
use anyhow::Result;
use clap::Parser;
use kona_sources::redacted_url;
use kona_sp1_host_utils::{
    logger::setup_logger,
    metrics::{MetricsGauge, init_metrics},
    network::build_network_prover_from_env,
};
use op_zk_proposer::{
    ENV_VAR_PREFIX,
    config::{LogPath, ProofProviderKind, ProposerConfig},
    contract::DisputeGameFactory,
    metrics::{ProposerGauge, record_spn_requester, register_metrics},
    proposer::Proposer,
    prover::{LocalCudaProofProvider, MockProofProvider, NetworkProofProvider, ProofProvider},
    signer::{Signer, SignerLock},
    version,
};

#[derive(Debug, Parser)]
#[command(
    version = version::short_version(),
    long_version = version::long_version(),
    about = env!("CARGO_PKG_DESCRIPTION")
)]
struct Cli {
    /// Predefined network name recognized by OP Stack services, such as `op-mainnet`.
    ///
    /// Required unless `OP_ZK_PROPOSER_FACTORY_ADDRESS` is set. An explicit
    /// factory address takes precedence.
    #[arg(long, env = "OP_ZK_PROPOSER_NETWORK")]
    network: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    setup_logger(ENV_VAR_PREFIX);

    let network = cli.network.as_deref().filter(|network| !network.is_empty());
    let config = ProposerConfig::from_env(network)?;

    tracing::info!(
        network = ?network,
        l1_rpc = %redacted_url(&config.l1_rpc),
        superroot_rpcs = &config.superroot_rpcs.iter().map(redacted_url).collect::<Vec<_>>().join(","),
        factory_address = %config.factory_address,
        prestates_url = %redacted_url(&config.prestates_url),
        proposal_interval_seconds = config.proposal_interval_seconds,
        proposal_safety = ?config.proposal_safety,
        fetch_interval = config.fetch_interval,
        metrics_listen = %config.metrics_listen,
        sync_l1_confirmations = config.sync_l1_confirmations,
        tx_confirmation_timeout = config.tx_confirmation_timeout,
        max_fee_per_gas = ?config.max_fee_per_gas,
        max_priority_fee_per_gas = ?config.max_priority_fee_per_gas,
        proof_provider = ?config.proof_provider,
        l1_beacon_rpc = %redacted_url(&config.l1_beacon_rpc),
        l2_rpcs = %config
            .l2_rpcs
            .iter()
            .map(redacted_url)
            .collect::<Vec<_>>()
            .join(","),
        rollup_config_paths = ?config.rollup_config_paths,
        l1_config_path = ?config.l1_config_path,
        dependency_set_path = ?config.dependency_set_path,
        range_split_count = ?config.range_split_count,
        max_stdin_bytes = config.max_stdin_bytes.get(),
        testing_max_range_chains = ?config.testing_max_range_chains,
        max_concurrent_range_proofs = %config.max_concurrent_range_proofs,
        max_concurrent_defense_tasks = %config.max_concurrent_defense_tasks,
        fast_finality_mode = config.fast_finality_mode,
        fast_finality_proving_limit = %config.fast_finality_proving_limit,
        log_path = ?config.log_path,
        data_dir = ?config.data_dir,
        log_gas_limit = config.proof_provider_config.log_gas_limit,
        cuda_devices = ?config.local_cuda.devices,
        cuda_memory_limit_bytes = config.local_cuda.memory_limit_bytes.get(),
        cuda_server_path = %config.local_cuda.server_path.display(),
        "Resolved proposer configuration"
    );
    if config.log_path == LogPath::Receipts {
        tracing::warn!(
            "OP_ZK_PROPOSER_LOG_PATH overrides the log path to receipts mode: games prove \
             references below a local safe head through block receipts, with no log-commitment \
             batch proofs (only for chains with interop off)"
        );
    }

    // Mock and local CUDA deployments need no SPN credentials.
    let mut spn_requester = None;
    let mut local_cuda = None;
    let proof_provider = match config.proof_provider {
        ProofProviderKind::Network => {
            let provider_config = config.proof_provider_config.clone();
            let network_mode = provider_config.network_mode()?;
            let network_prover =
                build_network_prover_from_env(ENV_VAR_PREFIX, provider_config.range_proof_strategy)
                    .await?;
            spn_requester = Some(network_prover.requester);
            ProofProvider::Network(NetworkProofProvider::new(
                Arc::new(network_prover.prover),
                provider_config,
                network_mode,
            ))
        }
        ProofProviderKind::Mock => {
            tracing::warn!(
                "mock proof provider: prestate artifacts are not verified against on-chain \
                 prestates and submitted proofs are placeholder bytes (dev deployments only)"
            );
            ProofProvider::Mock(MockProofProvider)
        }
        ProofProviderKind::LocalCuda => {
            let provider = LocalCudaProofProvider::new(
                &config.local_cuda,
                config.proof_provider_config.clone(),
            )
            .await?;
            local_cuda = Some(provider.clone());
            ProofProvider::LocalCuda(provider)
        }
    };
    let signer = SignerLock::new(Signer::from_env().await?);

    let l1_provider = ProviderBuilder::default().connect_http(config.l1_rpc.clone());
    let factory = DisputeGameFactory::new(config.factory_address, l1_provider);

    // The AnchorStateRegistry and DelayedWETH are not pinned here: their
    // addresses come from gameArgs, which can rotate across upgrades. The
    // proposer binds the currently registered args per use and each game's
    // own args for game-specific reads.

    // Bind before readiness so the advertised address is live. Install the
    // recorder before registration; describe_gauge! calls sent to the no-op
    // recorder lose their HELP lines.
    let metrics_addr = init_metrics(config.metrics_listen).await?;
    if metrics_addr.is_some() {
        register_metrics(config.proof_provider);
        if let Some(requester) = spn_requester {
            record_spn_requester(requester);
        }
    }

    let proposer = Arc::new(Proposer::new(config, signer, factory, proof_provider).await?);
    #[cfg(unix)]
    proposer.install_proof_retry_signal()?;

    // Devstack readiness matches this message. Emit it before chain-dependent
    // initialization so a deriving supernode does not stall process readiness.
    ProposerGauge::Up.set(1.0);
    match metrics_addr {
        Some(addr) => tracing::info!(metrics_addr = %addr, "op-zk-proposer started"),
        None => tracing::info!("op-zk-proposer started"),
    }

    // See `LocalCudaProofProvider::fatal`.
    match local_cuda {
        Some(local_cuda) => tokio::select! {
            result = proposer.run() => result,
            err = local_cuda.fatal() => Err(err.context("local CUDA prover failed")),
        },
        None => proposer.run().await,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::Cli;

    // Tests build without a release's injected `GIT_VERSION` and `GIT_COMMIT`,
    // so both version flags report the unreleased fallbacks.

    /// `-V` prints the short version.
    #[test]
    fn short_version_flag_reports_the_build_version() {
        assert_eq!(Cli::command().render_version(), "op-zk-proposer 0.0.0-dev (unknown)\n");
    }

    /// `--version`, which the image smoke test runs, prints the full build metadata.
    #[test]
    fn long_version_flag_reports_the_build_metadata() {
        assert_eq!(
            Cli::command().render_long_version(),
            "op-zk-proposer Version: 0.0.0-dev\n\
             Commit SHA: unknown\n\
             Build Timestamp: unknown\n\
             Build Features: unknown\n\
             Build Profile: unknown\n"
        );
    }
}

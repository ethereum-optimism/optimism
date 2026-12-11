//! OP-Reth CLI implementation.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

/// A configurable App on top of the cli parser.
pub mod app;
/// Optimism chain specification parser.
pub mod chainspec;
/// Optimism CLI commands.
pub mod commands;
/// Optimism CLI metrics.
pub mod metrics;
pub use app::CliApp;
use reth_optimism_chainspec::OpChainSpec;

use std::{ffi::OsString, fmt};

use chainspec::OpChainSpecParser;
use clap::Parser;
use commands::Commands;
use futures_util::Future;
use reth_cli_commands::launcher::FnLauncher;
use reth_cli_runner::CliRunner;
use reth_db::DatabaseEnv;
use reth_node_builder::{NodeBuilder, WithLaunchContext};
use reth_node_core::{
    args::{DefaultEngineValues, LogArgs, TraceArgs},
    version::version_metadata,
};
use reth_optimism_node::args::RollupArgs;

// This allows us to manually enable node metrics features, required for proper jemalloc metric
// reporting
use reth_node_metrics as _;

/// The main op-reth cli interface.
///
/// This is the entrypoint to the executable.
///
/// # Parsing
///
/// Production callers must use [`Cli::parse_args`] / [`Cli::try_parse_args_from`] with the default
/// extension args ([`RollupArgs`]), or [`Cli::parse_with_denied_args`] /
/// [`Cli::try_parse_with_denied_args_from`] for a CLI with custom extension args. These methods
/// hide and reject unsupported upstream arguments from `DENIED_ARGS`.
///
/// Do not use the plain parsing methods from [`clap::Parser`] in production. They build the
/// upstream clap command directly and therefore neither hide nor reject denied arguments. Plain
/// parsing remains useful in tests that construct controlled inputs without denied arguments.
#[derive(Debug, Parser)]
#[command(author, name = version_metadata().name_client.as_ref(), version = version_metadata().short_version.as_ref(), long_version = version_metadata().long_version.as_ref(), about = "Reth", long_about = None)]
pub struct Cli<Ext: clap::Args + fmt::Debug = RollupArgs> {
    /// The command to run
    #[command(subcommand)]
    pub command: Commands<Ext>,

    /// The logging configuration for the CLI.
    #[command(flatten)]
    pub logs: LogArgs,

    /// The metrics configuration for the CLI.
    #[command(flatten)]
    pub traces: TraceArgs,
}

/// Upstream reth CLI arguments that op-reth does not support, as
/// `(subcommand, argument id, error shown when used)` entries. The subcommand is matched by name
/// at any nesting level; [`ANY_SUBCOMMAND`] matches every subcommand.
///
/// These arguments live in upstream arg structs that op-reth reuses, so they cannot be removed at
/// the type level. They are hidden from all help output and rejected with a hard error after
/// parsing. Add new entries here as further unsupported upstream options are identified
/// (tracked in [#21687](https://github.com/ethereum-optimism/optimism/issues/21687)).
const DENIED_ARGS: &[(&str, &str, &str)] = &[
    ("node", "minimal", MINIMAL_REMOVED_HELP),
    ("node", "max_bals", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "max_bals_bytes", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "cache_computed_bals", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "prewarm_bals", BAL_ARGS_UNSUPPORTED_HELP),
    // Part of the database args, which most subcommands take.
    (ANY_SUBCOMMAND, "balstore_cache_size", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "bal_parallel_execution_disabled", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "bal_parallel_state_root_disabled", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "disable_bal_batch_io", BAL_ARGS_UNSUPPORTED_HELP),
    // snap/2 syncs from block access lists, which OP blocks never carry. Part of the network
    // args, which `node`, `p2p` and `stage run` take.
    (ANY_SUBCOMMAND, "snap_v2", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "cpu_cores", CPU_CORES_UNSUPPORTED_HELP),
    ("node", "prewarm_reuse", PREWARM_REUSE_NO_EFFECT_HELP),
    ("node", "lazy_kzg_settings", LAZY_KZG_SETTINGS_NO_EFFECT_HELP),
    // The JIT args, which `node` and `re-execute` take. Most ids are bare field names, which
    // another upstream arg may reuse: the CLI snapshot shows any arg they hide by accident.
    (ANY_SUBCOMMAND, "jit.enabled", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "hot_threshold", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "worker_count", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "channel_capacity", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "max_pending_jobs", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "max_bytecode_len", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "code_cache_bytes", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "idle_evict_duration", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "debug", JIT_UNSUPPORTED_HELP),
    (ANY_SUBCOMMAND, "blocking", JIT_UNSUPPORTED_HELP),
];

/// `DENIED_ARGS` subcommand wildcard.
const ANY_SUBCOMMAND: &str = "*";

/// Returns the `DENIED_ARGS` entries that apply to the subcommand named `subcommand`.
fn denied_args_for(
    subcommand: &str,
) -> impl Iterator<Item = &'static (&'static str, &'static str, &'static str)> {
    DENIED_ARGS.iter().filter(move |(sub, _, _)| *sub == ANY_SUBCOMMAND || *sub == subcommand)
}

/// Hides `DENIED_ARGS` and the state masking flag on `cmd` and all of its nested subcommands.
fn hide_denied_args(cmd: clap::Command) -> clap::Command {
    let name = cmd.get_name().to_string();
    // `mut_subcommand`/`mut_arg` move the modified entry to the end of help output, so use the
    // order-preserving `mut_subcommands`/`mut_args` instead.
    cmd.mut_args(|arg| {
        let id = arg.get_id().as_str();
        if (name == "node" && id == STATE_MASKING_ARG) ||
            denied_args_for(&name).any(|(_, arg_id, _)| *arg_id == id)
        {
            arg.hide(true)
        } else {
            arg
        }
    })
    .mut_subcommands(hide_denied_args)
}

/// Returns the error of the first `DENIED_ARGS` entry set from any source other than its default
/// (the command line or an environment variable) anywhere in the selected subcommand chain.
fn find_denied_arg(matches: &clap::ArgMatches) -> Option<&'static str> {
    let (name, sub) = matches.subcommand()?;
    denied_args_for(name)
        .find(|(_, id, _)| {
            // `value_source` panics on ids the subcommand doesn't define, so check that first.
            sub.try_get_raw(id).is_ok() &&
                sub.value_source(id)
                    .is_some_and(|source| source != clap::parser::ValueSource::DefaultValue)
        })
        .map(|(_, _, help)| *help)
        .or_else(|| find_denied_arg(sub))
}

/// Startup error for `--minimal`, which configures pruning (including block-body pruning) that
/// op-node derivation cannot tolerate.
const MINIMAL_REMOVED_HELP: &str = "--minimal is not supported by op-reth and has been removed.\n\nIt prunes block bodies to a fixed 10,064-block window, which breaks op-node derivation\n(op-node reads the L1-info deposit transaction from historical block bodies).\n\nFor a pruned (non-archive) node, use the supported pruning recipe instead:\n  --prune.minimum-distance <BLOCKS>\n  --prune.receipts.distance <BLOCKS>\n  --prune.account-history.distance <BLOCKS>\n  --prune.storage-history.distance <BLOCKS>\nDo NOT prune block bodies.\n\nSee https://docs.optimism.io/node-operators/guides/management/archive-node#pruning-op-reth";

/// Startup error for block access list options, which are not useful on OP chains.
const BAL_ARGS_UNSUPPORTED_HELP: &str = "Block access list options are not supported by op-reth.\n\nOP blocks do not carry EIP-7928 block access lists.";

/// Startup error for `--cpu-cores`, which op-reth does not use to size its runtime.
const CPU_CORES_UNSUPPORTED_HELP: &str = "--cpu-cores is not supported by op-reth yet.\n\nop-reth does not size its runtime from it, so it would enable the CPU-gated state root task\nwithout sizing the thread pools to match. Give the node more CPUs instead.";

/// Startup error for `--engine.prewarm-reuse`; see the `ConfigureEvm` impl of `OpEvmConfig`.
const PREWARM_REUSE_NO_EFFECT_HELP: &str = "--engine.prewarm-reuse has no effect on op-reth.\n\nOP block execution never reuses prewarm results: it adds per-transaction fee and post-exec\nwork that a speculative prewarm result does not capture.";

/// Startup error for `--debug.lazy-kzg-settings`: op-reth's pool never loads KZG settings eagerly.
const LAZY_KZG_SETTINGS_NO_EFFECT_HELP: &str = "--debug.lazy-kzg-settings has no effect on op-reth.\n\nop-reth's transaction pool does not accept blob transactions, so it never loads the KZG\ntrusted setup on startup.";

/// Startup error for the JIT options, which op-reth's EVM configuration does not read.
const JIT_UNSUPPORTED_HELP: &str = "JIT options are not supported by op-reth.\n\nop-reth executes OP blocks without JIT compilation of EVM bytecode, so they would have no\neffect.";

/// Argument id of upstream `--engine.num-state-masking-blocks`.
///
/// op-reth runs with state masking off: it defaults the flag to 0, hides it, and rejects any
/// nonzero value from the command line or `RETH_ENGINE_NUM_STATE_MASKING_BLOCKS`. Unlike
/// `DENIED_ARGS`, an explicit 0 stays accepted. See [`STATE_MASKING_UNSUPPORTED_HELP`].
const STATE_MASKING_ARG: &str = "num_state_masking_blocks";

/// Startup error for a nonzero state masking window.
const STATE_MASKING_UNSUPPORTED_HELP: &str = "--engine.num-state-masking-blocks must be 0 on op-reth.\n\nState masking leaves the on-disk state trie behind the persisted tip. After an unclean shutdown\nwith masking on, op-reth releases before reth v2.6.0 cannot open the datadir, and upstream\nstill has open bugs in the masked-trie code paths.";

impl Cli {
    /// Parses only the default CLI arguments, rejecting `DENIED_ARGS`
    pub fn parse_args() -> Self {
        Self::parse_with_denied_args()
    }

    /// Parses only the default CLI arguments from the given iterator, rejecting `DENIED_ARGS`
    pub fn try_parse_args_from<I, T>(itr: I) -> Result<Self, clap::error::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        Self::try_parse_with_denied_args_from(itr)
    }
}

impl<Ext: clap::Args + fmt::Debug> Cli<Ext> {
    /// Returns the clap command with all `DENIED_ARGS` and the state masking flag hidden from help
    /// output.
    pub fn command_with_denied_args_hidden() -> clap::Command {
        // Default state masking to off before clap reads the global engine defaults. If another
        // caller initialized them first, the post-parse check still rejects a nonzero value.
        let _ = DefaultEngineValues::default().with_num_state_masking_blocks(0).try_init();

        <Self as clap::CommandFactory>::command().mut_subcommands(hide_denied_args)
    }

    /// Parses the CLI from the process arguments, hiding `DENIED_ARGS` from help output and
    /// exiting with a hard error when one is used.
    ///
    /// This is the entrypoint used by the `op-reth` binary.
    pub fn parse_with_denied_args() -> Self {
        match Self::try_parse_with_denied_args_from(std::env::args_os()) {
            Ok(cli) => cli,
            Err(err) => err.exit(),
        }
    }

    /// Parses the CLI from the given iterator, hiding `DENIED_ARGS` from help output and
    /// returning a hard error when one is used.
    pub fn try_parse_with_denied_args_from<I, T>(itr: I) -> Result<Self, clap::error::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let mut cmd = Self::command_with_denied_args_hidden();
        let mut matches = cmd.try_get_matches_from_mut(itr)?;
        // Clap still accepts hidden arguments, so denied ones are rejected post-parse.
        if let Some(help) = find_denied_arg(&matches) {
            return Err(cmd.error(clap::error::ErrorKind::ValueValidation, help));
        }
        // Checks the effective value, so a nonzero value from the environment or from engine
        // defaults initialized elsewhere is rejected too.
        if let Some(node) = matches.subcommand_matches("node") &&
            node.get_one::<u64>(STATE_MASKING_ARG).is_some_and(|blocks| *blocks != 0)
        {
            return Err(
                cmd.error(clap::error::ErrorKind::ValueValidation, STATE_MASKING_UNSUPPORTED_HELP)
            );
        }
        <Self as clap::FromArgMatches>::from_arg_matches_mut(&mut matches)
    }

    /// Configures the CLI and returns a [`CliApp`] instance.
    ///
    /// This method is used to prepare the CLI for execution by wrapping it in a
    /// [`CliApp`] that can be further configured before running.
    pub fn configure(self) -> CliApp<Ext> {
        CliApp::new(self)
    }

    /// Execute the configured cli command.
    ///
    /// This accepts a closure that is used to launch the node via the
    /// [`NodeCommand`](reth_cli_commands::node::NodeCommand).
    pub fn run<L, Fut>(self, launcher: L) -> eyre::Result<()>
    where
        L: FnOnce(WithLaunchContext<NodeBuilder<DatabaseEnv, OpChainSpec>>, Ext) -> Fut,
        Fut: Future<Output = eyre::Result<()>>,
    {
        self.with_runner(CliRunner::try_default_runtime()?, launcher)
    }

    /// Execute the configured cli command with the provided [`CliRunner`].
    pub fn with_runner<L, Fut>(self, runner: CliRunner, launcher: L) -> eyre::Result<()>
    where
        L: FnOnce(WithLaunchContext<NodeBuilder<DatabaseEnv, OpChainSpec>>, Ext) -> Fut,
        Fut: Future<Output = eyre::Result<()>>,
    {
        let mut this = self.configure();
        this.set_runner(runner);
        this.run(FnLauncher::new::<OpChainSpecParser, Ext>(async move |builder, chain_spec| {
            launcher(builder, chain_spec).await
        }))
    }
}

#[cfg(test)]
mod test {
    use crate::{Cli, chainspec::OpChainSpecParser, commands::Commands};
    use clap::Parser;
    use reth_cli_commands::{NodeCommand, node::NoArgs};
    use reth_node_builder::components::PoolBuilderConfigOverrides;
    use reth_node_core::cli::config::RethTransactionPoolConfig;
    use reth_optimism_chainspec::{OP_DEV, OP_MAINNET};
    use reth_optimism_node::args::RollupArgs;

    #[test]
    fn deny_minimal_on_parse() {
        let err =
            Cli::<RollupArgs>::try_parse_with_denied_args_from(["op-reth", "node", "--minimal"])
                .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        let msg = err.to_string();
        assert!(msg.contains("--minimal is not supported by op-reth"), "{msg}");
        assert!(msg.contains("--prune.minimum-distance"), "{msg}");
        assert!(msg.contains("--prune.receipts.distance"), "{msg}");
    }

    #[test]
    fn deny_args_set_through_env() {
        // SAFETY: nextest runs each test in its own process, so no other thread reads the
        // environment concurrently.
        unsafe { std::env::set_var("RETH_ENGINE_PREWARM_REUSE", "true") };
        let result = Cli::<RollupArgs>::try_parse_with_denied_args_from(["op-reth", "node"]);
        // SAFETY: as above.
        unsafe { std::env::remove_var("RETH_ENGINE_PREWARM_REUSE") };

        let err = result.unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("--engine.prewarm-reuse has no effect"), "{err}");
    }

    #[test]
    fn deny_upstream_args_op_reth_does_not_wire() {
        for (args, expected) in [
            (&["op-reth", "node", "--cpu-cores", "5"][..], "--cpu-cores is not supported"),
            (
                &["op-reth", "node", "--engine.prewarm-reuse"],
                "--engine.prewarm-reuse has no effect",
            ),
            (
                &["op-reth", "node", "--debug.lazy-kzg-settings"],
                "--debug.lazy-kzg-settings has no effect",
            ),
            (&["op-reth", "node", "--jit"], "JIT options are not supported"),
            (&["op-reth", "node", "--jit.hot-threshold", "2"], "JIT options are not supported"),
            (&["op-reth", "node", "--jit.debug"], "JIT options are not supported"),
            (
                &["op-reth", "re-execute", "--jit.worker-count", "2"],
                "JIT options are not supported",
            ),
        ] {
            let err = Cli::<RollupArgs>::try_parse_with_denied_args_from(args).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{args:?}");
            let msg = err.to_string();
            assert!(msg.contains(expected), "{args:?}: {msg}");
        }
    }

    #[test]
    fn deny_minimal_hidden_from_help() {
        let mut cmd = Cli::<RollupArgs>::command_with_denied_args_hidden();
        let help = cmd
            .find_subcommand_mut("node")
            .expect("node subcommand")
            .render_long_help()
            .to_string();
        assert!(!help.contains("--minimal"), "--minimal must be hidden from node help:\n{help}");
        assert!(help.contains("--full"), "other pruning args must stay visible:\n{help}");
    }

    #[test]
    fn deny_bal_args_on_every_subcommand() {
        for args in [
            &["op-reth", "node", "--engine.disable-bal-parallel-execution"][..],
            &["op-reth", "node", "--rpc-cache.max-bals", "10"],
            &["op-reth", "node", "--rpc-cache.max-bals-bytes", "10"],
            &["op-reth", "node", "--db.balstore-cache-size", "10"],
            &["op-reth", "prune", "--db.balstore-cache-size", "10"],
            &["op-reth", "db", "--db.balstore-cache-size", "10", "stats"],
            &["op-reth", "stage", "drop", "--db.balstore-cache-size", "10", "headers"],
            &["op-reth", "node", "--snap.v2"],
            &["op-reth", "stage", "run", "--from", "0", "--to", "1", "--snap.v2", "headers"],
            &["op-reth", "p2p", "header", "--snap.v2", "1"],
        ] {
            let err = Cli::<RollupArgs>::try_parse_with_denied_args_from(args).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{args:?}");
            let msg = err.to_string();
            assert!(msg.contains("Block access list options are not supported"), "{args:?}: {msg}");
        }
    }

    #[test]
    fn deny_bal_args_hidden_from_nested_help() {
        let mut cmd = Cli::<RollupArgs>::command_with_denied_args_hidden();
        for path in [&["prune"][..], &["db"], &["stage", "drop"], &["proofs", "snapshot", "init"]] {
            let mut sub = &mut cmd;
            for name in path {
                sub = sub.find_subcommand_mut(name).expect("subcommand");
            }
            let help = sub.render_long_help().to_string();
            assert!(
                !help.contains("--db.balstore-cache-size"),
                "--db.balstore-cache-size must be hidden from {path:?} help:\n{help}"
            );
            assert!(help.contains("--datadir"), "other args must stay visible in {path:?} help");
        }
    }

    #[test]
    fn state_masking_defaults_to_off() {
        let cli = Cli::<RollupArgs>::try_parse_with_denied_args_from(["op-reth", "node"]).unwrap();
        match cli.command {
            Commands::Node(command) => assert_eq!(command.engine.num_state_masking_blocks(), 0),
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn state_masking_accepts_explicit_zero() {
        let cli = Cli::<RollupArgs>::try_parse_with_denied_args_from([
            "op-reth",
            "node",
            "--engine.num-state-masking-blocks",
            "0",
        ])
        .unwrap();
        match cli.command {
            Commands::Node(command) => assert_eq!(command.engine.num_state_masking_blocks(), 0),
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn state_masking_rejects_nonzero() {
        let err = Cli::<RollupArgs>::try_parse_with_denied_args_from([
            "op-reth",
            "node",
            "--engine.num-state-masking-blocks",
            "30",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        let msg = err.to_string();
        assert!(msg.contains("--engine.num-state-masking-blocks must be 0 on op-reth"), "{msg}");
    }

    #[test]
    fn state_masking_hidden_from_help() {
        let mut cmd = Cli::<RollupArgs>::command_with_denied_args_hidden();
        let help = cmd
            .find_subcommand_mut("node")
            .expect("node subcommand")
            .render_long_help()
            .to_string();
        // Other engine args' help mentions the flag, so look for its own entry.
        assert!(
            !help
                .lines()
                .any(|line| line.trim_start().starts_with("--engine.num-state-masking-blocks")),
            "state masking must be hidden from node help:\n{help}"
        );
        assert!(
            help.contains("--engine.persistence-threshold"),
            "other engine args must stay visible:\n{help}"
        );
    }

    #[test]
    fn deny_list_does_not_affect_other_args() {
        let cli = Cli::<RollupArgs>::try_parse_with_denied_args_from(["op-reth", "node", "--full"])
            .unwrap();
        match cli.command {
            Commands::Node(command) => {
                assert!(command.pruning.full);
                assert!(!command.pruning.minimal);
            }
            _ => panic!("unexpected command"),
        }
    }

    /// `--txpool.enforce-tracked-nonce` survives op-reth's CLI parsing and the composition
    /// `OpPoolBuilder::build_pool` uses, `pool_config_overrides.apply(ctx.pool_config())`.
    #[test]
    fn enforce_tracked_nonce_reaches_the_pool_config() {
        let final_pool_config = |args: &[&str]| {
            let cli = Cli::<RollupArgs>::try_parse_with_denied_args_from(
                ["op-reth", "node"].iter().chain(args),
            )
            .unwrap();
            let Commands::Node(command) = cli.command else { panic!("unexpected command") };
            let overrides =
                PoolBuilderConfigOverrides { max_account_slots: Some(1), ..Default::default() };
            overrides.apply(command.txpool.pool_config())
        };

        assert!(!final_pool_config(&[]).enforce_tracked_nonce);
        let config = final_pool_config(&["--txpool.enforce-tracked-nonce"]);
        assert!(config.enforce_tracked_nonce);
        assert_eq!(config.max_account_slots, 1);
    }

    #[test]
    fn parse_dev() {
        let cmd = NodeCommand::<OpChainSpecParser, NoArgs>::parse_from(["op-reth", "--dev"]);
        let chain = OP_DEV.clone();
        assert_eq!(cmd.chain.chain, chain.chain);
        assert_eq!(cmd.chain.genesis_hash(), chain.genesis_hash());
        assert_eq!(
            cmd.chain.paris_block_and_final_difficulty,
            chain.paris_block_and_final_difficulty
        );
        assert_eq!(cmd.chain.hardforks, chain.hardforks);

        assert!(cmd.rpc.http);
        assert!(cmd.network.discovery.disable_discovery);

        assert!(cmd.dev.dev);
    }

    #[test]
    fn parse_node() {
        let cmd = Cli::<RollupArgs>::parse_from([
            "op-reth",
            "node",
            "--chain",
            "op-mainnet",
            "--datadir",
            "/mnt/datadirs/optimism",
            "--instance",
            "2",
            "--http",
            "--http.addr",
            "0.0.0.0",
            "--ws",
            "--ws.addr",
            "0.0.0.0",
            "--http.api",
            "admin,debug,eth,net,trace,txpool,web3,rpc,reth,ots",
            "--rollup.sequencer-http",
            "https://mainnet-sequencer.optimism.io",
            "--rpc-max-tracing-requests",
            "1000000",
            "--rpc.gascap",
            "18446744073709551615",
            "--rpc.max-connections",
            "429496729",
            "--rpc.max-logs-per-response",
            "0",
            "--rpc.max-subscriptions-per-connection",
            "10000",
            "--metrics",
            "9003",
            "--tracing-otlp=http://localhost:4318/v1/traces",
            "--log.file.max-size",
            "100",
        ]);

        match cmd.command {
            Commands::Node(command) => {
                assert_eq!(command.chain.as_ref(), OP_MAINNET.as_ref());
            }
            _ => panic!("unexpected command"),
        }
    }
}

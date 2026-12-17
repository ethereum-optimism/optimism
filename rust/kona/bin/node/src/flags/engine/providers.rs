use super::super::duration::{parse_duration, parse_duration_seconds, DurationUnit};
use alloy_rpc_types_engine::JwtSecret;
use std::{path::PathBuf, time::Duration};
use url::Url;

/// op-node's `--l2.engine-rpc-timeout` default.
const DEFAULT_L2_ENGINE_TIMEOUT: Duration = Duration::from_millis(10_000);
const DEFAULT_L1_TRUST_RPC: bool = false;
/// One L1 epoch (32 slots of 12 seconds), op-node's default. Mainnet finality advances once per
/// epoch, so polling more often barely shortens the L2 finality lag.
const DEFAULT_L1_EPOCH_POLL_INTERVAL: Duration = Duration::from_secs(384);

/// L1 client arguments.
#[derive(Clone, Debug, clap::Args)]
pub struct L1ClientArgs {
    /// URL of the L1 execution client RPC API.
    #[arg(long, visible_alias = "l1", env = "KONA_NODE_L1_ETH_RPC")]
    pub l1_eth_rpc: Url,
    /// Whether to trust the L1 RPC.
    /// If false, headers are checked against their block hashes, transactions and receipts
    /// against their header's roots, and storage reads with `eth_getProof` proofs.
    #[arg(
        long,
        visible_alias = "l1.trust-rpc",
        env = "KONA_NODE_L1_TRUST_RPC",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        default_value_t = DEFAULT_L1_TRUST_RPC
    )]
    pub l1_trust_rpc: bool,
    /// URL of the L1 beacon API.
    #[arg(long, visible_alias = "l1.beacon", env = "KONA_NODE_L1_BEACON")]
    pub l1_beacon: Url,
    /// Duration of an L1 slot. Bare numbers are seconds; suffixes are `ms`, `s`, `m`, or `h`.
    /// Values must resolve to a whole number of seconds.
    ///
    /// This is an optional argument that can be used to use a fixed slot duration for l1 blocks
    /// and bypass the initial beacon spec fetch. This is useful for testing purposes when the
    /// l1-beacon spec endpoint is not available (with anvil for example).
    #[arg(
        long,
        visible_alias = "l1.slot-duration-override",
        env = "KONA_NODE_L1_SLOT_DURATION_OVERRIDE",
        value_parser = |arg: &str| parse_duration_seconds(arg, DurationUnit::Seconds)
    )]
    pub l1_slot_duration_override: Option<u64>,
    /// Interval between polls of the L1 safe and finalized blocks. Bare numbers are seconds;
    /// suffixes are `ms`, `s`, `m`, or `h`.
    ///
    /// It bounds how old `safe_l1` and `finalized_l1` in `optimism_syncStatus` can be. A new
    /// finalized L1 block is what finalizes L2 blocks, so the L2 finalized head can also trail L1
    /// finality by up to this interval. op-node's flag of the same name has the same default.
    #[arg(
        long,
        visible_alias = "l1.epoch-poll-interval",
        env = "KONA_NODE_L1_EPOCH_POLL_INTERVAL",
        default_value = "384s",
        value_parser = |arg: &str| {
            let duration = parse_duration(arg, DurationUnit::Seconds)?;
            if duration.is_zero() {
                return Err("duration must be greater than zero".to_string());
            }
            Ok(duration)
        }
    )]
    pub l1_epoch_poll_interval: Duration,
}

impl Default for L1ClientArgs {
    fn default() -> Self {
        Self {
            l1_eth_rpc: Url::parse("http://localhost:8545").unwrap(),
            l1_trust_rpc: DEFAULT_L1_TRUST_RPC,
            l1_beacon: Url::parse("http://localhost:5052").unwrap(),
            l1_slot_duration_override: None,
            l1_epoch_poll_interval: DEFAULT_L1_EPOCH_POLL_INTERVAL,
        }
    }
}

/// L2 client arguments.
#[derive(Clone, Debug, clap::Args)]
pub struct L2ClientArgs {
    /// URI of the engine API endpoint of an L2 execution client.
    #[arg(long, visible_alias = "l2", env = "KONA_NODE_L2_ENGINE_RPC")]
    pub l2_engine_rpc: Url,
    /// JWT secret for the auth-rpc endpoint of the execution client.
    /// This MUST be a valid path to a file containing the hex-encoded JWT secret.
    #[arg(long, visible_alias = "l2.jwt-secret", env = "KONA_NODE_L2_ENGINE_AUTH")]
    pub l2_engine_jwt_secret: Option<PathBuf>,
    /// Hex encoded JWT secret to use for the authenticated engine-API RPC server.
    /// This MUST be a valid hex-encoded JWT secret of 64 digits.
    #[arg(long, visible_alias = "l2.jwt-secret-encoded", env = "KONA_NODE_L2_ENGINE_AUTH_ENCODED")]
    pub l2_engine_jwt_encoded: Option<JwtSecret>,
    /// Deadline for each request to the L2 execution client: Engine API calls and the node's L2
    /// reads. Bare numbers are milliseconds; suffixes are `ms`, `s`, `m`, or `h`.
    #[arg(
        long,
        visible_alias = "l2.timeout",
        env = "KONA_NODE_L2_ENGINE_TIMEOUT",
        default_value = "10000ms",
        value_parser = |arg: &str| {
            let duration = parse_duration(arg, DurationUnit::Milliseconds)?;
            if duration.is_zero() {
                return Err("duration must be greater than zero".to_string());
            }
            Ok(duration)
        }
    )]
    pub l2_engine_timeout: Duration,
}

impl Default for L2ClientArgs {
    fn default() -> Self {
        Self {
            l2_engine_rpc: Url::parse("http://localhost:8551").unwrap(),
            l2_engine_jwt_secret: None,
            l2_engine_jwt_encoded: None,
            l2_engine_timeout: DEFAULT_L2_ENGINE_TIMEOUT,
        }
    }
}

/// L2 derivation delegate connection arguments.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct DerivationDelegateArgs {
    /// The source must be an OP Stack L2 CL RPC exposing `optimism_syncStatus` and
    /// `optimism_outputAtBlock`.
    ///
    /// Its local-safe and cross-safe heads become this node's local-safe and safe labels. Under
    /// interop this node verifies no cross-chain dependencies itself, so the source must.
    #[arg(long, visible_alias = "l2.follow.source", env = "KONA_NODE_L2_FOLLOW_SOURCE")]
    pub l2_follow_source: Option<Url>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches, Parser};
    use rstest::rstest;

    const CLIENT_ARGS: &[&str] = &[
        "kona-node",
        "--l1=http://localhost:8545",
        "--l1.beacon=http://localhost:5052",
        "--l2=http://localhost:8551",
    ];

    #[derive(Debug, Parser)]
    struct ClientArgs {
        #[command(flatten)]
        l1: L1ClientArgs,
        #[command(flatten)]
        l2: L2ClientArgs,
    }

    #[rstest]
    #[case::defaults(&[], false)]
    #[case::l1_false(&["--l1-trust-rpc=false"], false)]
    #[case::l1_false_space(&["--l1-trust-rpc", "false"], false)]
    #[case::l1_true(&["--l1-trust-rpc=true"], true)]
    #[case::l1_true_space(&["--l1-trust-rpc", "true"], true)]
    #[case::l1_bare(&["--l1-trust-rpc"], true)]
    #[case::l1_alias_false(&["--l1.trust-rpc=false"], false)]
    #[case::l1_alias_false_space(&["--l1.trust-rpc", "false"], false)]
    #[case::l1_alias_true(&["--l1.trust-rpc=true"], true)]
    #[case::l1_alias_true_space(&["--l1.trust-rpc", "true"], true)]
    #[case::l1_alias_bare(&["--l1.trust-rpc"], true)]
    fn test_parse_l1_trust_rpc_args(#[case] flags: &[&str], #[case] l1: bool) {
        // Keep these CLI/default tests independent of the operator's environment.
        let command = ClientArgs::command().mut_arg("l1_trust_rpc", |arg| arg.env(None::<&str>));
        let args = [CLIENT_ARGS, flags].concat();
        let matches = command.try_get_matches_from(args).unwrap();
        let parsed = ClientArgs::from_arg_matches(&matches).unwrap();
        assert_eq!(parsed.l1.l1_trust_rpc, l1);
    }

    #[test]
    fn test_default_l1_trust_rpc() {
        assert!(!L1ClientArgs::default().l1_trust_rpc);
    }

    #[test]
    fn test_l1_trust_rpc_environment() {
        // Re-run this test in subprocesses so environment changes cannot race other tests.
        if let Ok(expected) = std::env::var("KONA_TEST_TRUST_RPC_EXPECTED") {
            let flags = std::env::var("KONA_TEST_TRUST_RPC_FLAGS").unwrap();
            let parsed =
                ClientArgs::parse_from(CLIENT_ARGS.iter().copied().chain(flags.split_whitespace()));
            let expected = expected.parse::<bool>().unwrap();
            assert_eq!(parsed.l1.l1_trust_rpc, expected);
            return;
        }

        for env_value in ["true", "false"] {
            for cli_value in ["env", "true", "false", "bare"] {
                let flags = match cli_value {
                    "env" => String::new(),
                    "bare" => "--l1.trust-rpc".to_string(),
                    value => format!("--l1.trust-rpc={value}"),
                };
                let expected = match cli_value {
                    "env" => env_value,
                    "bare" => "true",
                    value => value,
                };
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                    .env("KONA_NODE_L1_TRUST_RPC", env_value)
                    .env("KONA_TEST_TRUST_RPC_EXPECTED", expected)
                    .env("KONA_TEST_TRUST_RPC_FLAGS", flags)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{output:?}");
            }
        }
    }

    #[rstest]
    #[case::default(&[], DEFAULT_L1_EPOCH_POLL_INTERVAL)]
    #[case::flag(&["--l1-epoch-poll-interval=2"], Duration::from_secs(2))]
    #[case::alias(&["--l1.epoch-poll-interval", "2"], Duration::from_secs(2))]
    #[case::suffix(&["--l1.epoch-poll-interval=5m"], Duration::from_secs(300))]
    fn test_parse_l1_epoch_poll_interval(#[case] flags: &[&str], #[case] seconds: Duration) {
        let command =
            ClientArgs::command().mut_arg("l1_epoch_poll_interval", |arg| arg.env(None::<&str>));
        let matches = command.try_get_matches_from([CLIENT_ARGS, flags].concat()).unwrap();
        let parsed = ClientArgs::from_arg_matches(&matches).unwrap();
        assert_eq!(parsed.l1.l1_epoch_poll_interval, seconds);
    }

    /// A zero interval would poll L1 in a busy loop.
    #[test]
    fn test_reject_zero_l1_epoch_poll_interval() {
        let command =
            ClientArgs::command().mut_arg("l1_epoch_poll_interval", |arg| arg.env(None::<&str>));
        let err = command
            .try_get_matches_from(
                CLIENT_ARGS.iter().copied().chain(["--l1.epoch-poll-interval=0s"]),
            )
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn test_parse_l1_slot_duration_override() {
        let command =
            ClientArgs::command().mut_arg("l1_slot_duration_override", |arg| arg.env(None::<&str>));
        let matches = command
            .try_get_matches_from(
                CLIENT_ARGS.iter().copied().chain(["--l1.slot-duration-override=2m"]),
            )
            .unwrap();
        let parsed = ClientArgs::from_arg_matches(&matches).unwrap();
        assert_eq!(parsed.l1.l1_slot_duration_override, Some(120));

        let err = ClientArgs::command()
            .mut_arg("l1_slot_duration_override", |arg| arg.env(None::<&str>))
            .try_get_matches_from(
                CLIENT_ARGS.iter().copied().chain(["--l1.slot-duration-override=500ms"]),
            )
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    /// op-devstack sets the interval through this environment variable.
    #[test]
    fn test_l1_epoch_poll_interval_environment_name() {
        let command = ClientArgs::command();
        let arg =
            command.get_arguments().find(|arg| arg.get_id() == "l1_epoch_poll_interval").unwrap();
        assert_eq!(arg.get_env(), Some(std::ffi::OsStr::new("KONA_NODE_L1_EPOCH_POLL_INTERVAL")));
    }

    #[rstest]
    #[case::default(&[], DEFAULT_L2_ENGINE_TIMEOUT)]
    #[case::flag(&["--l2-engine-timeout=2000"], Duration::from_millis(2000))]
    #[case::alias(&["--l2.timeout", "2000"], Duration::from_millis(2000))]
    #[case::suffix(&["--l2.timeout=2s"], Duration::from_secs(2))]
    fn test_parse_l2_engine_timeout(#[case] flags: &[&str], #[case] millis: Duration) {
        let command =
            ClientArgs::command().mut_arg("l2_engine_timeout", |arg| arg.env(None::<&str>));
        let matches = command.try_get_matches_from([CLIENT_ARGS, flags].concat()).unwrap();
        let parsed = ClientArgs::from_arg_matches(&matches).unwrap();
        assert_eq!(parsed.l2.l2_engine_timeout, millis);
    }

    /// A zero deadline would fail every request.
    #[test]
    fn test_reject_zero_l2_engine_timeout() {
        let command =
            ClientArgs::command().mut_arg("l2_engine_timeout", |arg| arg.env(None::<&str>));
        let err = command
            .try_get_matches_from(CLIENT_ARGS.iter().copied().chain(["--l2.timeout=0ms"]))
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn test_reject_invalid_l1_trust_rpc() {
        let err = ClientArgs::try_parse_from(["kona-node", "--l1.trust-rpc=invalid"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[rstest]
    #[case::flag("--l2-trust-rpc=false")]
    #[case::alias("--l2.trust-rpc=false")]
    fn test_reject_removed_l2_trust_rpc(#[case] flag: &str) {
        let err =
            ClientArgs::try_parse_from(CLIENT_ARGS.iter().copied().chain([flag])).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }
}

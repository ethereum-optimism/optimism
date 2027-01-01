package flags

import (
	"fmt"
	"strings"
	"time"

	"github.com/urfave/cli/v2"

	"github.com/ethereum-optimism/optimism/op-core/interop/messages"
	"github.com/ethereum-optimism/optimism/op-node/chaincfg"
	opservice "github.com/ethereum-optimism/optimism/op-service"
	"github.com/ethereum-optimism/optimism/op-service/log/logcli"
	opmetrics "github.com/ethereum-optimism/optimism/op-service/metrics"
	"github.com/ethereum-optimism/optimism/op-service/oppprof"
)

const (
	EnvVarPrefix            = "OP_INTEROP_FILTER"
	DefaultRPCConcurrency   = 100
	DefaultFetchConcurrency = 64
	// DefaultMaxAccessEntries bounds the work of one checkAccessList request: a rejected request
	// costs its sender nothing, and each entry can cost a read of a whole source block.
	DefaultMaxAccessEntries = messages.MaxAccessesPerTx
)

func prefixEnvVars(name string) []string {
	return opservice.PrefixEnvVar(EnvVarPrefix, name)
}

var (
	L2RPCsFlag = &cli.StringSliceFlag{
		Name:    "l2-rpcs",
		Usage:   "L2 RPC endpoints to connect to (chain ID is queried from each endpoint and matched to rollup configs)",
		EnvVars: prefixEnvVars("L2_RPCS"),
	}
	NetworksFlag = &cli.StringSliceFlag{
		Name:    "networks",
		Usage:   fmt.Sprintf("Predefined networks to load rollup configs from. Available: %s", strings.Join(chaincfg.AvailableNetworks(), ", ")),
		EnvVars: prefixEnvVars("NETWORKS"),
	}
	RollupConfigsFlag = &cli.StringSliceFlag{
		Name:    "rollup-configs",
		Usage:   "Paths to custom rollup config JSON files (for dev/test chains not in superchain registry)",
		EnvVars: prefixEnvVars("ROLLUP_CONFIGS"),
	}
	DataDirFlag = &cli.StringFlag{
		Name:    "data-dir",
		Usage:   "Directory for LogsDB storage. If empty, uses a temporary directory",
		EnvVars: prefixEnvVars("DATA_DIR"),
		Value:   "",
	}
	BackfillDurationFlag = &cli.DurationFlag{
		Name:    "backfill-duration",
		Usage:   "Duration to backfill on startup, at least message-expiry-window (e.g., 168h)",
		EnvVars: prefixEnvVars("BACKFILL_DURATION"),
		Value:   168 * time.Hour,
	}
	MessageExpiryWindowFlag = &cli.DurationFlag{
		Name:    "message-expiry-window",
		Usage:   "Message expiry window duration, at most 168h (7 days). Messages older than this are considered expired.",
		EnvVars: prefixEnvVars("MESSAGE_EXPIRY_WINDOW"),
		Value:   168 * time.Hour, // 7 days default for interop message expiry
	}
	AssumeValidBeforeFlag = &cli.DurationFlag{
		Name:    "assume-valid-before",
		Usage:   "On startup, history older than this duration before now is assumed valid. Newer history is cross-validated before it counts as cross-unsafe (e.g., 1h, 30m)",
		EnvVars: prefixEnvVars("ASSUME_VALID_BEFORE"),
		Value:   30 * time.Minute,
	}
	JWTSecretFlag = &cli.StringFlag{
		Name: "admin.jwt-secret",
		Usage: "Path to JWT secret key for admin RPC authentication. " +
			"Keys are 32 bytes, hex encoded in a file. " +
			"A new key will be generated if the file is missing. " +
			"Required when admin.rpc.addr is set.",
		EnvVars:   prefixEnvVars("ADMIN_JWT_SECRET"),
		Value:     "",
		TakesFile: true,
	}
	AdminRPCAddrFlag = &cli.StringFlag{
		Name:    "admin.rpc.addr",
		Usage:   "Address to bind admin RPC server. If empty, admin RPC is disabled.",
		EnvVars: prefixEnvVars("ADMIN_RPC_ADDR"),
		Value:   "",
	}
	AdminRPCPortFlag = &cli.IntFlag{
		Name:    "admin.rpc.port",
		Usage:   "Port to bind admin RPC server.",
		EnvVars: prefixEnvVars("ADMIN_RPC_PORT"),
		Value:   8546,
	}
	RPCAddrFlag = &cli.StringFlag{
		Name:    "rpc.addr",
		Usage:   "RPC listening address",
		EnvVars: prefixEnvVars("RPC_ADDR"),
		Value:   "0.0.0.0",
	}
	RPCPortFlag = &cli.IntFlag{
		Name:    "rpc.port",
		Usage:   "RPC listening port",
		EnvVars: prefixEnvVars("RPC_PORT"),
		Value:   8545,
	}
	PollIntervalFlag = &cli.DurationFlag{
		Name:    "poll-interval",
		Usage:   "Interval for polling new blocks from L2 RPCs (e.g., 2s, 500ms)",
		EnvVars: prefixEnvVars("POLL_INTERVAL"),
		Value:   2 * time.Second,
	}
	ValidationIntervalFlag = &cli.DurationFlag{
		Name:    "validation-interval",
		Usage:   "Interval for cross-chain validation loop (e.g., 500ms, 1s)",
		EnvVars: prefixEnvVars("VALIDATION_INTERVAL"),
		Value:   500 * time.Millisecond,
	}
	ReorgRecoveryEnabledFlag = &cli.BoolFlag{
		Name:    "reorg-recovery-enabled",
		Usage:   "Automatically resolve reorg-triggered failsafe by rewinding logs DBs to finalized.",
		EnvVars: prefixEnvVars("REORG_RECOVERY_ENABLED"),
	}
	FailsafeEnabledFlag = &cli.BoolFlag{
		Name:    "failsafe-enabled",
		Usage:   "Enable the manual failsafe at start and ignore the stored failsafe state file. The admin RPC can clear it, but the next start enables it again.",
		EnvVars: prefixEnvVars("FAILSAFE_ENABLED"),
	}
	FailsafeLogIntervalFlag = &cli.DurationFlag{
		Name:    "failsafe-log-interval",
		Usage:   "Interval at which the active failsafe reason is re-logged while failsafe is enabled (e.g., 1m, 30s)",
		EnvVars: prefixEnvVars("FAILSAFE_LOG_INTERVAL"),
		Value:   time.Minute,
	}
	RPCConcurrencyFlag = &cli.IntFlag{
		Name:    "rpc-concurrency",
		Usage:   "Maximum number of concurrent RPC requests per chain",
		EnvVars: prefixEnvVars("RPC_CONCURRENCY"),
		Value:   DefaultRPCConcurrency,
	}
	FetchConcurrencyFlag = &cli.IntFlag{
		Name:    "fetch-concurrency",
		Usage:   "Number of blocks to fetch concurrently during ingestion. Must be <= rpc-concurrency.",
		EnvVars: prefixEnvVars("FETCH_CONCURRENCY"),
		Value:   DefaultFetchConcurrency,
	}
	SupportLegacyCheckAccessListFormatFlag = &cli.BoolFlag{
		Name:    "support-legacy-check-access-list-format",
		Usage:   "Support legacy interop_checkAccessList requests that omit executing chainID. DANGEROUS: intended only for compatibility with legacy clients; access-list source-chain validation still runs.",
		EnvVars: prefixEnvVars("SUPPORT_LEGACY_CHECK_ACCESS_LIST_FORMAT"),
	}
	MaxAccessEntriesFlag = &cli.IntFlag{
		Name:    "max-access-entries",
		Usage:   "Maximum number of access entries (executing messages) in one checkAccessList request, counting repeats. Larger requests are rejected. op-reth enforces the shared default limit before calling the filter, so raising this value alone does not admit larger transactions through op-reth.",
		EnvVars: prefixEnvVars("MAX_ACCESS_ENTRIES"),
		Value:   DefaultMaxAccessEntries,
	}
	DangerouslyEnablePassthroughFlag = &cli.BoolFlag{
		Name:    "dangerously-enable-passthrough",
		Usage:   "Allow all transactions through without interop filtering. DANGEROUS: disables all executing message validation.",
		EnvVars: prefixEnvVars("DANGEROUSLY_ENABLE_PASSTHROUGH"),
	}
)

var requiredFlags = []cli.Flag{
	L2RPCsFlag,
}

var optionalFlags = []cli.Flag{
	NetworksFlag,
	RollupConfigsFlag,
	DataDirFlag,
	BackfillDurationFlag,
	MessageExpiryWindowFlag,
	AssumeValidBeforeFlag,
	JWTSecretFlag,
	AdminRPCAddrFlag,
	AdminRPCPortFlag,
	RPCAddrFlag,
	RPCPortFlag,
	PollIntervalFlag,
	ValidationIntervalFlag,
	ReorgRecoveryEnabledFlag,
	FailsafeEnabledFlag,
	FailsafeLogIntervalFlag,
	RPCConcurrencyFlag,
	FetchConcurrencyFlag,
	SupportLegacyCheckAccessListFormatFlag,
	MaxAccessEntriesFlag,
	DangerouslyEnablePassthroughFlag,
}

func init() {
	optionalFlags = append(optionalFlags, logcli.CLIFlags(EnvVarPrefix)...)
	optionalFlags = append(optionalFlags, opmetrics.CLIFlags(EnvVarPrefix)...)
	optionalFlags = append(optionalFlags, oppprof.CLIFlags(EnvVarPrefix)...)

	Flags = append(requiredFlags, optionalFlags...)
}

var Flags []cli.Flag

func CheckRequired(ctx *cli.Context) error {
	for _, f := range requiredFlags {
		name := f.Names()[0]
		if !ctx.IsSet(name) {
			return fmt.Errorf("flag %s is required", name)
		}
	}

	// At least one of --networks or --rollup-configs must be provided
	if !ctx.IsSet(NetworksFlag.Name) && !ctx.IsSet(RollupConfigsFlag.Name) {
		return fmt.Errorf("at least one of --%s or --%s is required", NetworksFlag.Name, RollupConfigsFlag.Name)
	}

	return nil
}

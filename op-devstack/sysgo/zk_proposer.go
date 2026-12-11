package sysgo

import (
	"compress/gzip"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/BurntSushi/toml"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/crypto"

	"github.com/ethereum-optimism/optimism/op-chain-ops/devkeys"
	"github.com/ethereum-optimism/optimism/op-core/interop/depset"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/shared/rustbin"
	"github.com/ethereum-optimism/optimism/op-service/client"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/logpipe"
)

// zkProposerReadyMessage is the structured tracing message op-zk-proposer
// emits once config validation and provider construction have completed; the
// launcher matches it to detect startup.
const (
	zkProposerReadyMessage = "op-zk-proposer started"
	konaSP1ELFDirEnv       = "KONA_SP1_ELF_DIR"
	opZKProposerEnvPrefix  = "OP_ZK_PROPOSER"
)

func zkProposerEnv(suffix, value string) string {
	return opZKProposerEnvPrefix + "_" + suffix + "=" + value
}

func loadZKProgramVKey(elfDir string) (common.Hash, error) {
	if elfDir == "" {
		return crypto.Keccak256Hash([]byte("kona-sp1-stub-super-aggregation-vkey")), nil
	}

	var vkeys map[string]string
	if _, err := toml.DecodeFile(filepath.Join(elfDir, "vkeys.toml"), &vkeys); err != nil {
		return common.Hash{}, fmt.Errorf("read Kona SP1 vkeys: %w", err)
	}
	raw, ok := vkeys["super-aggregation"]
	if !ok {
		return common.Hash{}, fmt.Errorf("vkeys.toml does not contain super-aggregation")
	}
	vkeyBytes, err := hexutil.Decode(raw)
	if err != nil {
		return common.Hash{}, fmt.Errorf("decode super-aggregation vkey: %w", err)
	}
	if len(vkeyBytes) != common.HashLength {
		return common.Hash{}, fmt.Errorf("super-aggregation vkey must encode exactly %d bytes", common.HashLength)
	}
	vkey := common.BytesToHash(vkeyBytes)
	if vkey == (common.Hash{}) {
		return common.Hash{}, fmt.Errorf("super-aggregation vkey must not be zero")
	}
	return vkey, nil
}

type zkProposerConfig struct {
	ProposalInterval      *time.Duration
	FastFinality          bool
	Metrics               bool
	LogPath               string
	RangeGasLimit         uint64
	LogGasLimit           uint64
	MaxStdinBytes         uint64
	RangeSplitCount       uint64
	TestingMaxRangeChains uint64
	// OwnedCreator is a dev key so it can be named before the system's keys exist.
	OwnedCreator devkeys.Key
	// L2RPCProxy, when set, starts a proxy in front of an L2 EL endpoint and
	// returns the URL the proposer uses instead.
	L2RPCProxy func(p devtest.T, name string, targetURL string) string
}

// ZKProposerRuntime is the opaque handle for a running op-zk-proposer.
type ZKProposerRuntime struct {
	metricsClient client.HTTP
}

// MetricsClient returns the optional process-owned metrics transport.
func (r *ZKProposerRuntime) MetricsClient() client.HTTP {
	return r.metricsClient
}

// ZKProposerOption configures the op-zk-proposer process started by
// devstack.
type ZKProposerOption func(cfg *zkProposerConfig)

// WithZKProposalInterval overrides the proposal interval passed to
// op-zk-proposer.
func WithZKProposalInterval(interval time.Duration) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.ProposalInterval = &interval
	}
}

// WithZKFastFinality makes the proposer prove every game it creates while it
// is still unchallenged.
func WithZKFastFinality() ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.FastFinality = true
	}
}

// WithZKMetrics enables proposer-state verification through the acceptance-test
// DSL. Metrics are disabled by default. The proposer owns its selected port.
func WithZKMetrics() ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.Metrics = true
	}
}

// WithZKLogPath sets how the proposer proves logs below a local safe head:
// "table" (the proposer's default) or "receipts".
func WithZKLogPath(path string) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.LogPath = path
	}
}

// WithZKRangeGasLimit sets the range and consolidation request gas limit. The
// mock provider proves nothing, so the limit only drives the proposer's
// estimate checks: a small one makes it bisect spans. Zero keeps the proposer
// default.
func WithZKRangeGasLimit(limit uint64) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.RangeGasLimit = limit
	}
}

// WithZKLogGasLimit sets the log-commitment batch request gas limit. The mock
// provider proves nothing, so the limit only drives the proposer's batching: a
// small one cuts referenced blocks into many batches. Zero keeps the proposer
// default.
func WithZKLogGasLimit(limit uint64) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.LogGasLimit = limit
	}
}

// WithZKMaxStdinBytes sets the proposer's stdin limit for one request, which
// also caps each log batch's witness. The mock provider proves nothing, so the
// limit only drives the proposer's batching and stdin checks: a small one makes
// it bisect spans, give a single timestamp whose consolidation does not fit its
// own log batches, and fail on a request that still does not fit. Zero keeps
// the proposer default.
func WithZKMaxStdinBytes(bytes uint64) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.MaxStdinBytes = bytes
	}
}

// WithZKRangeSplitCount sets the number of chunks each game span is proven in,
// between 1 and 128. A span shorter than the count gets one timestamp per
// chunk. Zero keeps the proposer default.
func WithZKRangeSplitCount(count uint64) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.RangeSplitCount = count
	}
}

// WithZKTestingMaxRangeChains sets the proposer's testing-only cap on the chains
// of one range request. Zero keeps the proposer default, no limit.
func WithZKTestingMaxRangeChains(limit uint64) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.TestingMaxRangeChains = limit
	}
}

// WithZKOwnedCreator makes the proposer extend and defend games created by
// the account of key, as it does its own.
func WithZKOwnedCreator(key devkeys.Key) ZKProposerOption {
	return func(cfg *zkProposerConfig) {
		cfg.OwnedCreator = key
	}
}

func newZKProposerConfig(opts ...ZKProposerOption) (zkProposerConfig, error) {
	var cfg zkProposerConfig
	for _, opt := range opts {
		if opt != nil {
			opt(&cfg)
		}
	}
	if cfg.ProposalInterval != nil {
		if *cfg.ProposalInterval <= 0 {
			return zkProposerConfig{}, fmt.Errorf("ZK proposer interval must be positive")
		}
		if *cfg.ProposalInterval%time.Second != 0 {
			return zkProposerConfig{}, fmt.Errorf("ZK proposer interval must use whole seconds")
		}
	}
	return cfg, nil
}

// startZKProposer launches the Rust op-zk-proposer binary against the ZK
// dispute game type. The process has no HTTP API and is configured through
// environment variables.
func startZKProposer(
	t devtest.T,
	keys devkeys.Keys,
	proposerChainID eth.ChainID,
	l1Net *L1Network,
	l1EL L1ELNode,
	l1CL *L1CLNode,
	depSet depset.DependencySet,
	superRootRPC string,
	l2Nets []*L2Network,
	l2ELs []L2ELNode,
	factoryAddr common.Address,
	programVKey common.Hash,
	elfDir string,
	proposerOpts ...ZKProposerOption,
) *ZKProposerRuntime {
	require := t.Require()
	cfg, err := newZKProposerConfig(proposerOpts...)
	require.NoError(err, "invalid ZK proposer config")

	proposerSecret, err := keys.Secret(devkeys.ProposerRole.Key(proposerChainID.ToBig()))
	require.NoError(err, "need proposer key for ZK proposer")

	execPath, err := rustbin.Spec{
		SrcDir:  "rust/kona",
		Package: "op-zk-proposer",
		Binary:  "op-zk-proposer",
	}.EnsureExists(t.Ctx(), t.Logger())
	require.NoError(err, "prepare op-zk-proposer binary")
	require.NotEmpty(execPath, "op-zk-proposer binary path resolved")

	// The proposer checks and loads program artifacts at
	// OP_ZK_PROPOSER_PRESTATES_URL/<vkey>.agg.bin.gz, .range.bin.gz, and
	// .log.bin.gz, mirroring op-challenger's --prestates-url convention. The
	// aggregation vkey embeds the range program's vkey, which embeds the
	// log-commitment program's vkey, so it keys all three ELFs. Devstack
	// publishes the real ELFs, gzipped, when KONA_SP1_ELF_DIR is set; otherwise
	// stub bytes suffice, since the devstack deploys the mock verifier and the
	// mock proof provider never executes the ELFs and skips vkey verification.
	// Either way the file:// path is exercised.
	prestatesDir := t.TempDir()
	sources := map[string]func() (io.ReadCloser, error){
		".agg.bin.gz":   elfSource(elfDir, "super-aggregation-elf"),
		".range.bin.gz": elfSource(elfDir, "super-range-elf"),
		".log.bin.gz":   elfSource(elfDir, "log-commitment-elf"),
	}
	for suffix, open := range sources {
		writePrestateArtifact(t, open, filepath.Join(prestatesDir, programVKey.Hex()+suffix))
	}

	// InteropHost witness collection requires the L1 beacon, every L2 EL,
	// and the rollup, dependency-set, and L1 chain configs.
	require.Len(l2ELs, len(l2Nets), "need matching L2 ELs for the ZK proposer")
	configDir := t.TempDir()
	l2RPCs := make([]string, len(l2ELs))
	rollupPaths := make([]string, len(l2Nets))
	for i, l2Net := range l2Nets {
		l2RPCs[i] = l2ELs[i].UserRPC()
		if cfg.L2RPCProxy != nil {
			l2RPCs[i] = cfg.L2RPCProxy(t, l2Net.ChainID().String(), l2RPCs[i])
		}
		rollupData, err := json.Marshal(l2Net.rollupCfg)
		require.NoError(err, "must marshal rollup config")
		rollupPath := filepath.Join(configDir, fmt.Sprintf("rollup-%v.json", l2Net.ChainID()))
		require.NoError(os.WriteFile(rollupPath, rollupData, 0o640), "must write rollup config")
		rollupPaths[i] = rollupPath
	}

	l1CfgPath := filepath.Join(configDir, "l1-chain-config.json")
	l1CfgData, err := json.Marshal(l1Net.genesis.Config)
	require.NoError(err, "must marshal l1 chain config")
	require.NoError(os.WriteFile(l1CfgPath, l1CfgData, 0o640), "must write l1 chain config")

	depSetPath := filepath.Join(configDir, "interop-depset.json")
	depSetData, err := json.Marshal(depSet)
	require.NoError(err, "must marshal interop dependency set")
	require.NoError(os.WriteFile(depSetPath, depSetData, 0o640), "must write interop dependency set")

	env := []string{
		zkProposerEnv("L1_RPC", l1EL.UserRPC()),
		zkProposerEnv("SUPERROOT_RPCS", superRootRPC),
		zkProposerEnv("FACTORY_ADDRESS", factoryAddr.Hex()),
		zkProposerEnv("PRESTATES_URL", "file://"+prestatesDir),
		zkProposerEnv("PRIVATE_KEY", hexutil.Encode(crypto.FromECDSA(proposerSecret))),
		// The mock provider skips SP1 proving but still runs the full witness
		// pipeline against these endpoints and configs.
		zkProposerEnv("PROOF_PROVIDER", "mock"),
		zkProposerEnv("L1_BEACON_RPC", l1CL.beaconHTTPAddr),
		// Order-irrelevant: kona-host keys L2 providers by queried eth_chainId.
		zkProposerEnv("L2_RPCS", strings.Join(l2RPCs, ",")),
		zkProposerEnv("ROLLUP_CONFIG_PATHS", strings.Join(rollupPaths, ",")),
		zkProposerEnv("L1_CONFIG_PATH", l1CfgPath),
		zkProposerEnv("DEPENDENCY_SET_PATH", depSetPath),
		zkProposerEnv("PROPOSAL_SAFETY", "safe"),
		zkProposerEnv("FETCH_INTERVAL", "2"),
		zkProposerEnv("LOG_FORMAT", "json"),
		// Keeps every collection's preimages and log trees on disk, so devstack runs cover DATA_DIR.
		zkProposerEnv("DATA_DIR", t.TempDir()),
	}
	if cfg.ProposalInterval != nil {
		env = append(env, zkProposerEnv("PROPOSAL_INTERVAL_SECONDS", strconv.FormatUint(uint64(*cfg.ProposalInterval/time.Second), 10)))
	}
	if cfg.FastFinality {
		env = append(env, zkProposerEnv("FAST_FINALITY_MODE", "true"))
	}
	if cfg.LogPath != "" {
		env = append(env, zkProposerEnv("LOG_PATH", cfg.LogPath))
	}
	if cfg.RangeGasLimit != 0 {
		env = append(env, zkProposerEnv("RANGE_GAS_LIMIT", strconv.FormatUint(cfg.RangeGasLimit, 10)))
	}
	if cfg.LogGasLimit != 0 {
		env = append(env, zkProposerEnv("LOG_GAS_LIMIT", strconv.FormatUint(cfg.LogGasLimit, 10)))
	}
	if cfg.MaxStdinBytes != 0 {
		env = append(env, zkProposerEnv("MAX_STDIN_BYTES", strconv.FormatUint(cfg.MaxStdinBytes, 10)))
	}
	if cfg.RangeSplitCount != 0 {
		env = append(env, zkProposerEnv("RANGE_SPLIT_COUNT", strconv.FormatUint(cfg.RangeSplitCount, 10)))
	}
	if cfg.TestingMaxRangeChains != 0 {
		env = append(env, zkProposerEnv("TESTING_MAX_RANGE_CHAINS", strconv.FormatUint(cfg.TestingMaxRangeChains, 10)))
	}
	if cfg.OwnedCreator != nil {
		ownedCreator, err := keys.Address(cfg.OwnedCreator)
		require.NoError(err, "need owned creator address for ZK proposer")
		env = append(env, zkProposerEnv("OWNED_CREATORS", ownedCreator.Hex()))
	}
	// Always pin the metrics port so inherited host configuration cannot
	// reach every devstack proposer and collide across parallel systems.
	// 0 keeps metrics disabled; "auto" has the proposer
	// bind a free port and report it on its startup line.
	metricsPort := "0"
	if cfg.Metrics {
		metricsPort = "auto"
	}
	env = append(env, zkProposerEnv("METRICS_PORT", metricsPort))

	logOut := logpipe.ToLoggerWithMinLevel(t.Logger().New("component", "op-zk-proposer", "src", "stdout"), log.LevelWarn)
	logErr := logpipe.ToLoggerWithMinLevel(t.Logger().New("component", "op-zk-proposer", "src", "stderr"), log.LevelWarn)
	startedChan := make(chan logpipe.LogEntry, 1)

	onLogEntry := func(e logpipe.LogEntry) {
		if strings.Contains(e.LogMessage(), zkProposerReadyMessage) {
			select {
			case startedChan <- e:
			default:
			}
		}
	}
	stdOutLogs := logpipe.LogCallback(func(line []byte) {
		e := logpipe.ParseRustStructuredLogs(line)
		logOut(e)
		onLogEntry(e)
	})
	stdErrLogs := logpipe.LogCallback(func(line []byte) {
		e := logpipe.ParseRustStructuredLogs(line)
		logErr(e)
		onLogEntry(e)
	})
	sub := NewSubProcess(t, stdOutLogs, stdErrLogs)

	require.NoError(sub.Start(execPath, nil, env), "must start op-zk-proposer")

	// Wait for the startup line, but fail fast if the process exits first
	// (e.g. a crash on boot) rather than blocking until the test times out.
	var started logpipe.LogEntry
	select {
	case started = <-startedChan:
	case <-sub.Exited():
		select {
		case started = <-startedChan:
		default:
			require.FailNow("op-zk-proposer exited before its startup line was emitted")
		}
	case <-t.Ctx().Done():
		require.NoError(t.Ctx().Err(), "need op-zk-proposer startup")
	}

	var metricsAddr string
	var metricsClient client.HTTP
	if cfg.Metrics {
		metricsAddr = loopbackMetricsAddr(t, started)
		metricsClient = client.NewBasicHTTPClient("http://"+metricsAddr, t.Logger())
	}

	t.Logger().Info("op-zk-proposer is up",
		"chain", proposerChainID, "factory", factoryAddr, "metricsAddr", metricsAddr)
	return &ZKProposerRuntime{metricsClient: metricsClient}
}

// loopbackMetricsAddr reads the metrics address the proposer reports on its
// startup line, rewritten to loopback: the proposer serves on all interfaces,
// which is not an address the test process can dial.
func loopbackMetricsAddr(t devtest.T, started logpipe.LogEntry) string {
	reported, _ := started.FieldValue("metrics_addr").(string)
	t.Require().NotEmpty(reported, "op-zk-proposer must report its metrics address")
	_, port, err := net.SplitHostPort(reported)
	t.Require().NoErrorf(err, "parse reported metrics address %q", reported)
	return net.JoinHostPort("127.0.0.1", port)
}

// elfSource returns an opener for the program ELF in elfDir, or for
// deterministic stub bytes when elfDir is empty (no SP1 guest ELF build
// available).
func elfSource(elfDir, name string) func() (io.ReadCloser, error) {
	if elfDir == "" {
		return func() (io.ReadCloser, error) {
			return io.NopCloser(strings.NewReader("stub " + name)), nil
		}
	}
	return func() (io.ReadCloser, error) {
		// os.Root confines the open to elfDir regardless of what the path
		// segments contain, making non-traversal a property of the code.
		root, err := os.OpenRoot(elfDir)
		if err != nil {
			return nil, err
		}
		defer root.Close()
		return root.Open(name)
	}
}

// writePrestateArtifact gzips the program ELF from open into dst, one of the
// prestate artifacts the proposer loads.
func writePrestateArtifact(t devtest.T, open func() (io.ReadCloser, error), dst string) {
	require := t.Require()
	in, err := open()
	require.NoError(err, "open program ELF")
	defer in.Close()
	out, err := os.OpenFile(dst, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o600)
	require.NoError(err, "create prestate artifact")
	defer out.Close()
	gz := gzip.NewWriter(out)
	_, err = io.Copy(gz, in)
	require.NoError(err, "gzip program ELF")
	require.NoError(gz.Close(), "finalize prestate artifact")
}

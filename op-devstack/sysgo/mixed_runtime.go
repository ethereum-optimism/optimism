package sysgo

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"

	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/ethclient"

	"github.com/ethereum-optimism/optimism/op-chain-ops/devkeys"
	"github.com/ethereum-optimism/optimism/op-core/forks"
	coredepset "github.com/ethereum-optimism/optimism/op-core/interop/depset"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/shared/rustbin"
	"github.com/ethereum-optimism/optimism/op-service/endpoint"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/log/logcli"
	opmetrics "github.com/ethereum-optimism/optimism/op-service/metrics"
	"github.com/ethereum-optimism/optimism/op-service/oppprof"
	oprpc "github.com/ethereum-optimism/optimism/op-service/rpc"
	sequencerConfig "github.com/ethereum-optimism/optimism/op-test-sequencer/config"
	testmetrics "github.com/ethereum-optimism/optimism/op-test-sequencer/metrics"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/builders/fakepos"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/builders/standardbuilder"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/committers/noopcommitter"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/committers/standardcommitter"
	workconfig "github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/config"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/publishers/nooppublisher"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/publishers/standardpublisher"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/sequencers/fullseq"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/signers/localkey"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/backend/work/signers/noopsigner"
	"github.com/ethereum-optimism/optimism/op-test-sequencer/sequencer/seqtypes"
)

type MixedL2CLKind string

const (
	MixedL2CLOpNode MixedL2CLKind = "op-node"
	MixedL2CLKona   MixedL2CLKind = "kona-node"
	// MixedL2CLOpReth runs kona inside the op-reth L2 EL process (op-reth's
	// --rollup.consensus.enabled).
	MixedL2CLOpReth MixedL2CLKind = "op-reth"
)

// RunsKona reports whether the L2 CL kind runs kona, as a kona-node process or inside op-reth.
func (k MixedL2CLKind) RunsKona() bool {
	return k == MixedL2CLKona || k == MixedL2CLOpReth
}

// SkipOnKonaNode skips the test when the L2 consensus layer is kona, as kona-node or inside op-reth
func SkipOnKonaNode(t devtest.T, reason string) {
	if devstackL2CLKind().RunsKona() {
		t.Skipf("skipping on kona: %s", reason)
	}
}

// SkipOnOpRethCL skips the test when the L2 CL runs inside the L2 EL, as with the op-reth CL kind,
// where stopping or starting either one stops or starts both.
func SkipOnOpRethCL(t devtest.T, reason string) {
	if devstackL2CLKind() == MixedL2CLOpReth {
		t.Skipf("skipping on the op-reth CL: %s", reason)
	}
}

func FlakyOnKonaNode(t devtest.T, reason string) {
	if devstackL2CLKind().RunsKona() {
		t.MarkFlaky(reason)
	}
}

// devstackL2CLKind returns the L2 CL kind requested via the DEVSTACK_L2CL_KIND
// environment variable. Returns the empty string when the variable is unset,
// meaning "use the runtime's default".
func devstackL2CLKind() MixedL2CLKind {
	return MixedL2CLKind(os.Getenv("DEVSTACK_L2CL_KIND"))
}

// ResolveMixedL2CLKind returns the L2 CL kind requested via DEVSTACK_L2CL_KIND,
// defaulting to op-node when the variable is unset, and fails the test on any other
// value before a node starts. Tests that build explicit MixedSingleChainNodeSpec lists
// use this so they honor the same env-driven CL selection as the higher-level
// single-chain presets.
func ResolveMixedL2CLKind(t devtest.T) MixedL2CLKind {
	switch kind := devstackL2CLKind(); kind {
	case "":
		return MixedL2CLOpNode
	case MixedL2CLOpNode, MixedL2CLKona, MixedL2CLOpReth:
		return kind
	default:
		t.Require().FailNowf("unsupported L2 CL kind", "DEVSTACK_L2CL_KIND=%q, want %q, %q or %q", kind, MixedL2CLOpNode, MixedL2CLKona, MixedL2CLOpReth)
		return "" // unreachable
	}
}

const (
	devstackL2ELOverrideBinaryEnv = "DEVSTACK_L2EL_OVERRIDE_BINARY"
	devstackL2ELOverrideArgsEnv   = "DEVSTACK_L2EL_OVERRIDE_ARGS"
)

// ResolveMixedL2ELOpts returns the op-reth options requested via the environment:
// DEVSTACK_L2EL_OVERRIDE_BINARY names a CLI-superset binary to launch instead of the
// default "op-reth", and DEVSTACK_L2EL_OVERRIDE_ARGS carries whitespace-separated extra CLI
// arguments for it. The returned slice is empty when both are unset, so callers get stock
// op-reth.
//
// This is the EL-side counterpart to ResolveMixedL2CLKind: it lets a suite outside this
// repo re-run these tests against its own EL build without forking the test bodies. The
// named binary is resolved through the usual rustbin env overrides (see OpRethWithBinary),
// whose variable name derives from the binary name — "my-builder" reads
// RUST_BINARY_PATH_MY_BUILDER, leaving the stock verifiers' RUST_BINARY_PATH_OP_RETH
// untouched. Naming the override "op-reth" would collapse that distinction, but such an
// override selects the default binary anyway.
//
// A superset binary that binds a listener the harness knows nothing about needs the args
// to move it off a fixed port, since every node here shares one host. The args only ever
// qualify an override binary, so naming them without one is rejected rather than ignored —
// a stale value in the environment would otherwise silently alter a stock run.
//
// Proofs history is disabled whenever a binary is named: the mixed runtime enables it on
// every op-reth node, but a superset binary that replaces the payload service cannot host
// op-reth's proof-history launcher, so leaving it on would either be silently ignored or
// refused at startup. A suite that needs it should run stock op-reth.
func ResolveMixedL2ELOpts(t devtest.T) []OpRethOption {
	opts, err := mixedL2ELOptsFromEnv(
		os.Getenv(devstackL2ELOverrideBinaryEnv),
		os.Getenv(devstackL2ELOverrideArgsEnv),
	)
	t.Require().NoError(err, "invalid L2 EL override environment")
	return opts
}

// mixedL2ELOptsFromEnv holds the env-independent decision behind ResolveMixedL2ELOpts so it can
// be exercised directly, including the rejection path.
func mixedL2ELOptsFromEnv(binary, rawArgs string) ([]OpRethOption, error) {
	extraArgs := strings.Fields(rawArgs)

	if binary == "" {
		if len(extraArgs) > 0 {
			return nil, fmt.Errorf("%s only qualifies an override binary; set %s or unset the args",
				devstackL2ELOverrideArgsEnv, devstackL2ELOverrideBinaryEnv)
		}
		return nil, nil
	}

	opts := []OpRethOption{OpRethWithBinary(binary), OpRethWithoutProofsHistory()}
	if len(extraArgs) > 0 {
		opts = append(opts, OpRethWithExtraArgs(extraArgs...))
	}
	return opts, nil
}

type MixedSingleChainNodeSpec struct {
	ELKey       string
	CLKey       string
	CLKind      MixedL2CLKind
	IsSequencer bool
	// IsolateFromL2P2P keeps this node off the L2 CL/EL P2P mesh: it is never peered with the
	// other nodes, so it receives no gossiped or req-resp'd unsafe blocks and must advance purely
	// by deriving from L1. Used to exercise the derivation/force-build path (FCU-with-attributes)
	// rather than the consolidation path. Defaults to false (fully peered).
	IsolateFromL2P2P bool
	// OpRethOpts are per-node op-reth options applied AFTER the shared cfg.OpRethOptions, only to
	// this node's EL. Use for options that must not reach every node — e.g. a per-node binary
	// override (OpRethWithBinary) or a flag a single node should receive while its peers reject it.
	OpRethOpts []OpRethOption
	// EnableSafeDB gives this node's CL a safe head database in a fresh temp dir, so it records
	// the L2 safe head reached as of each L1 block and serves it over optimism_safeHeadAtL1Block.
	EnableSafeDB bool
	// VerifierL1Confs is the L1 confirmation distance used by derivation in either CL.
	// It does not change the sequencer's L1 origin selection distance.
	VerifierL1Confs uint64
	// KonaForkOverrides are mainline forks, from Canyon on, that a kona-node CL learns only
	// through its fork override flags: they are left out of the rollup config file it reads and
	// supplied through KONA_NODE_OVERRIDE_<FORK> at the same activation times. Only valid with
	// CLKind MixedL2CLKona.
	KonaForkOverrides []forks.Name
}

type MixedSingleChainPresetConfig struct {
	NodeSpecs                  []MixedSingleChainNodeSpec
	WithTestSequencer          bool
	TestSequencerName          string
	LocalContractArtifactsPath string
	DeployerOptions            []DeployerOption
	BatcherOptions             []BatcherOption
	OpRethOptions              []OpRethOption
	// InteropAtGenesis activates the Lagoon hardfork at genesis on the L2 chain and provides
	// the resulting dependency set to op-node CL startup. Required by any test that exercises
	// interop-gated consensus features (e.g. SDM PostExec) without a supervisor.
	InteropAtGenesis bool
}

type mixedSingleChainNode struct {
	spec MixedSingleChainNodeSpec
	el   L2ELNode
	cl   L2CLNode
}

type MixedSingleChainRuntime struct {
	L1Network     *L1Network
	L1EL          *L1Geth
	L1CL          *L1CLNode
	L2Network     *L2Network
	Nodes         []MixedSingleChainNodeRefs
	L2Batcher     *L2Batcher
	TestSequencer *TestSequencerRuntime
}

type MixedSingleChainNodeRefs struct {
	Spec MixedSingleChainNodeSpec
	EL   L2ELNode
	CL   L2CLNode
}

type mixedNoopMetricsRegistrar struct{}

func (mixedNoopMetricsRegistrar) RegisterL2MetricsTargets(_ string, _ ...PrometheusMetricsTarget) {
}

func NewMixedSingleChainRuntime(t devtest.T, cfg MixedSingleChainPresetConfig) *MixedSingleChainRuntime {
	require := t.Require()
	require.NotEmpty(cfg.NodeSpecs, "mixed runtime requires at least one L2 node spec")

	keys, err := devkeys.NewMnemonicDevKeys(devkeys.TestMnemonic)
	require.NoError(err, "failed to derive dev keys from mnemonic")

	var l1Net *L1Network
	var l2Net *L2Network
	var depSet coredepset.DependencySet
	jwtPath, jwtSecret := writeJWTSecret(t)
	var l1EL *L1Geth
	var l1CL *L1CLNode
	startL1 := func(l1Net *L1Network) (*L1Geth, *L1CLNode) {
		l1EL, l1CL = startInProcessL1(t, l1Net, jwtPath)
		return l1EL, l1CL
	}
	if cfg.InteropAtGenesis {
		_, l1Net, l2Net, depSet = buildSingleChainWorld(t, keys, true, cfg.LocalContractArtifactsPath, nil, startL1, cfg.DeployerOptions...)
	} else {
		_, l1Net, l2Net, _ = buildSingleChainWorld(t, keys, false, cfg.LocalContractArtifactsPath, nil, startL1, cfg.DeployerOptions...)
	}

	metricsRegistrar := mixedNoopMetricsRegistrar{}

	nodes := make([]mixedSingleChainNode, 0, len(cfg.NodeSpecs))
	for _, spec := range cfg.NodeSpecs {
		// Shared options first, then this node's per-spec options (so a per-node flag can
		// override or extend the shared set without leaking to other nodes).
		nodeOpRethOpts := append(append([]OpRethOption{}, cfg.OpRethOptions...), spec.OpRethOpts...)
		el := startMixedOpRethNode(t, l2Net, spec.ELKey, jwtPath, jwtSecret, metricsRegistrar, nodeOpRethOpts...)

		safeDBPath := ""
		if spec.EnableSafeDB {
			safeDBPath = t.TempDirWithPrefix("safedb-" + NewComponentTarget(spec.CLKey, l2Net.ChainID()).String())
		}

		var cl L2CLNode
		switch spec.CLKind {
		case MixedL2CLOpNode:
			require.Empty(spec.KonaForkOverrides, "KonaForkOverrides is only supported for kona-node")
			cl = startL2CLNode(t, keys, l1Net, l2Net, l1EL, l1CL, el, jwtSecret, l2CLNodeStartConfig{
				Key:           spec.CLKey,
				IsSequencer:   spec.IsSequencer,
				NoDiscovery:   true,
				DependencySet: depSet,
				L2CLOptions: []L2CLOption{L2CLOptionFn(func(_ devtest.T, _ ComponentTarget, cfg *L2CLConfig) {
					cfg.SafeDBPath = safeDBPath
					cfg.VerifierL1Confs = spec.VerifierL1Confs
				})},
			})
		case MixedL2CLKona, MixedL2CLOpReth:
			cl = startMixedKonaNode(
				t,
				keys,
				l1Net,
				l2Net,
				l1EL,
				l1CL,
				el,
				spec.CLKey,
				spec.ELKey,
				konaNodeStartConfig{
					InOpReth:      spec.CLKind == MixedL2CLOpReth,
					DependencySet: depSet,
					ForkOverrides: spec.KonaForkOverrides,
					L2CLConfig: resolveKonaL2CLConfig(t, spec.CLKey, l2Net.ChainID(), spec.IsSequencer, "", []L2CLOption{
						L2CLOptionFn(func(_ devtest.T, _ ComponentTarget, cfg *L2CLConfig) {
							cfg.SafeDBPath = safeDBPath
							cfg.VerifierL1Confs = spec.VerifierL1Confs
						}),
					}),
				},
			)
		default:
			require.FailNowf("unsupported CL kind", "unsupported mixed CL kind %q", spec.CLKind)
		}

		nodes = append(nodes, mixedSingleChainNode{
			spec: spec,
			el:   el,
			cl:   cl,
		})
	}

	for i := range nodes {
		for j := range i {
			// Skip peering any pair involving an isolated node, so it stays off the L2 P2P mesh
			// and can only learn the chain by deriving it from L1.
			if nodes[i].spec.IsolateFromL2P2P || nodes[j].spec.IsolateFromL2P2P {
				continue
			}
			connectL2CLPeers(t, t.Logger(), nodes[i].cl, nodes[j].cl)
			connectL2ELPeers(t, t.Logger(), nodes[i].el.UserRPC(), nodes[j].el.UserRPC())
		}
	}

	var sequencerNode *mixedSingleChainNode
	for i := range nodes {
		if nodes[i].spec.IsSequencer {
			sequencerNode = &nodes[i]
			break
		}
	}
	require.NotNil(sequencerNode, "mixed runtime requires at least one sequencer node")

	l2Batcher := startMinimalBatcher(t, keys, l2Net, l1EL, sequencerNode.cl, sequencerNode.el, cfg.BatcherOptions...)

	var testSequencer *testSequencer
	if cfg.WithTestSequencer {
		testSequencerName := cfg.TestSequencerName
		if testSequencerName == "" {
			testSequencerName = "test-sequencer"
		}
		testSequencer = startTestSequencerForRPCs(
			t,
			keys,
			testSequencerName,
			jwtPath,
			jwtSecret,
			l1Net,
			l1EL,
			l1CL,
			l2Net.ChainID(),
			sequencerNode.el.UserRPC(),
			sequencerNode.cl.UserRPC(),
		)
	}

	return &MixedSingleChainRuntime{
		L1Network:     l1Net,
		L1EL:          l1EL,
		L1CL:          l1CL,
		L2Network:     l2Net,
		Nodes:         mixedNodeRefs(nodes),
		L2Batcher:     l2Batcher,
		TestSequencer: newTestSequencerRuntime(testSequencer, cfg.TestSequencerName),
	}
}

func mixedNodeRefs(nodes []mixedSingleChainNode) []MixedSingleChainNodeRefs {
	out := make([]MixedSingleChainNodeRefs, 0, len(nodes))
	for _, node := range nodes {
		out = append(out, MixedSingleChainNodeRefs{
			Spec: node.spec,
			EL:   node.el,
			CL:   node.cl,
		})
	}
	return out
}

// buildMixedOpRethNode constructs an OpReth node without starting it.
func buildMixedOpRethNode(
	t devtest.T,
	l2Net *L2Network,
	key string,
	jwtPath string,
	jwtSecret [32]byte,
	metricsRegistrar L2MetricsRegistrar,
	opts ...OpRethOption,
) *OpReth {
	tempDir := t.TempDirWithPrefix("l2-el-" + NewComponentTarget(key, l2Net.ChainID()).String())

	data, err := json.Marshal(l2Net.genesis)
	t.Require().NoError(err, "must json-encode genesis")
	chainConfigPath := filepath.Join(tempDir, "genesis.json")
	t.Require().NoError(os.WriteFile(chainConfigPath, data, 0o640), "must write genesis file")

	dataDirPath := filepath.Join(tempDir, "data")

	logDirPath := filepath.Join(tempDir, "logs")
	t.Require().NoError(os.MkdirAll(logDirPath, 0o755), "must create logs dir")

	tempP2PPath := filepath.Join(tempDir, "p2pkey.txt")

	// Apply options before resolving the binary so OpRethWithBinary can select a CLI-compatible
	// superset binary. cfg.ExtraArgs is appended to the CLI further below.
	opRethCfg := DefaultOpRethConfig()
	OpRethOptionBundle(opts).Apply(t, NewComponentTarget(key, l2Net.ChainID()), opRethCfg)
	elBinary := opRethCfg.Binary
	if elBinary == "" {
		elBinary = "op-reth"
	}

	execPath, err := rustbin.Spec{
		SrcDir:  "rust",
		Package: elBinary,
		Binary:  elBinary,
	}.EnsureExists(t.Ctx(), t.Logger())
	t.Require().NoError(err, "%s binary not available (build with 'just build-rust-release', set RUST_JIT_BUILD=1, or set RUST_BINARY_PATH_<NAME> for a binary built from another repo)", elBinary)

	args := []string{
		"node",
		"--addr=127.0.0.1",
		"--authrpc.addr=127.0.0.1",
		"--authrpc.jwtsecret=" + jwtPath,
		"--authrpc.port=0",
		"--builder.deadline=2",
		"--builder.interval=100ms",
		"--chain=" + chainConfigPath,
		"--color=never",
		// Devnet chains are in neither the superchain registry nor alloy-chains, so op-reth
		// can't derive the block time that dates its pending block.
		"--rollup.block-time=" + strconv.FormatUint(l2Net.rollupCfg.BlockTime, 10),
		"--datadir=" + dataDirPath,
		"--disable-discovery",
		"--http",
		"--http.api=admin,debug,eth,net,trace,txpool,web3,rpc,reth,miner",
		"--http.addr=127.0.0.1",
		"--http.port=0",
		"--ipcdisable",
		"--log.file.directory=" + logDirPath,
		"--log.stdout.format=json",
		"--nat=none",
		"--p2p-secret-key=" + tempP2PPath,
		"--port=0",
		"--txpool.minimum-priority-fee=1",
		"--txpool.nolocals",
		"--with-unused-ports",
		"--ws",
		"--ws.api=admin,debug,eth,net,trace,txpool,web3,rpc,reth,miner",
		"--ws.addr=127.0.0.1",
		"--ws.port=0",
		"-vvvv",
	}

	if areMetricsEnabled() {
		args = append(args, "--metrics=127.0.0.1:0")
	}

	dataDirs := []string{dataDirPath}
	initCmds := [][]string{{
		"init",
		"--datadir=" + dataDirPath,
		"--chain=" + chainConfigPath,
	}}

	if !opRethCfg.DisableProofsHistory {
		proofHistoryDir := filepath.Join(tempDir, "proof-history")
		dataDirs = append(dataDirs, proofHistoryDir)
		initCmds = append(initCmds, []string{
			"proofs",
			"init",
			"--datadir=" + dataDirPath,
			"--chain=" + chainConfigPath,
			"--proofs-history.storage-path=" + proofHistoryDir,
		})

		args = append(
			args,
			"--proofs-history",
			"--proofs-history.window=10000",
			"--proofs-history.storage-path="+proofHistoryDir,
		)
	}

	interopURLs := opRethCfg.InteropURLs
	filterInExtraArgs := slices.ContainsFunc(opRethCfg.ExtraArgs, func(arg string) bool {
		return strings.HasPrefix(arg, "--rollup.interop-http")
	})
	// Gate on the genesis op-reth boots from, not the rollup config, which may be overridden alone.
	if len(interopURLs) == 0 && !filterInExtraArgs && l2Net.genesis.Config.LagoonTime != nil {
		interopURLs = []string{startPermissiveInteropFilter(t)}
	}
	for _, url := range interopURLs {
		args = append(args, "--rollup.interop-http="+url)
	}
	args = append(args, opRethCfg.ExtraArgs...)

	node := &OpReth{
		name:               key,
		chainID:            l2Net.ChainID(),
		jwtPath:            jwtPath,
		jwtSecret:          jwtSecret,
		authRPC:            "",
		userRPC:            "",
		execPath:           execPath,
		args:               args,
		env:                []string{},
		dataDirs:           dataDirs,
		initCmds:           initCmds,
		p:                  t,
		l2MetricsRegistrar: metricsRegistrar,
	}
	node.initData()
	return node
}

func startMixedOpRethNode(
	t devtest.T,
	l2Net *L2Network,
	key string,
	jwtPath string,
	jwtSecret [32]byte,
	metricsRegistrar L2MetricsRegistrar,
	opts ...OpRethOption,
) *OpReth {
	node := buildMixedOpRethNode(t, l2Net, key, jwtPath, jwtSecret, metricsRegistrar, opts...)
	t.Logger().Info("Starting op-reth", "name", key, "chain", l2Net.ChainID())
	node.Start()
	t.Cleanup(node.Stop)
	t.Logger().Info("op-reth is ready", "name", key, "chain", l2Net.ChainID(), "userRPC", node.userRPC, "authRPC", node.authRPC)
	return node
}

// startMixedOpRethNodeWithInteropURL builds and starts an OpReth node
// with --rollup.interop-http pointing at the given URL.
func startMixedOpRethNodeWithInteropURL(
	t devtest.T,
	l2Net *L2Network,
	key string,
	jwtPath string,
	jwtSecret [32]byte,
	metricsRegistrar L2MetricsRegistrar,
	interopURL string,
	opts ...OpRethOption,
) *OpReth {
	opts = append(opts, OpRethWithInteropURL(interopURL))
	node := buildMixedOpRethNode(t, l2Net, key, jwtPath, jwtSecret, metricsRegistrar, opts...)
	t.Logger().Info("Starting op-reth with interop filter URL",
		"name", key, "chain", l2Net.ChainID(), "interopURL", interopURL)
	node.Start()
	t.Cleanup(node.Stop)
	t.Logger().Info("op-reth is ready", "name", key, "chain", l2Net.ChainID(), "userRPC", node.userRPC, "authRPC", node.authRPC)
	return node
}

func startMixedKonaNode(
	t devtest.T,
	keys devkeys.Keys,
	l1Net *L1Network,
	l2Net *L2Network,
	l1EL L1ELNode,
	l1CL *L1CLNode,
	l2EL L2ELNode,
	clKey string,
	elKey string,
	startCfg konaNodeStartConfig,
) L2CLNode {
	opReth, isOpReth := l2EL.(*OpReth)
	if startCfg.InOpReth {
		t.Require().Truef(isOpReth, "the %s L2 CL runs inside its L2 EL, which must be op-reth, not %T", MixedL2CLOpReth, l2EL)
	}

	tempKonaDir := t.TempDirWithPrefix("l2-cl-kona-" + NewComponentTarget(clKey, l2Net.ChainID()).String())

	tempP2PPath := filepath.Join(tempKonaDir, "p2pkey.txt")

	rollupCfg, forkOverrideEnv, err := konaForkOverrides(l2Net.rollupCfg, startCfg.ForkOverrides)
	t.Require().NoError(err, "invalid kona-node fork overrides")
	tempRollupCfgPath := filepath.Join(tempKonaDir, "rollup.json")
	rollupCfgData, err := json.Marshal(rollupCfg)
	t.Require().NoError(err, "must write rollup config")
	t.Require().NoError(os.WriteFile(tempRollupCfgPath, rollupCfgData, 0o640))

	tempL1CfgPath := filepath.Join(tempKonaDir, "l1-chain-config.json")
	l1CfgData, err := json.Marshal(l1Net.genesis.Config)
	t.Require().NoError(err, "must write l1 chain config")
	t.Require().NoError(os.WriteFile(tempL1CfgPath, l1CfgData, 0o640))

	envVars := []string{
		"KONA_NODE_L1_ETH_RPC=" + l1EL.UserRPC(),
		"KONA_NODE_L1_BEACON=" + l1CL.beaconHTTPAddr,
		"KONA_NODE_L2_ENGINE_RPC=" + strings.ReplaceAll(l2EL.EngineRPC(), "ws://", "http://"),
		"KONA_NODE_L2_ENGINE_AUTH=" + l2EL.JWTPath(),
		"KONA_NODE_ROLLUP_CONFIG=" + tempRollupCfgPath,
		"KONA_NODE_L1_CHAIN_CONFIG=" + tempL1CfgPath,
		"KONA_NODE_P2P_PRIV_PATH=" + tempP2PPath,
		// Poll L1 finality as often as op-node's devstack node does (L1EpochPollInterval). With
		// kona's 384s default, finality would barely move in a test, and two kona nodes that poll
		// out of phase would hold finalized L1 blocks up to an interval apart.
		"KONA_NODE_L1_EPOCH_POLL_INTERVAL=2", // seconds
		// Serve the opstack block-building API the test sequencer drives, as every devstack
		// op-node does (ExperimentalOPStackAPI).
		"KONA_NODE_EXPERIMENTAL_SEQUENCER_API=true",
		propagateEnvVarOrDefault("KONA_NODE_RPC_ADDR", "127.0.0.1"),
		propagateEnvVarOrDefault("KONA_NODE_RPC_PORT", "0"),
		propagateEnvVarOrDefault("KONA_LOG_LEVEL", "3"),
		propagateEnvVarOrDefault("KONA_LOG_STDOUT_FORMAT", "json"),
		propagateEnvVarOrDefault("KONA_NODE_P2P_LISTEN_IP", "127.0.0.1"),
		propagateEnvVarOrDefault("KONA_NODE_P2P_LISTEN_TCP_PORT", "0"),
		propagateEnvVarOrDefault("KONA_NODE_P2P_LISTEN_UDP_PORT", "0"),
	}
	envVars = append(envVars, forkOverrideEnv...)

	// When Interop/Lagoon is scheduled, kona-node refuses to start without an interop
	// dependency set (to avoid silent state divergence at activation). Mirror the depset
	// op-node receives by serializing it to JSON — the format matches what kona expects.
	if startCfg.DependencySet != nil {
		depSetData, err := json.Marshal(startCfg.DependencySet)
		t.Require().NoError(err, "must marshal interop dependency set")
		tempDepSetPath := filepath.Join(tempKonaDir, "interop-depset.json")
		t.Require().NoError(os.WriteFile(tempDepSetPath, depSetData, 0o640), "must write interop dependency set")
		envVars = append(envVars, "KONA_NODE_INTEROP_DEPENDENCY_SET="+tempDepSetPath)
	}

	if startCfg.L2CLConfig.IsSequencer {
		p2pKey, err := keys.Secret(devkeys.SequencerP2PRole.Key(l2Net.ChainID().ToBig()))
		t.Require().NoError(err, "need p2p key for sequencer")
		p2pKeyHex := "0x" + hex.EncodeToString(crypto.FromECDSA(p2pKey))
		tempSeqKeyPath := filepath.Join(tempKonaDir, "p2p-sequencer.txt")
		t.Require().NoError(os.WriteFile(tempSeqKeyPath, []byte(p2pKeyHex), 0o640))
		envVars = append(envVars,
			"KONA_NODE_P2P_SEQUENCER_KEY_PATH="+tempSeqKeyPath,
			"KONA_NODE_SEQUENCER_L1_CONFS=2",
			"KONA_NODE_MODE=Sequencer",
		)
	} else {
		envVars = append(envVars, "KONA_NODE_MODE=Validator")
	}
	envVars = append(envVars, konaL2CLEnv(startCfg.L2CLConfig, startCfg.SequencerStopped)...)

	if startCfg.InOpReth {
		// op-reth takes each kona-node flag renamed under --rollup.consensus.
		var args []string
		if startCfg.InteropAuthorityRPC != "" {
			args = append(args, "--rollup.consensus.interop.authority-rpc="+startCfg.InteropAuthorityRPC)
		}
		t.Logger().Info("Starting kona inside op-reth", "name", clKey, "chain", l2Net.ChainID(), "el", elKey)
		cl := opReth.EnableRollupConsensus(envVars, args...)
		t.Logger().Info("Kona inside op-reth is up", "name", clKey, "chain", l2Net.ChainID(), "rpc", cl.UserRPC())
		return cl
	}
	if startCfg.InteropAuthorityRPC != "" {
		envVars = append(envVars, "KONA_NODE_INTEROP_AUTHORITY_RPC="+startCfg.InteropAuthorityRPC)
	}

	execPath, err := rustbin.Spec{
		SrcDir:  "rust/kona",
		Package: "kona-node",
		Binary:  "kona-node",
	}.EnsureExists(t.Ctx(), t.Logger())
	t.Require().NoError(err, "prepare kona-node binary")
	t.Require().NotEmpty(execPath, "kona-node binary path resolved")

	k := &KonaNode{
		name:     clKey,
		chainID:  l2Net.ChainID(),
		userRPC:  "",
		execPath: execPath,
		args:     []string{"node"},
		env:      envVars,
		p:        t,
	}
	t.Logger().Info("Starting kona-node", "name", clKey, "chain", l2Net.ChainID(), "el", elKey)
	k.Start()
	t.Cleanup(k.Stop)
	t.Logger().Info("Kona-node is up", "name", clKey, "chain", l2Net.ChainID(), "rpc", k.UserRPC())
	return k
}

func startTestSequencerForRPCs(
	t devtest.T,
	keys devkeys.Keys,
	testSequencerName string,
	jwtPath string,
	jwtSecret [32]byte,
	l1Net *L1Network,
	l1EL *L1Geth,
	l1CL *L1CLNode,
	l2ChainID eth.ChainID,
	l2ELRPC string,
	l2CLRPC string,
) *testSequencer {
	require := t.Require()
	logger := t.Logger().New("component", "test-sequencer")

	l1ELClient, err := ethclient.DialContext(t.Ctx(), l1EL.UserRPC())
	require.NoError(err, "failed to dial L1 EL RPC for test-sequencer")
	t.Cleanup(l1ELClient.Close)

	engineCl, err := dialEngine(t.Ctx(), l1EL.AuthRPC(), jwtSecret)
	require.NoError(err, "failed to dial L1 engine API for test-sequencer")
	t.Cleanup(func() {
		engineCl.inner.Close()
	})

	l1ChainID := l1Net.ChainID()

	bidL1 := seqtypes.BuilderID("test-l1-builder")
	cidL1 := seqtypes.CommitterID("test-noop-committer")
	sidL1 := seqtypes.SignerID("test-noop-signer")
	pidL1 := seqtypes.PublisherID("test-noop-publisher")
	seqIDL1 := seqtypes.SequencerID("test-seq-" + l1ChainID.String())

	ensemble := &workconfig.Ensemble{
		Builders: map[seqtypes.BuilderID]*workconfig.BuilderEntry{
			bidL1: {
				L1: &fakepos.Config{
					ChainConfig:       l1Net.genesis.Config,
					EngineAPI:         engineCl,
					Backend:           l1ELClient,
					Beacon:            l1CL.beacon,
					FinalizedDistance: 20,
					SafeDistance:      10,
					BlockTime:         l1Net.blockTime,
				},
			},
		},
		Signers: map[seqtypes.SignerID]*workconfig.SignerEntry{
			sidL1: {Noop: &noopsigner.Config{}},
		},
		Committers: map[seqtypes.CommitterID]*workconfig.CommitterEntry{
			cidL1: {Noop: &noopcommitter.Config{}},
		},
		Publishers: map[seqtypes.PublisherID]*workconfig.PublisherEntry{
			pidL1: {Noop: &nooppublisher.Config{}},
		},
		Sequencers: map[seqtypes.SequencerID]*workconfig.SequencerEntry{
			seqIDL1: {
				Full: &fullseq.Config{
					ChainID:   l1ChainID,
					Builder:   bidL1,
					Signer:    sidL1,
					Committer: cidL1,
					Publisher: pidL1,
				},
			},
		},
	}

	bidL2 := seqtypes.BuilderID("test-standard-builder")
	cidL2 := seqtypes.CommitterID("test-standard-committer")
	sidL2 := seqtypes.SignerID("test-local-signer")
	pidL2 := seqtypes.PublisherID("test-standard-publisher")
	seqIDL2 := seqtypes.SequencerID("test-seq-" + l2ChainID.String())

	p2pKey, err := keys.Secret(devkeys.SequencerP2PRole.Key(l2ChainID.ToBig()))
	require.NoError(err, "need p2p key for test sequencer")
	rawKey := hexutil.Bytes(crypto.FromECDSA(p2pKey))

	ensemble.Builders[bidL2] = &workconfig.BuilderEntry{
		Standard: &standardbuilder.Config{
			L1ChainConfig: l1Net.genesis.Config,
			L1EL: endpoint.MustRPC{
				Value: endpoint.HttpURL(l1EL.UserRPC()),
			},
			L2EL: endpoint.MustRPC{
				Value: endpoint.HttpURL(l2ELRPC),
			},
			L2CL: endpoint.MustRPC{
				Value: endpoint.HttpURL(l2CLRPC),
			},
		},
	}
	ensemble.Signers[sidL2] = &workconfig.SignerEntry{
		LocalKey: &localkey.Config{
			RawKey:  &rawKey,
			ChainID: l2ChainID,
		},
	}
	ensemble.Committers[cidL2] = &workconfig.CommitterEntry{
		Standard: &standardcommitter.Config{
			RPC: endpoint.MustRPC{
				Value: endpoint.HttpURL(l2CLRPC),
			},
		},
	}
	ensemble.Publishers[pidL2] = &workconfig.PublisherEntry{
		Standard: &standardpublisher.Config{
			RPC: endpoint.MustRPC{
				Value: endpoint.HttpURL(l2CLRPC),
			},
		},
	}
	ensemble.Sequencers[seqIDL2] = &workconfig.SequencerEntry{
		Full: &fullseq.Config{
			ChainID:            l2ChainID,
			Builder:            bidL2,
			Signer:             sidL2,
			Committer:          cidL2,
			Publisher:          pidL2,
			SequencerConfDepth: 2,
			SequencerEnabled:   true,
			SequencerStopped:   false,
		},
	}

	jobs := work.NewJobRegistry()
	startedEnsemble, err := ensemble.Start(t.Ctx(), &work.StartOpts{
		Log:     logger,
		Metrics: &testmetrics.NoopMetrics{},
		Jobs:    jobs,
	})
	require.NoError(err, "failed to start test-sequencer ensemble")

	cfg := &sequencerConfig.Config{
		MetricsConfig: opmetrics.CLIConfig{
			Enabled: false,
		},
		PprofConfig: oppprof.CLIConfig{
			ListenEnabled: false,
		},
		LogConfig: logcli.CLIConfig{
			Level:  log.LevelDebug,
			Format: log.FormatText,
		},
		RPC: oprpc.CLIConfig{
			ListenAddr:  "127.0.0.1",
			ListenPort:  0,
			EnableAdmin: true,
		},
		Ensemble:      startedEnsemble,
		JWTSecretPath: jwtPath,
		Version:       "dev",
		MockRun:       false,
	}

	sq, err := sequencer.FromConfig(t.Ctx(), cfg, logger)
	require.NoError(err, "failed to initialize test-sequencer service")
	require.NoError(sq.Start(t.Ctx()), "failed to start test-sequencer service")

	t.Cleanup(func() {
		ctx, cancel := context.WithCancel(t.Ctx())
		cancel()
		logger.Info("Closing test-sequencer service")
		closeErr := sq.Stop(ctx)
		logger.Info("Closed test-sequencer service", "err", closeErr)
	})

	adminRPC := sq.RPC()
	controlRPCs := map[eth.ChainID]string{
		l1ChainID: adminRPC + "/sequencers/" + seqIDL1.String(),
		l2ChainID: adminRPC + "/sequencers/" + seqIDL2.String(),
	}

	return &testSequencer{
		name:       testSequencerName,
		adminRPC:   adminRPC,
		jwtSecret:  jwtSecret,
		controlRPC: controlRPCs,
		service:    sq,
	}
}

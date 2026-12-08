package sysgo

import (
	"context"
	"fmt"
	"net/url"
	"os"
	"os/exec"
	"strings"
	"sync"

	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/stack"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/logpipe"
	"github.com/ethereum-optimism/optimism/op-service/tasks"
	"github.com/ethereum-optimism/optimism/op-service/testutils/tcpproxy"
)

// OpRethConfig holds the configurable knobs applied to an op-reth node before it is started.
type OpRethConfig struct {
	// ExtraArgs are appended to the generated CLI args.
	ExtraArgs []string
	// Binary selects the EL binary to launch. Empty means "op-reth". A CLI-compatible superset
	// (any binary that accepts every op-reth subcommand/flag, plus optionally its own additive
	// flags) may be selected via OpRethWithBinary.
	Binary string
	// DisableProofsHistory skips the proofs-history init + runtime flags for this node. The mixed
	// runtime otherwise enables proofs-history on every op-reth node; some CLI-superset binaries
	// reject --proofs-history in the mode under test.
	DisableProofsHistory bool
	// InteropURLs are the interop filter HTTP endpoints, combined by quorum. With none, on a chain
	// that schedules interop, devstack starts a filter that accepts every interop tx and points the
	// node at it; op-reth itself would reject every interop tx without a filter.
	InteropURLs []string
}

// DefaultOpRethConfig returns a zero-valued OpRethConfig that callers can mutate via OpRethOptions.
func DefaultOpRethConfig() *OpRethConfig {
	return &OpRethConfig{}
}

// OpRethOption customises an OpRethConfig for a specific component target.
type OpRethOption interface {
	Apply(p devtest.T, target ComponentTarget, cfg *OpRethConfig)
}

// OpRethOptionFn adapts a plain function into an OpRethOption.
type OpRethOptionFn func(p devtest.T, target ComponentTarget, cfg *OpRethConfig)

var _ OpRethOption = OpRethOptionFn(nil)

// Apply invokes the underlying function against the supplied config.
func (fn OpRethOptionFn) Apply(p devtest.T, target ComponentTarget, cfg *OpRethConfig) {
	fn(p, target, cfg)
}

// OpRethOptionBundle applies multiple OpRethOptions in order.
type OpRethOptionBundle []OpRethOption

var _ OpRethOption = OpRethOptionBundle(nil)

// Apply runs each contained option against cfg, failing the test on a nil entry.
func (b OpRethOptionBundle) Apply(p devtest.T, target ComponentTarget, cfg *OpRethConfig) {
	for _, opt := range b {
		p.Require().NotNil(opt, "cannot Apply nil OpRethOption")
		opt.Apply(p, target, cfg)
	}
}

// OpRethWithExtraArgs appends raw CLI arguments to the op-reth invocation.
func OpRethWithExtraArgs(args ...string) OpRethOption {
	return OpRethOptionFn(func(p devtest.T, _ ComponentTarget, cfg *OpRethConfig) {
		cfg.ExtraArgs = append(cfg.ExtraArgs, args...)
	})
}

// OpRethWithBinary selects the EL binary to launch instead of the default "op-reth". The binary
// must be a CLI superset of op-reth (it is invoked with op-reth's subcommands and flags). A binary
// that lives outside this repo is resolved via the rustbin env overrides keyed off its name —
// RUST_BINARY_PATH_<NAME> (or RUST_SRC_DIR_<NAME> + RUST_JIT_BUILD), with <NAME> the upper-snake-cased
// binary name.
func OpRethWithBinary(binary string) OpRethOption {
	return OpRethOptionFn(func(p devtest.T, _ ComponentTarget, cfg *OpRethConfig) {
		cfg.Binary = binary
	})
}

// OpRethWithoutProofsHistory disables the proofs-history subsystem for this node. The mixed runtime
// enables proofs-history on every op-reth node by default; use this for a CLI-superset binary that
// rejects --proofs-history in the mode under test.
func OpRethWithoutProofsHistory() OpRethOption {
	return OpRethOptionFn(func(p devtest.T, _ ComponentTarget, cfg *OpRethConfig) {
		cfg.DisableProofsHistory = true
	})
}

// OpRethWithInteropURL wires the op-reth node to the given interop filter HTTP endpoint.
// An empty interopURL is a no-op so callers can pass the value unconditionally.
func OpRethWithInteropURL(interopURL string) OpRethOption {
	return OpRethOptionFn(func(p devtest.T, _ ComponentTarget, cfg *OpRethConfig) {
		if interopURL == "" {
			return
		}
		cfg.InteropURLs = append(cfg.InteropURLs, interopURL)
	})
}

type OpReth struct {
	mu sync.Mutex

	name      string
	chainID   eth.ChainID
	jwtPath   string
	jwtSecret [32]byte
	authRPC   string
	userRPC   string

	authProxy *tcpproxy.Proxy
	userProxy *tcpproxy.Proxy
	// rollupProxy serves the RPC of the kona rollup node running in this process, once
	// EnableRollupConsensus has started one.
	rollupProxy *tcpproxy.Proxy

	execPath string
	args     []string
	// Each entry is of the form "key=value".
	env []string

	// dataDirs lists every directory holding chain data, including --datadir;
	// initCmds populate them from genesis.
	dataDirs []string
	initCmds [][]string

	p devtest.T

	sub *SubProcess

	l2MetricsRegistrar L2MetricsRegistrar
}

var _ L2ELNode = (*OpReth)(nil)
var _ stack.Wipeable = (*OpReth)(nil)

func (n *OpReth) Start() {
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.sub != nil {
		n.p.Logger().Warn("op-reth already started")
		return
	}
	if n.authProxy == nil {
		n.authProxy = tcpproxy.New(n.p.Logger())
		n.p.Require().NoError(n.authProxy.Start())
		n.p.Cleanup(func() {
			n.authProxy.Close()
		})
		n.authRPC = "ws://" + n.authProxy.Addr()
	}
	if n.userProxy == nil {
		n.userProxy = tcpproxy.New(n.p.Logger())
		n.p.Require().NoError(n.userProxy.Start())
		n.p.Cleanup(func() {
			n.userProxy.Close()
		})
		n.userRPC = "ws://" + n.userProxy.Addr()
	}
	stdoutLogger := n.p.Logger().New("component", "op-reth", "src", "stdout", "name", n.name, "chain", n.chainID)
	stdoutInfo := logpipe.ToLoggerWithMinLevel(stdoutLogger, log.LevelInfo)
	// Peer-disconnect reasons are logged below INFO under net::session / net::peers.
	// Raise those entries to INFO (original level kept as an attribute) so they
	// survive the devtest INFO log filter and peer drops stay diagnosable.
	stdoutNetPeers := logpipe.ToLoggerRaisedToLevel(stdoutLogger, log.LevelInfo)
	logOut := func(e logpipe.LogEntry) {
		if r, ok := e.(logpipe.StructuredRustLogEntry); ok &&
			(strings.HasPrefix(r.Target, "net::session") || strings.HasPrefix(r.Target, "net::peers")) {
			stdoutNetPeers(e)
			return
		}
		stdoutInfo(e)
	}
	logErr := logpipe.ToLoggerWithMinLevel(n.p.Logger().New("component", "op-reth", "src", "stderr", "name", n.name, "chain", n.chainID), log.LevelWarn)

	authRPCChan := make(chan string, 1)
	defer close(authRPCChan)

	metricsTargetChan := make(chan PrometheusMetricsTarget, 1)
	defer close(metricsTargetChan)

	userRPCChan := make(chan string, 1)
	defer close(userRPCChan)

	rollupRPCChan := make(chan string, 1)
	defer close(rollupRPCChan)
	onLogEntry := func(e logpipe.LogEntry) {
		msg := e.LogMessage()
		if msg == "RPC server bound to address" {
			select {
			case rollupRPCChan <- "http://" + e.FieldValue("addr").(string):
			default:
			}
		} else if msg == "RPC WS server started" {
			select {
			case userRPCChan <- "ws://" + e.FieldValue("url").(string):
			default:
			}
		} else if msg == "RPC auth server started" {
			select {
			case authRPCChan <- "ws://" + e.FieldValue("url").(string):
			default:
			}
		} else if metricsUrl, found := strings.CutPrefix(msg, "Starting metrics endpoint at "); found {
			// expected format: "Starting metrics endpoint at 127.0.0.1:9091"
			if !strings.HasPrefix(metricsUrl, "http") {
				metricsUrl = fmt.Sprintf("http://%s", metricsUrl)
			}
			parsedUrl, err := url.Parse(metricsUrl)
			n.p.Require().NoError(err, "invalid metrics url output to logs", "log", msg)
			n.p.Require().NotEmpty(parsedUrl.Port(), "empty port in logged metrics url", "log", msg)
			metricsTargetChan <- NewPrometheusMetricsTarget(parsedUrl.Hostname(), parsedUrl.Port(), false)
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
	})
	n.sub = NewSubProcess(n.p, stdOutLogs, stdErrLogs)

	err := n.sub.Start(n.execPath, n.args, n.env)
	n.p.Require().NoError(err, "Must start")

	var userRPCAddr, authRPCAddr string
	n.p.Require().NoError(tasks.Await(n.p.Ctx(), userRPCChan, &userRPCAddr), "need user RPC")
	n.p.Require().NoError(tasks.Await(n.p.Ctx(), authRPCChan, &authRPCAddr), "need auth RPC")

	if areMetricsEnabled() {
		var metricsTarget PrometheusMetricsTarget
		n.p.Require().NoError(tasks.Await(n.p.Ctx(), metricsTargetChan, &metricsTarget), "need metrics endpoint")
		n.l2MetricsRegistrar.RegisterL2MetricsTargets(n.name, metricsTarget)
	}

	// A rollup node in this process dials the auth proxy as soon as op-reth's RPC servers are up,
	// and retries for only a few seconds, so set the upstream before waiting on its RPC.
	n.userProxy.SetUpstream(ProxyAddr(n.p.Require(), userRPCAddr))
	n.authProxy.SetUpstream(ProxyAddr(n.p.Require(), authRPCAddr))

	if n.rollupProxy != nil {
		// Fail fast if op-reth exits first, as it does when its rollup node fails to start.
		var rollupRPCAddr string
		select {
		case rollupRPCAddr = <-rollupRPCChan:
		case <-n.sub.Exited():
			// The address may have been logged in the same instant the process exited.
			select {
			case rollupRPCAddr = <-rollupRPCChan:
			default:
				n.p.Require().FailNow("op-reth exited before its rollup node RPC server became ready")
			}
		case <-n.p.Ctx().Done():
			n.p.Require().NoError(n.p.Ctx().Err(), "need rollup node RPC")
		}
		n.rollupProxy.SetUpstream(ProxyAddr(n.p.Require(), rollupRPCAddr))
	}
}

// EnableRollupConsensus restarts op-reth with the kona rollup node running in the same process,
// configured by the KONA_NODE_* variables of env and the --rollup.consensus.* flags of args, and
// returns the rollup node.
func (n *OpReth) EnableRollupConsensus(env []string, args ...string) L2CLNode {
	proxy := tcpproxy.New(n.p.Logger())
	n.p.Require().NoError(proxy.Start())
	n.p.Cleanup(func() {
		proxy.Close()
	})

	n.Stop()
	func() {
		n.mu.Lock()
		defer n.mu.Unlock()
		n.p.Require().Nil(n.rollupProxy, "rollup consensus is already enabled")
		n.args = append(n.args, "--rollup.consensus.enabled")
		n.args = append(n.args, args...)
		n.env = append(n.env, env...)
		n.rollupProxy = proxy
	}()
	n.Start()
	return &OpRethRollupNode{el: n}
}

// OpRethRollupNode is the kona rollup node running inside an op-reth process.
//
// It shares the op-reth process, so starting or stopping it starts or stops op-reth.
type OpRethRollupNode struct {
	el *OpReth
}

var _ L2CLNode = (*OpRethRollupNode)(nil)

func (r *OpRethRollupNode) Start() { r.el.Start() }

func (r *OpRethRollupNode) Stop() { r.el.Stop() }

func (r *OpRethRollupNode) StartControlled(ctx context.Context) error {
	return r.el.StartControlled(ctx)
}

func (r *OpRethRollupNode) StopControlled(ctx context.Context) error {
	return r.el.StopControlled(ctx)
}

func (r *OpRethRollupNode) Running() bool { return r.el.Running() }

func (r *OpRethRollupNode) UserRPC() string { return "http://" + r.el.rollupProxy.Addr() }

// EL is the op-reth process the rollup node runs in.
func (r *OpRethRollupNode) EL() *OpReth { return r.el }

// Stop stops the op-reth node.
func (n *OpReth) Stop() {
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.sub == nil {
		n.p.Logger().Warn("op-reth already stopped")
		return
	}
	n.clearProxyUpstreams()
	err := n.sub.Stop(true)
	n.p.Require().NoError(err, "Must stop")
	n.sub = nil
}

// Wipe deletes the node's chain data and re-initializes it from genesis, so the
// next Start begins with an empty chain. Stop/Start alone keeps the datadir.
func (n *OpReth) Wipe() {
	n.mu.Lock()
	defer n.mu.Unlock()
	n.p.Require().Nil(n.sub, "op-reth %s must be stopped before wiping", n.name)
	n.p.Logger().Info("Wiping op-reth", "name", n.name, "chain", n.chainID)
	n.initData()
}

// initData resets dataDirs and runs initCmds. Callers must hold n.mu or have exclusive access.
func (n *OpReth) initData() {
	require := n.p.Require()
	for _, dir := range n.dataDirs {
		require.NoError(os.RemoveAll(dir), "must remove %s", dir)
		require.NoError(os.MkdirAll(dir, 0o755), "must create %s", dir)
	}
	for _, args := range n.initCmds {
		out, err := exec.CommandContext(n.p.Ctx(), n.execPath, args...).CombinedOutput()
		require.NoError(err, "must run op-reth %s: %s", strings.Join(args, " "), string(out))
	}
}

// Callers must hold n.mu.
func (n *OpReth) clearProxyUpstreams() {
	if n.userProxy != nil {
		n.userProxy.ClearUpstream()
	}
	if n.authProxy != nil {
		n.authProxy.ClearUpstream()
	}
	if n.rollupProxy != nil {
		n.rollupProxy.ClearUpstream()
	}
}

func (n *OpReth) StartControlled(ctx context.Context) error {
	return runControlStart(ctx, n.Running, n.Start)
}

func (n *OpReth) StopControlled(ctx context.Context) error {
	n.mu.Lock()
	defer n.mu.Unlock()
	if n.sub == nil {
		return nil
	}
	n.clearProxyUpstreams()
	if err := n.sub.StopControlled(ctx, controlledInterruptWait, controlledKillWait); err != nil {
		return err
	}
	n.sub = nil
	return nil
}

func (n *OpReth) Running() bool {
	n.mu.Lock()
	defer n.mu.Unlock()
	return n.sub != nil
}

func (n *OpReth) UserRPC() string {
	return n.userRPC
}

func (n *OpReth) EngineRPC() string {
	return n.authRPC
}

func (n *OpReth) JWTPath() string {
	return n.jwtPath
}

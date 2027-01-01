package conductor

import (
	"context"
	"errors"
	"fmt"
	"math/rand"
	"net/http"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/ethereum/go-ethereum/rpc"
	"github.com/hashicorp/raft"
	"github.com/prometheus/client_golang/prometheus"

	"github.com/ethereum-optimism/optimism/op-conductor/client"
	"github.com/ethereum-optimism/optimism/op-conductor/consensus"
	"github.com/ethereum-optimism/optimism/op-conductor/flags"
	"github.com/ethereum-optimism/optimism/op-conductor/health"
	"github.com/ethereum-optimism/optimism/op-conductor/metrics"
	conductorrpc "github.com/ethereum-optimism/optimism/op-conductor/rpc"
	"github.com/ethereum-optimism/optimism/op-conductor/rpc/ws"
	"github.com/ethereum-optimism/optimism/op-node/rollup/driver"
	"github.com/ethereum-optimism/optimism/op-service/cliapp"
	opclient "github.com/ethereum-optimism/optimism/op-service/client"
	"github.com/ethereum-optimism/optimism/op-service/dial"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/httputil"
	"github.com/ethereum-optimism/optimism/op-service/log"
	opmetrics "github.com/ethereum-optimism/optimism/op-service/metrics"
	"github.com/ethereum-optimism/optimism/op-service/retry"
	oprpc "github.com/ethereum-optimism/optimism/op-service/rpc"
	"github.com/ethereum-optimism/optimism/op-service/sources"
)

const transferTargetSelectionTimeout = time.Second

var (
	ErrResumeTimeout      = errors.New("timeout to resume conductor")
	ErrPauseTimeout       = errors.New("timeout to pause conductor")
	ErrUnsafeHeadMismatch = errors.New("unsafe head mismatch")
	ErrNoUnsafeHead       = errors.New("no unsafe head")
	errNoTransferTargets  = errors.New("no eligible transfer targets")
)

// New creates a new OpConductor instance.
func New(ctx context.Context, cfg *Config, log log.Logger, version string, opts ...Option) (*OpConductor, error) {
	return NewOpConductor(ctx, cfg, log, metrics.NewMetrics(), version, nil, nil, nil, opts...)
}

// NewOpConductor creates a new OpConductor instance.
func NewOpConductor(
	ctx context.Context,
	cfg *Config,
	log log.Logger,
	m metrics.Metricer,
	version string,
	ctrl client.SequencerControl,
	cons consensus.Consensus,
	hmon health.HealthMonitor,
	opts ...Option,
) (*OpConductor, error) {
	oc := &OpConductor{
		log:          log,
		version:      version,
		cfg:          cfg,
		metrics:      m,
		pauseCh:      make(chan struct{}),
		pauseDoneCh:  make(chan struct{}),
		resumeCh:     make(chan struct{}),
		resumeDoneCh: make(chan struct{}),
		actionCh:     make(chan struct{}, 1),
		cons:         cons,
		retryBackoff: func() time.Duration { return time.Duration(rand.Intn(2000)) * time.Millisecond },
	}
	oc.loopActionFn = oc.loopAction

	for _, opt := range opts {
		opt(oc)
	}
	controlFromOption := oc.ctrl != nil
	if oc.ctrl == nil {
		oc.ctrl = ctrl
	}
	if oc.hmon == nil {
		oc.hmon = hmon
	}
	if err := cfg.check(oc.ctrl != nil && oc.hmon != nil); err != nil {
		return nil, fmt.Errorf("invalid config: %w", err)
	}
	// Fall back to the strategy implied by configuration if none was injected.
	// Leaving it nil means deferring to the consensus layer's own selection.
	if oc.transferStrategy == nil && cfg.RoundRobinLeaderTransfer {
		oc.transferStrategy = RoundRobinTransferStrategy{}
	}

	// Initialize the control loop state.
	oc.leader.Store(false)         // upon start, it should not be the leader unless specified otherwise by raft bootstrap, in that case, it'll receive a leadership update from consensus.
	oc.leaderOverride.Store(false) // default to no override.
	oc.healthy.Store(true)         // default to healthy unless reported otherwise by health monitor.
	oc.seqActive.Store(false)      // explicitly set to false by default, the real value will be reported after sequencer control initialization.
	oc.paused.Store(cfg.Paused)
	oc.stopped.Store(false)

	// do not rely on the default context, use a dedicated context for shutdown.
	oc.shutdownCtx, oc.shutdownCancel = context.WithCancel(context.Background())

	err := oc.init(ctx, controlFromOption)
	if err != nil {
		log.Error("failed to initialize OpConductor", "err", err)
		// ensure we always close the resources if we fail to initialize the conductor.
		closeErr := oc.Stop(ctx)
		if closeErr != nil {
			err = errors.Join(err, closeErr)
		}
		return nil, err
	}

	return oc, nil
}

func (c *OpConductor) init(ctx context.Context, controlFromOption bool) error {
	c.log.Info("initializing OpConductor", "version", c.version)
	if c.ctrl != nil && (controlFromOption || c.leadershipPolicy != nil) {
		if err := c.updateSequencerActiveStatus(ctx); err != nil {
			return fmt.Errorf("failed to get initial sequencer status: %w", err)
		}
	}
	if err := c.initSequencerControl(ctx); err != nil {
		return fmt.Errorf("failed to initialize sequencer control: %w", err)
	}
	if err := c.initConsensus(ctx); err != nil {
		return fmt.Errorf("failed to initialize consensus: %w", err)
	}
	c.leaderUpdateCh = c.cons.LeaderCh()
	if err := c.initHealthMonitor(ctx); err != nil {
		return fmt.Errorf("failed to initialize health monitor: %w", err)
	}
	c.healthUpdateCh = c.hmon.Subscribe()
	if err := c.initRPCServer(ctx); err != nil {
		return fmt.Errorf("failed to initialize rpc server: %w", err)
	}
	if err := c.initFlashblocksHandler(ctx); err != nil {
		return fmt.Errorf("failed to initialize flashblocks handler: %w", err)
	}
	return c.registerMetricsCollectors()
}

func (c *OpConductor) registerMetricsCollectors() error {
	if len(c.extraCollectors) == 0 {
		return nil
	}
	m, ok := c.metrics.(opmetrics.RegistryMetricer)
	if !ok {
		return fmt.Errorf("metricer %T does not expose a registry for additional collectors", c.metrics)
	}
	registry := m.Registry()
	for i, collector := range c.extraCollectors {
		if err := registry.Register(collector); err != nil {
			for _, registered := range c.extraCollectors[:i] {
				registry.Unregister(registered)
			}
			return fmt.Errorf("failed to register metrics collector: %w", err)
		}
	}
	return nil
}

func (c *OpConductor) initSequencerControl(ctx context.Context) error {
	if c.ctrl != nil {
		return nil
	}

	ec, err := opclient.NewRPC(ctx, c.log, c.cfg.ExecutionRPC)
	if err != nil {
		return fmt.Errorf("failed to create execution rpc client: %w", err)
	}
	c.closers = append(c.closers, ec.Close)
	execCfg := sources.DefaultEthClientConfig(flags.DefaultExecutionHeaderCacheSize)
	execCfg.TrustRPC = true
	if c.cfg.ExecutionHeaderCacheSize != 0 {
		execCfg.HeadersCacheSize = c.cfg.ExecutionHeaderCacheSize
	}
	// TODO: Add metrics tracer here. tracked by https://github.com/ethereum-optimism/protocol-quest/issues/45
	exec, err := sources.NewEthClient(ec, c.log, nil, execCfg)
	if err != nil {
		return fmt.Errorf("failed to create execution client: %w", err)
	}

	nc, err := opclient.NewRPC(ctx, c.log, c.cfg.NodeRPC)
	if err != nil {
		return fmt.Errorf("failed to create node rpc client: %w", err)
	}
	c.closers = append(c.closers, nc.Close)
	node := sources.NewRollupClient(nc)
	c.ctrl = client.NewSequencerControl(exec, node)

	enabled, err := retry.Do(ctx, 60, retry.Fixed(5*time.Second), func() (bool, error) {
		enabled, err := c.ctrl.ConductorEnabled(ctx)
		if rpcErr, ok := err.(rpc.Error); ok {
			errCode := rpcErr.ErrorCode()
			errText := strings.ToLower(err.Error())
			if errCode == -32601 || strings.Contains(errText, "method not found") { // method not found error
				c.log.Warn("Warning: conductorEnabled method not found, please upgrade your op-node to the latest version, continuing...")
				return true, nil
			}
		}
		return enabled, err
	})
	if err != nil {
		return fmt.Errorf("failed to connect to sequencer: %w", err)
	}
	if !enabled {
		return errors.New("conductor is not enabled on sequencer, exiting...")
	}

	return c.updateSequencerActiveStatus(c.shutdownCtx)
}

func (c *OpConductor) initConsensus(ctx context.Context) error {
	if c.cons != nil {
		return nil
	}

	raftConsensusConfig := &consensus.RaftConsensusConfig{
		ServerID: c.cfg.RaftServerID,
		// AdvertisedAddr may be empty: the server will then default to what it binds to.
		AdvertisedAddr:     raft.ServerAddress(c.cfg.ConsensusAdvertisedAddr),
		ListenAddr:         c.cfg.ConsensusAddr,
		ListenPort:         c.cfg.ConsensusPort,
		StorageDir:         c.cfg.RaftStorageDir,
		Bootstrap:          c.cfg.RaftBootstrap,
		SnapshotInterval:   c.cfg.RaftSnapshotInterval,
		SnapshotThreshold:  c.cfg.RaftSnapshotThreshold,
		TrailingLogs:       c.cfg.RaftTrailingLogs,
		HeartbeatTimeout:   c.cfg.RaftHeartbeatTimeout,
		ElectionTimeout:    c.cfg.RaftElectionTimeout,
		LeaderLeaseTimeout: c.cfg.RaftLeaderLeaseTimeout,
	}
	cons, err := consensus.NewRaftConsensus(c.log, raftConsensusConfig)
	if err != nil {
		if !errors.Is(err, raft.ErrCantBootstrap) {
			return fmt.Errorf("failed to create raft consensus: %w", err)
		}
	} else if c.cfg.RaftBootstrap {
		c.log.Warn("Raft cluster bootstrapped, pausing conductor.")
		c.paused.Store(true)
	}
	c.cons = cons
	return nil
}

func (c *OpConductor) initHealthMonitor(ctx context.Context) error {
	if c.hmon != nil {
		return nil
	}

	nc, err := opclient.NewRPC(ctx, c.log, c.cfg.NodeRPC)
	if err != nil {
		return fmt.Errorf("failed to create node rpc client: %w", err)
	}
	c.closers = append(c.closers, nc.Close)
	node := sources.NewRollupClient(nc)

	// Create rollup-boost health checker (either standard or next, mutually exclusive)
	var rollupBoostHealthChecker client.RollupBoostHealthChecker
	if c.cfg.RollupBoostEnabled {
		rollupBoostHealthChecker = client.NewRollupBoostClient(c.cfg.ExecutionRPC, &http.Client{
			Timeout: c.cfg.RollupBoostHealthcheckTimeout,
		})
	} else if c.cfg.RollupBoostNextEnabled {
		rollupBoostHealthChecker = client.NewRollupBoostNextClient(c.cfg.RollupBoostNextHealthcheckURL, &http.Client{
			Timeout: c.cfg.RollupBoostHealthcheckTimeout,
		})
	}

	var elP2p client.ElP2PClient
	if c.cfg.HealthCheck.ExecutionP2pEnabled {
		execClient, err := dial.DialEthClientWithTimeout(ctx, 1*time.Minute, c.log, c.cfg.HealthCheck.ExecutionP2pRPCUrl)
		if err != nil {
			return fmt.Errorf("failed to create execution rpc client out of the el p2p rpc url %s: %w", c.cfg.HealthCheck.ExecutionP2pRPCUrl, err)
		}
		c.closers = append(c.closers, execClient.Close)
		switch c.cfg.HealthCheck.ExecutionP2pCheckApi {
		case "net":
			elP2p = client.NewElP2PClientNet(execClient)
		case "admin":
			elP2p = client.NewElP2PClientAdmin(execClient)
		default:
			return errors.New("invalid el p2p check api")
		}
	} else {
		elP2p = nil
	}

	p2p := sources.NewP2PClient(nc)

	c.hmon = health.NewSequencerHealthMonitor(
		c.log,
		c.metrics,
		c.cfg.HealthCheck.Interval,
		c.cfg.HealthCheck.UnsafeInterval,
		c.cfg.HealthCheck.SafeInterval,
		c.cfg.HealthCheck.MinPeerCount,
		c.cfg.HealthCheck.SafeEnabled,
		node,
		p2p,
		rollupBoostHealthChecker,
		elP2p,
		c.cfg.HealthCheck.ExecutionP2pMinPeerCount,
		c.cfg.HealthCheck.RollupBoostPartialHealthinessToleranceLimit,
		c.cfg.HealthCheck.RollupBoostPartialHealthinessToleranceIntervalSeconds,
	)
	return nil
}

func (oc *OpConductor) initRPCServer(ctx context.Context) error {
	// Configure HTTP body limit (default: 5MB, validated in config.Check())
	httpBodyLimit := oc.cfg.HTTPBodyLimitMB * 1024 * 1024
	oc.log.Info("Initializing Conductor RPC server",
		"listen_addr", oc.cfg.RPC.ListenAddr,
		"listen_port", oc.cfg.RPC.ListenPort,
		"http_body_limit_mb", oc.cfg.HTTPBodyLimitMB)

	opts := []oprpc.Option{
		oprpc.WithLogger(oc.log),
		oprpc.WithHTTPBodyLimit(httpBodyLimit),
	}
	for _, middleware := range oc.rpcMiddleware {
		opts = append(opts, oprpc.WithMiddleware(middleware))
	}
	server := oprpc.NewServer(oc.cfg.RPC.ListenAddr, oc.cfg.RPC.ListenPort, oc.version, opts...)
	api := conductorrpc.NewAPIBackend(oc.log, oc)
	server.AddAPI(rpc.API{
		Namespace: conductorrpc.RPCNamespace,
		Version:   oc.version,
		Service:   api,
	})

	if oc.cfg.RPCEnableProxy {
		execClient, err := dial.DialEthClientWithTimeout(ctx, 1*time.Minute, oc.log, oc.cfg.ExecutionRPC)
		if err != nil {
			return fmt.Errorf("failed to create execution rpc client: %w", err)
		}
		oc.closers = append(oc.closers, execClient.Close)
		executionProxy := conductorrpc.NewExecutionProxyBackend(oc.log, oc, execClient)
		server.AddAPI(rpc.API{
			Namespace: conductorrpc.ExecutionRPCNamespace,
			Service:   executionProxy,
		})
		execMinerProxy := conductorrpc.NewExecutionMinerProxyBackend(oc.log, oc, execClient)
		server.AddAPI(rpc.API{
			Namespace: conductorrpc.ExecutionMinerRPCNamespace,
			Service:   execMinerProxy,
		})

		nodeClient, err := dial.DialRollupClientWithTimeout(ctx, oc.log, oc.cfg.NodeRPC)
		if err != nil {
			return fmt.Errorf("failed to create node rpc client: %w", err)
		}
		oc.closers = append(oc.closers, nodeClient.Close)
		nodeProxy := conductorrpc.NewNodeProxyBackend(oc.log, oc, nodeClient)
		server.AddAPI(rpc.API{
			Namespace: conductorrpc.NodeRPCNamespace,
			Service:   nodeProxy,
		})

		nodeAdminProxy := conductorrpc.NewNodeAdminProxyBackend(oc.log, oc, nodeClient)
		server.AddAPI(rpc.API{
			Namespace: conductorrpc.NodeAdminRPCNamespace,
			Service:   nodeAdminProxy,
		})
	}

	for _, api := range oc.extraAPIs {
		server.AddAPI(api)
	}

	oc.rpcServer = server
	return nil
}

// initFlashblocksHandler initializes the flashblocks handler
func (c *OpConductor) initFlashblocksHandler(ctx context.Context) error {
	if c.cfg.RollupBoostWsURL == "" {
		c.log.Info("flashblocks handler disabled, no rollup boost URL configured")
		return nil
	}

	// Initialize the flashblocks handler
	handler, err := ws.NewHandler(ws.Config{
		RollupBoostWsURL:    c.cfg.RollupBoostWsURL,
		WebsocketServerPort: c.cfg.WebsocketServerPort,
	}, c.log, func(ctx context.Context) bool {
		return c.Leader(ctx)
	}, c.metrics)

	if err != nil {
		return fmt.Errorf("failed to create flashblocks handler: %w", err)
	}

	c.flashblocksHandler = handler

	return nil
}

// OpConductor represents a full conductor instance and its resources, it does:
//  1. performs health checks on sequencer
//  2. participate in consensus protocol for leader election
//  3. and control sequencer state based on leader, sequencer health and sequencer active status.
//
// OpConductor has three states:
//  1. running: it is running normally, which executes control loop and participates in leader election.
//  2. paused: control loop (sequencer start/stop) is paused, but it still participates in leader election, and receives health updates.
//  3. stopped: it is stopped, which means it is not participating in leader election and control loop. OpConductor cannot be started again from stopped mode.
type OpConductor struct {
	log     log.Logger
	version string
	cfg     *Config
	metrics metrics.Metricer

	ctrl client.SequencerControl
	cons consensus.Consensus
	hmon health.HealthMonitor

	leader            atomic.Bool
	leaderOverride    atomic.Bool
	seqActive         atomic.Bool
	healthy           atomic.Bool
	hcerr             error // error from health check
	prevState         *state
	noTransferTargets bool // Owned by the control loop.

	healthCheckObserved atomic.Bool

	healthUpdateCh <-chan error
	leaderUpdateCh <-chan bool
	loopActionFn   func() // loopActionFn defines the logic to be executed inside control loop.

	transferStrategy TransferStrategy
	leadershipPolicy LeadershipPolicy
	leaderEpoch      uint64 // Leadership gains observed through a custom consensus implementation.
	policyTicker     *time.Ticker
	extraAPIs        []rpc.API
	rpcMiddleware    []func(http.Handler) http.Handler
	extraCollectors  []prometheus.Collector

	wg             sync.WaitGroup
	pauseCh        chan struct{}
	pauseDoneCh    chan struct{}
	resumeCh       chan struct{}
	resumeDoneCh   chan struct{}
	actionCh       chan struct{}
	paused         atomic.Bool
	stopped        atomic.Bool
	shutdownCtx    context.Context
	shutdownCancel context.CancelFunc

	rpcServer     *oprpc.Server
	metricsServer *httputil.HTTPServer
	closers       []func()

	retryBackoff func() time.Duration

	flashblocksHandler ws.FlashblockHandler
}

type state struct {
	leader, healthy, active bool
}

// NewState creates a new state instance.
func NewState(leader, healthy, active bool) *state {
	return &state{
		leader:  leader,
		healthy: healthy,
		active:  active,
	}
}

func (s *state) Equal(other *state) bool {
	return s.leader == other.leader && s.healthy == other.healthy && s.active == other.active
}

func (s *state) String() string {
	return fmt.Sprintf("leader: %t, healthy: %t, active: %t", s.leader, s.healthy, s.active)
}

var _ cliapp.Lifecycle = (*OpConductor)(nil)

// Start implements cliapp.Lifecycle.
func (oc *OpConductor) Start(ctx context.Context) error {
	oc.log.Info("starting OpConductor")

	if err := oc.hmon.Start(ctx); err != nil {
		return fmt.Errorf("failed to start health monitor: %w", err)
	}

	oc.log.Info("starting JSON-RPC server")
	if err := oc.rpcServer.Start(); err != nil {
		return fmt.Errorf("failed to start JSON-RPC server: %w", err)
	}

	// Start the flashblocks handler if it was initialized
	if oc.flashblocksHandler != nil {
		oc.log.Info("starting flashblocks handler")
		if err := oc.flashblocksHandler.Start(ctx); err != nil {
			return fmt.Errorf("failed to start flashblocks handler: %w", err)
		}
	}

	if oc.cfg.MetricsConfig.Enabled {
		oc.log.Info("starting metrics server")
		m, ok := oc.metrics.(opmetrics.RegistryMetricer)
		if !ok {
			return fmt.Errorf("metrics were enabled, but metricer %T does not expose registry for metrics-server", oc.metrics)
		}
		metricsServer, err := opmetrics.StartServer(m.Registry(), oc.cfg.MetricsConfig.ListenAddr, oc.cfg.MetricsConfig.ListenPort)
		if err != nil {
			return fmt.Errorf("failed to start metrics server: %w", err)
		}
		oc.metricsServer = metricsServer
	}

	oc.prevState = NewState(oc.leader.Load(), oc.healthy.Load(), oc.seqActive.Load())
	oc.wg.Add(1)
	go oc.loop()

	oc.metrics.RecordInfo(oc.version)
	oc.metrics.RecordUp()

	oc.log.Info("OpConductor started")
	// queue an action in case sequencer is not in the desired state.
	oc.queueAction()

	return nil
}

// Stop implements cliapp.Lifecycle.
func (oc *OpConductor) Stop(ctx context.Context) error {
	if oc.Stopped() {
		oc.log.Info("OpConductor already stopped")
		return nil
	}

	oc.log.Info("stopping OpConductor")
	var result error

	// close control loop
	oc.shutdownCancel()
	oc.wg.Wait()

	// Close flashblocks handler
	if oc.flashblocksHandler != nil {
		oc.log.Info("stopping flashblocks handler")
		oc.flashblocksHandler.Stop()
	}

	if oc.rpcServer != nil {
		if err := oc.rpcServer.Stop(); err != nil {
			result = errors.Join(result, fmt.Errorf("failed to stop rpc server: %w", err))
		}
	}

	// stop health check
	if oc.hmon != nil {
		if err := oc.hmon.Stop(); err != nil {
			result = errors.Join(result, fmt.Errorf("failed to stop health monitor: %w", err))
		}
	}

	if oc.cons != nil {
		if err := oc.cons.Shutdown(); err != nil {
			result = errors.Join(result, fmt.Errorf("failed to shutdown consensus: %w", err))
		}
	}

	if oc.metricsServer != nil {
		if err := oc.metricsServer.Shutdown(ctx); err != nil {
			result = errors.Join(result, fmt.Errorf("failed to stop metrics server: %w", err))
		}
	}

	for _, closeFn := range oc.closers {
		closeFn()
	}
	oc.closers = nil

	if result != nil {
		oc.log.Error("failed to stop OpConductor", "err", result)
		return result
	}

	oc.stopped.Store(true)
	oc.log.Info("OpConductor stopped")
	return nil
}

// Stopped implements cliapp.Lifecycle.
func (oc *OpConductor) Stopped() bool {
	return oc.stopped.Load()
}

// Pause pauses the control loop of OpConductor, but still allows it to participate in leader election.
func (oc *OpConductor) Pause(ctx context.Context) error {
	select {
	case oc.pauseCh <- struct{}{}:
		<-oc.pauseDoneCh
		oc.log.Info("OpConductor has been paused")
		return nil
	case <-ctx.Done():
		return ErrPauseTimeout
	}
}

// Resume resumes the control loop of OpConductor.
func (oc *OpConductor) Resume(ctx context.Context) error {
	err := oc.updateSequencerActiveStatus(oc.shutdownCtx)
	if err != nil {
		return fmt.Errorf("cannot resume because failed to get sequencer active status: %w", err)
	}

	select {
	case oc.resumeCh <- struct{}{}:
		<-oc.resumeDoneCh
		oc.log.Info("OpConductor has been resumed")
		return nil
	case <-ctx.Done():
		return ErrResumeTimeout
	}
}

// Paused returns true if OpConductor is paused.
func (oc *OpConductor) Paused() bool {
	return oc.paused.Load()
}

// ConsensusEndpoint returns the raft consensus server address to connect to.
func (oc *OpConductor) ConsensusEndpoint() string {
	return oc.cons.Addr()
}

// HTTPEndpoint returns the HTTP RPC endpoint
func (oc *OpConductor) HTTPEndpoint() string {
	if oc.rpcServer == nil {
		return ""
	}
	return fmt.Sprintf("http://%s", oc.rpcServer.Endpoint())
}

// MetricsEndpoint returns the bound HTTP metrics endpoint after Start.
// It returns an empty string if metrics are disabled.
func (oc *OpConductor) MetricsEndpoint() string {
	if oc.metricsServer == nil {
		return ""
	}
	return oc.metricsServer.HTTPEndpoint()
}

func (oc *OpConductor) OverrideLeader(override bool) {
	oc.leaderOverride.Store(override)
}

func (oc *OpConductor) LeaderOverridden() bool {
	return oc.leaderOverride.Load()
}

// Leader returns true if OpConductor is the leader.
func (oc *OpConductor) Leader(ctx context.Context) bool {
	return oc.LeaderOverridden() || oc.cons.Leader()
}

// LeaderWithID returns the current leader's server ID and address.
func (oc *OpConductor) LeaderWithID(ctx context.Context) *consensus.ServerInfo {
	if oc.LeaderOverridden() {
		return &consensus.ServerInfo{
			ID:       "N/A (Leader overridden)",
			Addr:     "N/A",
			Suffrage: 0,
		}
	}

	return oc.cons.LeaderWithID()
}

// AddServerAsVoter adds a server as a voter to the cluster.
func (oc *OpConductor) AddServerAsVoter(_ context.Context, id string, addr string, version uint64) error {
	return oc.cons.AddVoter(id, addr, version)
}

// AddServerAsNonvoter adds a server as a non-voter to the cluster. non-voter will not participate in leader election.
func (oc *OpConductor) AddServerAsNonvoter(_ context.Context, id string, addr string, version uint64) error {
	return oc.cons.AddNonVoter(id, addr, version)
}

// RemoveServer removes a server from the cluster.
func (oc *OpConductor) RemoveServer(_ context.Context, id string, version uint64) error {
	return oc.cons.RemoveServer(id, version)
}

// DemoteVoter demotes a voting member to a non-voting member.
// If the leader is demoted, it will cause a new leader election.
func (oc *OpConductor) DemoteVoter(_ context.Context, id string, version uint64) error {
	return oc.cons.DemoteVoter(id, version)
}

// TransferLeader transfers leadership to another server.
func (oc *OpConductor) TransferLeader(ctx context.Context) error {
	return oc.executeTransfer(ctx, false)
}

// TransferLeaderToServer transfers leadership to a specific server.
func (oc *OpConductor) TransferLeaderToServer(_ context.Context, id string, addr string) error {
	return oc.cons.TransferLeaderTo(id, addr)
}

// CommitUnsafePayload commits an unsafe payload (latest head) to the cluster FSM ensuring strong consistency by leveraging Raft consensus mechanisms.
func (oc *OpConductor) CommitUnsafePayload(_ context.Context, payload *eth.ExecutionPayloadEnvelope) error {
	return oc.cons.CommitUnsafePayload(payload)
}

// SequencerHealthy reports whether a health check has confirmed the sequencer is healthy.
func (oc *OpConductor) SequencerHealthy(_ context.Context) bool {
	return oc.healthCheckObserved.Load() && oc.healthy.Load()
}

// ClusterMembership returns current cluster's membership information.
func (oc *OpConductor) ClusterMembership(_ context.Context) (*consensus.ClusterMembership, error) {
	return oc.cons.ClusterMembership()
}

// LatestUnsafePayload returns the latest unsafe payload envelope from FSM in a strongly consistent fashion.
func (oc *OpConductor) LatestUnsafePayload(_ context.Context) (*eth.ExecutionPayloadEnvelope, error) {
	return oc.cons.LatestUnsafePayload()
}

func (oc *OpConductor) loop() {
	defer oc.wg.Done()
	defer oc.stopPolicyTicker()
	defer oc.setNoTransferTargets(false)

	for {
		startTime := time.Now()
		select {
		case <-oc.shutdownCtx.Done():
			return
		default:
			oc.loopActionFn()
		}
		oc.metrics.RecordLoopExecutionTime(time.Since(startTime).Seconds())
	}
}

func (oc *OpConductor) loopAction() {
	var reevaluate <-chan time.Time
	if oc.policyTicker != nil {
		reevaluate = oc.policyTicker.C
	}
	select {
	case healthErr, ok := <-oc.healthUpdateCh:
		if !ok {
			oc.healthUpdateCh = nil
			oc.log.Warn("health update channel closed", "last_healthy", oc.healthy.Load())
			return
		}
		oc.handleHealthUpdate(healthErr)
	case leader := <-oc.leaderUpdateCh:
		oc.handleLeaderUpdate(leader)
	case <-reevaluate:
		if oc.leader.Load() && !oc.Paused() {
			oc.queueAction()
		}
	case <-oc.pauseCh:
		oc.paused.Store(true)
		oc.setNoTransferTargets(false)
		oc.pauseDoneCh <- struct{}{}
	case <-oc.resumeCh:
		oc.paused.Store(false)
		oc.resumeDoneCh <- struct{}{}
		// queue an action to make sure sequencer is in the desired state after resume.
		oc.queueAction()
	case <-oc.shutdownCtx.Done():
		return
	case <-oc.actionCh:
		oc.action()
	}
}

func (oc *OpConductor) queueAction() {
	select {
	case oc.actionCh <- struct{}{}:
	default:
		// do nothing if there's an action queued already, this is fine because whenever an action is executed,
		// it is guaranteed to have the latest status and bring the sequencer to the desired state.
	}
}

// handleLeaderUpdate handles leadership update from consensus.
func (oc *OpConductor) handleLeaderUpdate(leader bool) {
	oc.log.Info("Leadership status changed", "server", oc.cons.ServerID(), "leader", leader)

	wasLeader := oc.leader.Swap(leader)
	if !leader {
		oc.setNoTransferTargets(false)
	}
	if oc.leadershipPolicy != nil {
		switch {
		case !leader:
			oc.stopPolicyTicker()
		case !wasLeader:
			oc.leaderEpoch++
			oc.stopPolicyTicker()
			if interval := oc.leadershipPolicy.ReevaluateInterval(); interval > 0 {
				oc.policyTicker = time.NewTicker(interval)
			}
		}
	}
	oc.queueAction()
}

func (oc *OpConductor) stopPolicyTicker() {
	if oc.policyTicker != nil {
		oc.policyTicker.Stop()
		oc.policyTicker = nil
	}
}

// handleHealthUpdate handles health update from health monitor.
func (oc *OpConductor) handleHealthUpdate(hcerr error) {
	oc.log.Debug("received health update", "server", oc.cons.ServerID(), "error", hcerr)
	if unsafe := oc.cons.LocalUnsafePayload(); unsafe != nil {
		oc.metrics.RecordRaftUnsafeHead(uint64(unsafe.ExecutionPayload.BlockNumber))
	}
	healthy := hcerr == nil
	if healthy {
		oc.setNoTransferTargets(false)
	} else {
		oc.log.Error("Sequencer is unhealthy", "server", oc.cons.ServerID(), "err", hcerr)
		// always queue an action if it's unhealthy, it could be an no-op in the handler.
		oc.queueAction()
	}

	if old := oc.healthy.Swap(healthy); old != healthy {
		oc.log.Info("Health state changed", "old", old, "new", healthy)
		// queue an action if health status changed.
		oc.queueAction()
	}

	oc.hcerr = hcerr
	oc.healthCheckObserved.Store(true)
}

// action tries to bring the sequencer to the desired state, a retry will be queued if any action failed.
func (oc *OpConductor) action() {
	if oc.Paused() {
		return
	}

	status := NewState(oc.leader.Load(), oc.healthy.Load(), oc.seqActive.Load())
	oc.log.Debug("entering action with status", "status", status)

	var handled, retryPolicy bool
	var err error
	if status.leader && oc.leadershipPolicy != nil {
		handled, retryPolicy, err = oc.applyLeadershipPolicy(status)
		if !handled && err != nil {
			oc.log.Warn("leadership policy could not select targets, continuing with the control loop", "err", err)
			retryPolicy, err = true, nil
		}
	}

	switch {
	case handled:
		// The leadership policy handled this action or needs a retry.
	case !status.leader && !status.healthy && !status.active:
		// if follower is not healthy and not sequencing, just log an error
		oc.log.Error("server (follower) is not healthy", "server", oc.cons.ServerID())
	case !status.leader && !status.healthy && status.active:
		// sequencer is not leader, not healthy, but it is sequencing, stop it
		err = oc.stopSequencer()
	case !status.leader && status.healthy && !status.active:
		// normal follower, do nothing
	case !status.leader && status.healthy && status.active:
		// stop sequencer, this happens when current server steps down as leader.
		err = oc.stopSequencer()
	case status.leader && !status.healthy && !status.active:
		// There are 2 scenarios we need to handle:
		// 1. current node is follower, active sequencer became unhealthy and started the leadership transfer process.
		//    however if leadership transfer took longer than the time for health monitor to treat the node as unhealthy,
		//    then basically the entire network is stalled and we need to start sequencing in this case.
		if !oc.prevState.leader && !oc.prevState.active && !errors.Is(oc.hcerr, health.ErrSequencerConnectionDown) {
			err = oc.startSequencer()
			if err != nil {
				oc.log.Error("failed to start sequencer, transferring leadership instead", "server", oc.cons.ServerID(), "err", err)
			} else {
				break
			}
		}

		// 2. for other cases, we should try to transfer leader to another node.
		//    for example, if follower became a leader and unhealthy at the same time (just unhealthy itself), then we should transfer leadership.
		err = oc.transferLeader()
	case status.leader && !status.healthy && status.active:
		// There are two scenarios we need to handle here:
		// 1. we're transitioned from case status.leader && !status.healthy && !status.active, see description above
		//    then we should continue to sequence blocks and try to bring ourselves back to healthy state (if possible)
		if oc.shouldWaitForHealthRecovery() {
			err = errors.New("waiting for sequencing to become healthy by itself")
			break
		}

		err = oc.stopAndTransfer()
	case status.leader && status.healthy && !status.active:
		// start sequencer
		err = oc.startSequencer()
	case status.leader && status.healthy && status.active:
		// normal leader, do nothing
	}

	oc.log.Debug("exiting action with status and error", "status", status, "err", err)
	if err == nil && !status.Equal(oc.prevState) {
		oc.log.Info("state changed", "prev_state", oc.prevState, "new_state", status)
		oc.prevState = status
		oc.metrics.RecordStateChange(status.leader, status.healthy, status.active)
	}

	if err != nil || retryPolicy {
		select {
		case <-oc.shutdownCtx.Done():
		case <-time.After(oc.retryBackoff()):
			if err != nil {
				oc.log.Error("failed to execute step, queueing another one to retry", "err", err, "status", status)
			}
			oc.queueAction()
		}
	}
}

// stopAndTransfer stops sequencing for a health-driven handoff after a
// configured strategy supplies candidates or enables Raft fallback. Default
// Raft chooses its target in the transfer call, after the stop.
func (oc *OpConductor) stopAndTransfer() error {
	if oc.transferStrategy == nil {
		stopErr := oc.stopSequencer()
		return errors.Join(stopErr, oc.transferLeader())
	}

	selection, err := oc.selectTransferTargets(oc.shutdownCtx)
	if err != nil {
		return err
	}
	if len(selection.Targets) == 0 && !selection.AllowRaftFallback {
		oc.reportNoTransferTargets("no leadership transfer targets selected, keeping sequencer active")
		return nil
	}
	oc.setNoTransferTargets(false)

	// Raft fences payload commits after leadership changes, even if stopping fails.
	stopErr := oc.stopSequencer()
	oc.log.Info("transferring leadership", "server", oc.cons.ServerID())
	transferErr := oc.recordTransferResult(oc.executeTransferTargets(selection, false))
	return errors.Join(stopErr, transferErr)
}

// transferLeader tries to transfer leadership to another server.
func (oc *OpConductor) transferLeader() error {
	oc.log.Info("transferring leadership", "server", oc.cons.ServerID())
	return oc.executeTransfer(oc.shutdownCtx, true)
}

func (oc *OpConductor) recordTransferResult(err error) error {
	if errors.Is(err, errNoTransferTargets) {
		oc.reportNoTransferTargets("no leadership transfer targets selected, skipping")
		return nil
	}
	oc.metrics.RecordLeaderTransfer(err == nil)
	if err == nil {
		oc.leader.Store(false)
		return nil // success
	}

	switch {
	case errors.Is(err, raft.ErrNotLeader):
		// This node is not the leader, do nothing.
		oc.log.Warn("cannot transfer leadership since current server is not the leader")
		return nil
	default:
		oc.log.Error("failed to transfer leadership", "err", err)
		return err
	}
}

func (oc *OpConductor) reportNoTransferTargets(message string) {
	if oc.noTransferTargets {
		oc.log.Debug(message)
		return
	}
	oc.setNoTransferTargets(true)
	oc.log.Warn(message)
}

func (oc *OpConductor) setNoTransferTargets(blocked bool) {
	if oc.noTransferTargets == blocked {
		return
	}
	oc.noTransferTargets = blocked
	oc.metrics.RecordNoTransferTargets(blocked)
}

func (oc *OpConductor) executeTransfer(ctx context.Context, healthDriven bool) error {
	var transferErr error
	if oc.transferStrategy == nil {
		transferErr = oc.cons.TransferLeader()
	} else {
		selection, err := oc.selectTransferTargets(ctx)
		if err != nil {
			return err
		}
		if healthDriven && (len(selection.Targets) > 0 || selection.AllowRaftFallback) {
			oc.setNoTransferTargets(false)
		}
		transferErr = oc.executeTransferTargets(selection, false)
	}

	if healthDriven {
		return oc.recordTransferResult(transferErr)
	}
	return transferErr
}

func (oc *OpConductor) executeTransferTargets(selection TransferTargets, policyHandoff bool) error {
	self := oc.cons.ServerID()
	var lastErr error
	for i, target := range selection.Targets {
		oc.log.Info("transferring leadership to target",
			"from", self,
			"to", target.ID,
			"targetAddr", target.Addr,
			"attempt", i+1,
			"totalTargets", len(selection.Targets),
		)

		err := oc.cons.TransferLeaderTo(target.ID, target.Addr)
		if err == nil {
			return nil
		}

		if policyHandoff && errors.Is(err, raft.ErrNotLeader) {
			return err
		}
		if errors.Is(err, raft.ErrLeadershipTransferInProgress) {
			if !policyHandoff {
				oc.log.Debug("leadership transfer already in progress, waiting for completion")
				return nil
			}
			return err
		}

		oc.log.Warn("failed to transfer leadership to target",
			"target", target.ID,
			"err", err,
			"attempt", i+1,
		)
		lastErr = err
	}

	if selection.AllowRaftFallback {
		oc.log.Info("no strategy target accepted, falling back to default leader transfer", "targetCount", len(selection.Targets))
		return oc.cons.TransferLeader()
	}
	if lastErr != nil {
		return fmt.Errorf("all strategy targets failed: %w", lastErr)
	}
	return errNoTransferTargets
}

func (oc *OpConductor) selectTransferTargets(ctx context.Context) (TransferTargets, error) {
	membership, err := oc.cons.ClusterMembership()
	if err != nil {
		return TransferTargets{}, fmt.Errorf("failed to get cluster membership: %w", err)
	}

	ctx, cancel := context.WithTimeout(ctx, transferTargetSelectionTimeout)
	defer cancel()
	selection, err := oc.transferStrategy.SelectTargets(ctx, oc.cons.ServerID(), membership)
	if err != nil {
		return TransferTargets{}, fmt.Errorf("failed to select leadership transfer targets: %w", err)
	}
	if err := ctx.Err(); err != nil {
		return TransferTargets{}, fmt.Errorf("leadership transfer target selection canceled: %w", err)
	}
	return selection, nil
}

func (oc *OpConductor) stopSequencer() error {
	oc.log.Info(
		"stopping sequencer",
		"server", oc.cons.ServerID(),
		"leader", oc.leader.Load(),
		"healthy", oc.healthy.Load(),
		"active", oc.seqActive.Load())

	// Quoting (@zhwrd): StopSequencer is called after conductor loses leadership. In the event that
	// the StopSequencer call fails, it actually has little real consequences because the sequencer
	// cant produce a block and gossip / commit it to the raft log (requires leadership). Once
	// conductor comes back up it will check its leader and sequencer state and attempt to stop the
	// sequencer again. So it is "okay" to fail to stop a sequencer, the state will eventually be
	// rectified and we won't have two active sequencers that are actually producing blocks.
	//
	// To that end we allow to cancel the StopSequencer call if we're shutting down.
	latestHead, err := oc.ctrl.StopSequencer(oc.shutdownCtx)
	if err == nil {
		// None of the consensus state should have changed here so don't log it again.
		oc.log.Info("stopped sequencer", "latestHead", latestHead)
	} else {
		if strings.Contains(err.Error(), driver.ErrSequencerAlreadyStopped.Error()) {
			oc.log.Warn("sequencer already stopped", "err", err)
		} else {
			return fmt.Errorf("failed to stop sequencer: %w", err)
		}
	}
	oc.metrics.RecordStopSequencer(err == nil)
	oc.seqActive.Store(false)
	return nil
}

func (oc *OpConductor) startSequencer() error {
	ctx := context.Background()

	// When starting sequencer, we need to make sure that the current node has the latest unsafe head from the consensus protocol
	// If not, then we wait for the unsafe head to catch up or gossip it to op-node manually from op-conductor.
	unsafeInCons, unsafeInNode, err := oc.compareUnsafeHead(ctx)
	// if there's a mismatch, try to post the unsafe head to op-node
	if errors.Is(err, ErrUnsafeHeadMismatch) && uint64(unsafeInCons.ExecutionPayload.BlockNumber)-unsafeInNode.NumberU64() == 1 {
		// tries to post the unsafe head to op-node when head is only 1 block behind (most likely due to gossip delay)
		oc.log.Debug(
			"posting unsafe head to op-node",
			"consensus_num", uint64(unsafeInCons.ExecutionPayload.BlockNumber),
			"consensus_hash", unsafeInCons.ExecutionPayload.BlockHash.Hex(),
			"node_num", unsafeInNode.NumberU64(),
			"node_hash", unsafeInNode.Hash().Hex(),
		)
		if err := oc.ctrl.PostUnsafePayload(ctx, unsafeInCons); err != nil {
			oc.log.Error("failed to post unsafe head payload envelope to op-node", "err", err)
			return err
		}
	} else if err != nil {
		return err
	}

	oc.log.Info("starting sequencer", "server", oc.cons.ServerID(), "leader", oc.leader.Load(), "healthy", oc.healthy.Load(), "active", oc.seqActive.Load())
	err = oc.ctrl.StartSequencer(ctx, unsafeInCons.ExecutionPayload.BlockHash)
	if err != nil {
		// cannot directly compare using Errors.Is because the error is returned from an JSON RPC server which lost its type.
		if !strings.Contains(err.Error(), driver.ErrSequencerAlreadyStarted.Error()) {
			return fmt.Errorf("failed to start sequencer: %w", err)
		} else {
			oc.log.Warn("sequencer already started.", "err", err)
		}
	}
	oc.metrics.RecordStartSequencer(err == nil)

	oc.seqActive.Store(true)
	return nil
}

func (oc *OpConductor) compareUnsafeHead(ctx context.Context) (*eth.ExecutionPayloadEnvelope, eth.BlockInfo, error) {
	unsafeInCons, err := oc.cons.LatestUnsafePayload()
	if err != nil {
		return nil, nil, fmt.Errorf("unable to retrieve unsafe head from consensus: %w", err)
	}
	if unsafeInCons == nil {
		return nil, nil, ErrNoUnsafeHead
	}

	unsafeInNode, err := oc.ctrl.LatestUnsafeBlock(ctx)
	if err != nil {
		return unsafeInCons, nil, fmt.Errorf("failed to get latest unsafe block from EL during compareUnsafeHead phase: %w", err)
	}

	oc.log.Debug("comparing unsafe head", "consensus", uint64(unsafeInCons.ExecutionPayload.BlockNumber), "node", unsafeInNode.NumberU64())
	if unsafeInCons.ExecutionPayload.BlockHash != unsafeInNode.Hash() {
		oc.log.Warn(
			"latest unsafe block in consensus is not the same as the one in op-node",
			"consensus_hash", unsafeInCons.ExecutionPayload.BlockHash,
			"consensus_num", uint64(unsafeInCons.ExecutionPayload.BlockNumber),
			"node_hash", unsafeInNode.Hash(),
			"node_num", unsafeInNode.NumberU64(),
		)

		return unsafeInCons, unsafeInNode, ErrUnsafeHeadMismatch
	}

	return unsafeInCons, unsafeInNode, nil
}

func (oc *OpConductor) updateSequencerActiveStatus(ctx context.Context) error {
	active, err := oc.ctrl.SequencerActive(ctx)
	if err != nil {
		return fmt.Errorf("failed to get sequencer active status: %w", err)
	}
	oc.log.Info("sequencer active status updated", "active", active)
	oc.seqActive.Store(active)
	return nil
}

// shouldWaitForHealthRecovery determines if the conductor should wait for the sequencer
// to recover health naturally instead of transferring leadership.
func (oc *OpConductor) shouldWaitForHealthRecovery() bool {
	// Only wait for recovery if we transitioned from [leader, unhealthy, inactive] state
	if !oc.prevState.leader || oc.prevState.healthy || oc.prevState.active {
		return false
	}

	// Don't wait if the error is a connection issue - transfer leadership instead
	if errors.Is(oc.hcerr, health.ErrSequencerConnectionDown) {
		return false
	}

	// Don't wait if rollup boost healthcheck is enabled and partially healthy - transfer leadership instead
	if (oc.cfg.RollupBoostEnabled || oc.cfg.RollupBoostNextEnabled) && errors.Is(oc.hcerr, health.ErrRollupBoostPartiallyHealthy) {
		return false
	}

	return true
}

package virtual_node

import (
	"context"
	"errors"
	"sync"
	"sync/atomic"
	"time"

	opnodecfg "github.com/ethereum-optimism/optimism/op-node/config"
	opmetrics "github.com/ethereum-optimism/optimism/op-node/metrics"
	rollupNode "github.com/ethereum-optimism/optimism/op-node/node"
	"github.com/ethereum-optimism/optimism/op-node/node/safedb"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	oplog "github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/google/uuid"
)

// VIRTUAL_NODE_CHAIN_ID_LABEL is the name of the label used to differentiate
// metrics registered by virtual nodes.
const VIRTUAL_NODE_CHAIN_ID_LABEL = "virtual_node_chain_id"

// defaultInnerNodeFactory is the default factory that creates a real op-node
func defaultInnerNodeFactory(ctx context.Context, cfg *opnodecfg.Config, log oplog.Logger, appVersion string, m *opmetrics.Metrics, initOverload *rollupNode.InitializationOverrides) (innerNode, error) {
	var overrides rollupNode.InitializationOverrides
	if initOverload != nil {
		overrides = *initOverload
	}
	return rollupNode.NewWithOverride(ctx, cfg, log, appVersion, m, nil, overrides)
}

var (
	ErrVirtualNodeConfigNil      = errors.New("virtual node config is nil")
	ErrVirtualNodeAlreadyRunning = errors.New("virtual node already running")
	ErrVirtualNodeNotRunning     = errors.New("virtual node not running")
	ErrVirtualNodeCantStart      = errors.New("virtual node cannot be started in this state")
)

type VirtualNode interface {
	Start(ctx context.Context) error
	Stop(ctx context.Context) error

	SafeHeadAtL1(ctx context.Context, l1BlockNum uint64) (eth.BlockID, eth.BlockID, error)
	// L1AtSafeHead returns the earliest L1 block at which the given L2 block became safe.
	L1AtSafeHead(ctx context.Context, target eth.BlockID) (eth.BlockID, error)
	// FirstSafeHeadEntry returns the lowest recorded (L1, L2 safe head) pair from SafeDB.
	// Returns safedb.ErrNotFound when SafeDB has no entries yet.
	FirstSafeHeadEntry(ctx context.Context) (eth.BlockID, eth.BlockID, error)
	SyncStatus(ctx context.Context) (*eth.SyncStatus, error)
	State() VNState
}

type innerNode interface {
	Start(ctx context.Context) error
	Stop(ctx context.Context) error
	SafeDB() rollupNode.SafeDBReader
	SyncStatus() *eth.SyncStatus
}

type innerNodeFactory func(ctx context.Context, cfg *opnodecfg.Config, log oplog.Logger, appVersion string, m *opmetrics.Metrics, initOverload *rollupNode.InitializationOverrides) (innerNode, error)

type VNState int32

const (
	VNStateNotStarted VNState = iota
	VNStateRunning
	VNStateStopped
)

type simpleVirtualNode struct {
	log        oplog.Logger
	vnID       string
	appVersion string

	inner            innerNode                           // Inner node instance
	cfg              *opnodecfg.Config                   // op-node config for the virtual node
	initOverload     *rollupNode.InitializationOverrides // Shared resources which are overridden by the supernode
	innerNodeFactory innerNodeFactory                    // Factory function to create inner node (overloadable for testing)

	mu     sync.Mutex   // Coordinates Start/Stop transitions and protects cancel and done.
	state  atomic.Int32 // Current lifecycle state; stores VNState values.
	cancel context.CancelFunc
	done   chan struct{} // Non-nil once Start begins; closed after inner node Stop completes.
}

func generateVirtualNodeID() string {
	return uuid.New().String()[:4]
}

func NewVirtualNode(cfg *opnodecfg.Config, log oplog.Logger, initOverload *rollupNode.InitializationOverrides, appVersion string) *simpleVirtualNode {
	vnID := generateVirtualNodeID()
	l := log.New("chain_id", cfg.Rollup.L2ChainID.String(), "vn_id", vnID)
	vn := &simpleVirtualNode{
		vnID:             vnID,
		cfg:              cfg,
		log:              l,
		initOverload:     initOverload,
		appVersion:       appVersion,
		innerNodeFactory: defaultInnerNodeFactory,
	}
	vn.setState(VNStateNotStarted)
	return vn
}

func (v *simpleVirtualNode) Start(ctx context.Context) error {
	// Accquire lock while setting up inner node
	v.mu.Lock()
	if state := v.State(); state != VNStateNotStarted {
		v.mu.Unlock()
		v.log.Debug("virtual node not in a valid state to start", "state", state)
		return ErrVirtualNodeCantStart
	}
	if v.cfg == nil {
		v.mu.Unlock()
		return ErrVirtualNodeConfigNil
	}

	done := make(chan struct{})
	v.done = done
	defer close(done)

	runCtx, cancel := context.WithCancel(ctx)
	v.cancel = cancel

	// Capture inner node errors via cancel callback
	var cancelErr error
	v.cfg.Cancel = func(err error) {
		cancelErr = err
		cancel() // Cancel the run context when inner node fails
	}

	// Create and start the inner node
	additionalLabels := map[string]string{VIRTUAL_NODE_CHAIN_ID_LABEL: v.cfg.Rollup.L2ChainID.String()}
	m := opmetrics.NewMetrics("supernode", additionalLabels)
	n, err := v.innerNodeFactory(runCtx, v.cfg, v.log, v.appVersion, m, v.initOverload)
	if err != nil {
		cancel()
		v.setState(VNStateStopped)
		v.cancel = nil
		v.mu.Unlock()
		return err
	}
	v.inner = n
	v.setState(VNStateRunning)
	v.mu.Unlock()

	// Run inner node in goroutine
	// and await any signal to exit (Stop(), parent ctx, or inner error).
	// Coordinate n.Start with n.Stop so n.Start cannot begin after n.Stop
	// starts if runCtx is cancelled before the goroutine runs.
	// innerNode.Start must return promptly without blocking on Stop (matching OpNode.Start).
	var innerMu sync.Mutex
	innerStopping := false
	innerDone := make(chan struct{})
	var innerErr error = nil
	go func() {
		defer close(innerDone)
		innerMu.Lock()
		if innerStopping || runCtx.Err() != nil {
			innerMu.Unlock()
			return
		}
		innerErr = n.Start(runCtx)
		innerMu.Unlock()
	}()
	<-runCtx.Done()

	// Update state under lock, but do NOT hold the lock during inner.Stop().
	// inner.Stop() drains the op-node event system, which may call back into
	// this VirtualNode (e.g. SyncStatus via EngineController.FinalizedHead).
	// SyncStatus needs v.mu, so holding it here would deadlock.
	v.mu.Lock()
	v.setState(VNStateStopped)
	v.cancel = nil
	v.mu.Unlock()

	innerMu.Lock()
	innerStopping = true
	innerMu.Unlock()

	// Stop the inner node outside the lock. Use n which is the local reference
	// to the inner node created at the top of this function.
	stopCtx, stopCancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer stopCancel()
	if err := n.Stop(stopCtx); err != nil {
		v.log.Error("error stopping inner node", "err", err)
	}
	<-innerDone

	// Return inner error if that's what caused the cancellation, otherwise context error
	if cancelErr != nil {
		v.log.Warn("virtual node stopped due to inner cancel error", "err", cancelErr)
		return cancelErr
	}
	if innerErr != nil {
		v.log.Warn("virtual node stopped due to inner error", "err", innerErr)
		return innerErr
	}
	if ctx.Err() != nil {
		v.log.Warn("virtual node stopped due to context cancellation", "err", ctx.Err())
		return ctx.Err()
	}
	v.log.Info("virtual node stopped")
	return nil
}

func (v *simpleVirtualNode) Stop(ctx context.Context) error {
	v.mu.Lock()
	state := v.State()
	if state == VNStateNotStarted {
		// Transition to VNStateStopped so a later Start() cannot launch the inner
		// node after Stop() has returned.
		v.setState(VNStateStopped)
		v.mu.Unlock()
		return nil
	}
	if state == VNStateRunning {
		// Keep this setState before the cancel() below; do not reorder them.
		// The per-chain RPC route gate reads this state to decide readiness, and it
		// must observe VNStateStopped ("not ready") before the run context starts
		// unwinding. If the cancel ran first, a request could still be routed to a
		// chain handler that is already tearing down.
		v.setState(VNStateStopped)

		// Cancel the run context to trigger shutdown
		if v.cancel != nil {
			v.cancel()
		}
	}
	done := v.done
	v.mu.Unlock()

	// Wait outside v.mu for Start() to finish draining n.Stop(stopCtx) so
	// callers cannot proceed while op-node is still shutting down, and
	// callbacks into SyncStatus during shutdown cannot deadlock.
	if done == nil {
		return nil
	}
	select {
	case <-done:
		return nil
	default:
	}
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// State returns the current state of the virtual node (for testing and monitoring)
func (v *simpleVirtualNode) State() VNState {
	return VNState(v.state.Load())
}

func (v *simpleVirtualNode) setState(state VNState) {
	v.state.Store(int32(state))
}

// SafeHeadAtL1 returns the recorded mapping of L1 block -> L2 safe head at or before the given L1 block number.
func (v *simpleVirtualNode) SafeHeadAtL1(ctx context.Context, l1BlockNum uint64) (eth.BlockID, eth.BlockID, error) {
	v.mu.Lock()
	inner := v.inner
	v.mu.Unlock()
	if inner == nil {
		return eth.BlockID{}, eth.BlockID{}, ErrVirtualNodeNotRunning
	}
	db := inner.SafeDB()
	if db == nil {
		return eth.BlockID{}, eth.BlockID{}, ErrVirtualNodeNotRunning
	}
	return db.SafeHeadAtL1(ctx, l1BlockNum)
}

func (v *simpleVirtualNode) FirstSafeHeadEntry(ctx context.Context) (eth.BlockID, eth.BlockID, error) {
	v.mu.Lock()
	inner := v.inner
	v.mu.Unlock()
	if inner == nil {
		return eth.BlockID{}, eth.BlockID{}, ErrVirtualNodeNotRunning
	}
	db := inner.SafeDB()
	if db == nil {
		return eth.BlockID{}, eth.BlockID{}, ErrVirtualNodeNotRunning
	}
	return db.FirstEntry(ctx)
}

// Re-exported from safedb for callers that still reference these via virtual_node.
var (
	ErrL1AtSafeHeadNotFound    = safedb.ErrL1AtSafeHeadNotFound
	ErrL1AtSafeHeadUnavailable = safedb.ErrL1AtSafeHeadUnavailable
)

// L1AtSafeHead returns the earliest L1 block at which the provided L2 block
// became local-safe, delegating the lookup to SafeDB.
func (v *simpleVirtualNode) L1AtSafeHead(ctx context.Context, target eth.BlockID) (eth.BlockID, error) {
	v.mu.Lock()
	inner := v.inner
	v.mu.Unlock()
	if inner == nil {
		return eth.BlockID{}, ErrVirtualNodeNotRunning
	}
	db := inner.SafeDB()
	if db == nil {
		return eth.BlockID{}, ErrVirtualNodeNotRunning
	}

	// Genesis L2 is trivially safe at L1 block 0. Use 0 rather than
	// cfg.Genesis.L1 because contracts may pre-date cfg.Genesis.L1, allowing
	// dispute games anchored to earlier L1 heads.
	if target == v.cfg.Rollup.Genesis.L2 {
		return eth.BlockID{Number: 0}, nil
	}

	l1, _, err := db.L1AtSafeHead(ctx, target.Number)
	if err != nil {
		v.log.Debug("L1AtSafeHead: lookup failed",
			"target_l2_num", target.Number, "target_l2_hash", target.Hash, "err", err)
		return eth.BlockID{}, err
	}
	v.log.Debug("L1AtSafeHead: result",
		"target_l2_num", target.Number, "target_l2_hash", target.Hash, "l1", l1)
	return l1, nil
}

func (v *simpleVirtualNode) SyncStatus(ctx context.Context) (*eth.SyncStatus, error) {
	v.mu.Lock()
	inner := v.inner
	v.mu.Unlock()
	if inner == nil {
		return nil, ErrVirtualNodeNotRunning
	}
	st := inner.SyncStatus()
	cpy := *st
	return &cpy, nil
}

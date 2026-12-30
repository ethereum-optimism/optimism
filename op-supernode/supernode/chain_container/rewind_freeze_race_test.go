package chain_container

import (
	"context"
	"fmt"
	"runtime"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	opnodecfg "github.com/ethereum-optimism/optimism/op-node/config"
	rollupNode "github.com/ethereum-optimism/optimism/op-node/node"
	"github.com/ethereum-optimism/optimism/op-node/rollup"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	oplog "github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-supernode/supernode/chain_container/engine_controller"
	"github.com/ethereum-optimism/optimism/op-supernode/supernode/chain_container/virtual_node"
	"github.com/ethereum-optimism/optimism/op-supernode/supernode/resources"
	"github.com/ethereum/go-ethereum/common"
	"github.com/stretchr/testify/require"
)

// asyncDrainVN models simpleVirtualNode's lifecycle where Stop marks the node
// stopped and cancels runCtx while Start drains inner shutdown asynchronously.
type asyncDrainVN struct {
	id                int
	mu                sync.Mutex
	stopPreventsStart bool
	state             atomic.Int32
	stopOnce          sync.Once
	cancel            context.CancelFunc
	runCtx            context.Context
	started           chan struct{}
	startOnce         sync.Once
	stopCalled        atomic.Int32
	drainStarted      chan struct{}
	drainOnce         sync.Once
	drainRelease      chan struct{}
	exited            chan struct{}
	exitOnce          sync.Once
	onStart           func(v *asyncDrainVN, ctx context.Context) error
	onDrain           func(v *asyncDrainVN)
}

func (v *asyncDrainVN) String() string { return fmt.Sprintf("asyncDrainVN(%d)", v.id) }

func newAsyncDrainVN(id int, drainRelease chan struct{}) *asyncDrainVN {
	runCtx, cancel := context.WithCancel(context.Background())
	v := &asyncDrainVN{
		id:           id,
		cancel:       cancel,
		runCtx:       runCtx,
		started:      make(chan struct{}),
		drainStarted: make(chan struct{}),
		drainRelease: drainRelease,
		exited:       make(chan struct{}),
	}
	v.state.Store(int32(virtual_node.VNStateNotStarted))
	return v
}

func (v *asyncDrainVN) Start(ctx context.Context) error {
	defer v.exitOnce.Do(func() { close(v.exited) })
	v.mu.Lock()
	if virtual_node.VNState(v.state.Load()) != virtual_node.VNStateNotStarted {
		v.mu.Unlock()
		return virtual_node.ErrVirtualNodeCantStart
	}
	v.state.Store(int32(virtual_node.VNStateRunning))
	v.mu.Unlock()
	v.startOnce.Do(func() { close(v.started) })

	if v.onStart != nil {
		err := v.onStart(v, ctx)
		v.state.Store(int32(virtual_node.VNStateStopped))
		return err
	}

	select {
	case <-v.runCtx.Done():
	case <-ctx.Done():
	}

	v.state.Store(int32(virtual_node.VNStateStopped))
	v.drainOnce.Do(func() { close(v.drainStarted) })
	if v.onDrain != nil {
		v.onDrain(v)
	}
	<-v.drainRelease
	return nil
}

func (v *asyncDrainVN) Stop(ctx context.Context) error {
	v.stopCalled.Add(1)
	v.mu.Lock()
	state := virtual_node.VNState(v.state.Load())
	if state == virtual_node.VNStateNotStarted && v.stopPreventsStart {
		v.state.Store(int32(virtual_node.VNStateStopped))
		v.mu.Unlock()
		return nil
	}
	if state != virtual_node.VNStateRunning {
		v.mu.Unlock()
		return nil
	}
	v.state.Store(int32(virtual_node.VNStateStopped))
	v.mu.Unlock()
	v.stopOnce.Do(v.cancel)
	return nil
}

func (v *asyncDrainVN) SafeHeadAtL1(context.Context, uint64) (eth.BlockID, eth.BlockID, error) {
	return eth.BlockID{}, eth.BlockID{}, nil
}
func (v *asyncDrainVN) L1AtSafeHead(context.Context, eth.BlockID) (eth.BlockID, error) {
	return eth.BlockID{}, nil
}
func (v *asyncDrainVN) FirstSafeHeadEntry(context.Context) (eth.BlockID, eth.BlockID, error) {
	return eth.BlockID{}, eth.BlockID{}, nil
}
func (v *asyncDrainVN) SyncStatus(context.Context) (*eth.SyncStatus, error) {
	return &eth.SyncStatus{}, nil
}
func (v *asyncDrainVN) State() virtual_node.VNState {
	return virtual_node.VNState(v.state.Load())
}

func newFreezeTestContainer(dataDir string, eng engine_controller.EngineController, factory virtualNodeFactory) *simpleChainContainer {
	return &simpleChainContainer{
		chainID:            eth.ChainIDFromUInt64(420),
		vncfg:              createTestVNConfig(),
		cfg:                createTestCLIConfig(dataDir),
		engine:             eng,
		stopped:            make(chan struct{}, 1),
		log:                oplog.New(),
		initOverload:       &rollupNode.InitializationOverrides{},
		virtualNodeFactory: factory,
		metrics:            resources.NewSupernodeMetrics(),
	}
}

func TestChainContainer_PauseAndStopVNDoesNotReturnWhileVNDraining(t *testing.T) {
	t.Parallel()

	vn1Release := make(chan struct{})
	vn2DrainRelease := make(chan struct{})
	vn1 := newAsyncDrainVN(1, make(chan struct{}))
	close(vn1.drainRelease)
	vn1.onStart = func(v *asyncDrainVN, ctx context.Context) error {
		<-vn1Release
		return nil
	}
	vn2 := newAsyncDrainVN(2, vn2DrainRelease)
	var count atomic.Int32

	c := newFreezeTestContainer(t.TempDir(), newMockEngineController(), func(*opnodecfg.Config, oplog.Logger, *rollupNode.InitializationOverrides, string, rollup.SuperAuthority) virtual_node.VirtualNode {
		switch count.Add(1) {
		case 1:
			return vn1
		case 2:
			return vn2
		default:
			vn3 := newAsyncDrainVN(3, make(chan struct{}))
			close(vn3.drainRelease)
			vn3.onStart = func(v *asyncDrainVN, ctx context.Context) error {
				<-ctx.Done()
				return ctx.Err()
			}
			return vn3
		}
	})

	ctx, cancel := context.WithCancel(context.Background())
	startDone := make(chan struct{})
	go func() {
		_ = c.Start(ctx)
		close(startDone)
	}()
	defer func() {
		cancel()
		<-startDone
	}()

	<-vn1.started
	close(vn1Release)
	<-vn1.exited
	<-vn2.started

	freezeDone := make(chan error, 1)
	go func() { freezeDone <- c.PauseAndStopVN(context.Background()) }()

	select {
	case <-vn2.drainStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("replacement virtual node never entered drain phase")
	}

	var returnedEarly bool
	select {
	case err := <-freezeDone:
		require.NoError(t, err)
		returnedEarly = true
	case <-time.After(150 * time.Millisecond):
	}

	close(vn2DrainRelease)
	<-vn2.exited
	if !returnedEarly {
		require.NoError(t, <-freezeDone)
	}
	require.False(t, returnedEarly, "PauseAndStopVN returned while virtual node was still draining")
}

func TestChainContainer_RewindEngineWaitsForVNExitBeforeELRewind(t *testing.T) {
	t.Parallel()

	vn1Release := make(chan struct{})
	vn2DrainRelease := make(chan struct{})
	vn1 := newAsyncDrainVN(1, make(chan struct{}))
	close(vn1.drainRelease)
	vn1.onStart = func(v *asyncDrainVN, ctx context.Context) error {
		<-vn1Release
		return nil
	}
	vn2 := newAsyncDrainVN(2, vn2DrainRelease)
	var count atomic.Int32

	var elUnsafe, elSafe atomic.Int64
	elUnsafe.Store(10)
	elSafe.Store(9)

	var rewindBeforeVNExit atomic.Bool
	rewindCompleted := make(chan struct{})
	var rewindCompletedOnce sync.Once
	lateFCUDone := make(chan struct{})
	var lateFCUDoneOnce sync.Once

	eng := newMockEngineController()
	eng.rewindFunc = func(ctx context.Context, target *eth.ExecutionPayloadEnvelope) error {
		select {
		case <-vn2.exited:
		default:
			rewindBeforeVNExit.Store(true)
		}
		elUnsafe.Store(int64(target.ExecutionPayload.BlockNumber))
		elSafe.Store(int64(target.ExecutionPayload.BlockNumber))
		rewindCompletedOnce.Do(func() { close(rewindCompleted) })
		return nil
	}
	vn2.onDrain = func(v *asyncDrainVN) {
		select {
		case <-rewindCompleted:
			elUnsafe.Store(10)
			elSafe.Store(9)
			lateFCUDoneOnce.Do(func() { close(lateFCUDone) })
		case <-vn2DrainRelease:
		}
	}

	c := newFreezeTestContainer(t.TempDir(), eng, func(*opnodecfg.Config, oplog.Logger, *rollupNode.InitializationOverrides, string, rollup.SuperAuthority) virtual_node.VirtualNode {
		switch count.Add(1) {
		case 1:
			return vn1
		case 2:
			return vn2
		default:
			vn3 := newAsyncDrainVN(3, make(chan struct{}))
			close(vn3.drainRelease)
			vn3.onStart = func(v *asyncDrainVN, ctx context.Context) error {
				<-ctx.Done()
				return ctx.Err()
			}
			return vn3
		}
	})

	ctx, cancel := context.WithCancel(context.Background())
	startDone := make(chan struct{})
	go func() {
		_ = c.Start(ctx)
		close(startDone)
	}()
	defer func() {
		cancel()
		<-startDone
	}()

	<-vn1.started
	close(vn1Release)
	<-vn1.exited
	<-vn2.started

	target := &eth.ExecutionPayloadEnvelope{
		ExecutionPayload: &eth.ExecutionPayload{
			BlockNumber: eth.Uint64Quantity(8),
			Timestamp:   eth.Uint64Quantity(1000),
			BlockHash:   common.Hash{0x08},
			ParentHash:  common.Hash{0x07},
		},
	}

	rewindDone := make(chan error, 1)
	go func() {
		rctx, rcancel := context.WithTimeout(ctx, 5*time.Second)
		defer rcancel()
		rewindDone <- c.RewindEngine(rctx, target, eth.BlockRef{Number: 9, Hash: common.Hash{0x09}})
	}()

	select {
	case <-vn2.drainStarted:
	case <-time.After(2 * time.Second):
		t.Fatal("replacement virtual node never entered drain phase")
	}

	select {
	case <-lateFCUDone:
	case <-time.After(150 * time.Millisecond):
	}
	close(vn2DrainRelease)
	<-vn2.exited

	require.NoError(t, <-rewindDone)
	require.False(t, rewindBeforeVNExit.Load(), "RewindEngine entered engine.Rewind before virtual node exited")
	require.Equal(t, int64(8), elUnsafe.Load())
	require.Equal(t, int64(8), elSafe.Load())
}

func TestChainContainer_RewindEngineConcurrentRestartSnapshotRace(t *testing.T) {
	t.Parallel()

	target := &eth.ExecutionPayloadEnvelope{
		ExecutionPayload: &eth.ExecutionPayload{
			BlockNumber: eth.Uint64Quantity(8),
			Timestamp:   eth.Uint64Quantity(1000),
			BlockHash:   common.Hash{0x08},
			ParentHash:  common.Hash{0x07},
		},
	}

	dataDir := t.TempDir()
	metrics := resources.NewSupernodeMetrics()
	var reproduced atomic.Bool
	var workerWG sync.WaitGroup
	var startWG sync.WaitGroup

	const workers = 3
	const trialsPerWorker = 400
	for w := 0; w < workers; w++ {
		workerWG.Add(1)
		go func(w int) {
			defer workerWG.Done()
			for trial := 0; trial < trialsPerWorker && !reproduced.Load(); trial++ {
				var vnCounter atomic.Int32
				var lastStoppedID atomic.Int32
				vn1Release := make(chan struct{})
				vn2Ready := make(chan struct{})
				rewindReady := make(chan struct{})
				var c *simpleChainContainer

				vn1Base := newAsyncDrainVN(1, make(chan struct{}))
				close(vn1Base.drainRelease)
				vn1Base.onStart = func(v *asyncDrainVN, ctx context.Context) error {
					select {
					case <-vn1Release:
					case <-ctx.Done():
					}
					return nil
				}
				vn1 := &stopTrackingVN{asyncDrainVN: vn1Base, lastStoppedID: &lastStoppedID}

				eng := newMockEngineController()
				eng.rewindFunc = func(ctx context.Context, target *eth.ExecutionPayloadEnvelope) error {
					cur, ok := c.getVN().(*stopTrackingVN)
					stopped := int(lastStoppedID.Load())
					if ok && cur != nil && cur.id != stopped && cur.stopCalled.Load() == 0 {
						select {
						case <-cur.started:
							if cur.State() == virtual_node.VNStateRunning && cur.stopCalled.Load() == 0 {
								reproduced.Store(true)
							}
						case <-time.After(10 * time.Millisecond):
						}
					}
					return engine_controller.ErrRewindTargetMismatch
				}

				c = newFreezeTestContainer(dataDir, eng, func(*opnodecfg.Config, oplog.Logger, *rollupNode.InitializationOverrides, string, rollup.SuperAuthority) virtual_node.VirtualNode {
					id := int(vnCounter.Add(1))
					if id == 1 {
						return vn1
					}
					v := newAsyncDrainVN(id, make(chan struct{}))
					v.stopPreventsStart = true
					close(v.drainRelease)
					v.onStart = func(v *asyncDrainVN, ctx context.Context) error {
						select {
						case <-v.runCtx.Done():
						case <-ctx.Done():
						}
						return nil
					}
					if id == 2 {
						close(vn2Ready)
						<-rewindReady
						for k := 0; k < (w+trial)%4; k++ {
							runtime.Gosched()
						}
					}
					return &stopTrackingVN{asyncDrainVN: v, lastStoppedID: &lastStoppedID}
				})
				c.metrics = metrics

				ctx, cancel := context.WithCancel(context.Background())
				startWG.Add(1)
				go func() {
					defer startWG.Done()
					_ = c.Start(ctx)
				}()

				<-vn1.started
				rewindDone := make(chan struct{})
				go func() {
					defer close(rewindDone)
					<-vn2Ready
					close(rewindReady)
					_ = c.RewindEngine(ctx, target, eth.BlockRef{Number: 9, Hash: common.Hash{0x09}})
				}()

				close(vn1Release)
				<-rewindDone
				cancel()
			}
		}(w)
	}
	workerWG.Wait()
	startWG.Wait()
	require.False(t, reproduced.Load(), "RewindEngine stopped stale virtual node and ran engine.Rewind while replacement virtual node was running")
}

type stopTrackingVN struct {
	*asyncDrainVN
	lastStoppedID *atomic.Int32
}

func (s *stopTrackingVN) Stop(ctx context.Context) error {
	s.lastStoppedID.Store(int32(s.id))
	return s.asyncDrainVN.Stop(ctx)
}

package conductor

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/hashicorp/raft"
	"github.com/prometheus/client_golang/prometheus"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/stretchr/testify/suite"

	clientmocks "github.com/ethereum-optimism/optimism/op-conductor/client/mocks"
	"github.com/ethereum-optimism/optimism/op-conductor/consensus"
	consensusmocks "github.com/ethereum-optimism/optimism/op-conductor/consensus/mocks"
	"github.com/ethereum-optimism/optimism/op-conductor/health"
	healthmocks "github.com/ethereum-optimism/optimism/op-conductor/health/mocks"
	"github.com/ethereum-optimism/optimism/op-conductor/metrics"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
	"github.com/ethereum-optimism/optimism/op-service/testutils"
)

func mockConfig() Config {
	return Config{
		ConsensusAddr:  "127.0.0.1",
		ConsensusPort:  0,
		RaftServerID:   "SequencerA",
		RaftStorageDir: "/tmp/raft",
		RaftBootstrap:  false,
		NodeRPC:        "http://node:8545",
		ExecutionRPC:   "http://geth:8545",
		Paused:         false,
		HealthCheck: HealthCheckConfig{
			Interval:       1,
			UnsafeInterval: 3,
			SafeInterval:   5,
			MinPeerCount:   1,
		},
		RPCEnableProxy:  false,
		HTTPBodyLimitMB: 5,
	}
}

type OpConductorTestSuite struct {
	suite.Suite

	conductor      *OpConductor
	healthUpdateCh chan error
	leaderUpdateCh chan bool

	ctx     context.Context
	err     error
	log     log.Logger
	cfg     Config
	metrics metrics.Metricer
	version string
	ctrl    *clientmocks.SequencerControl
	cons    *consensusmocks.Consensus
	hmon    *healthmocks.HealthMonitor

	syncEnabled bool           // syncEnabled controls whether synchronization is enabled for test actions.
	next        chan struct{}  // next is used to signal when the next action in the test can proceed.
	wg          sync.WaitGroup // wg ensures that test actions are completed before moving on.
}

func (s *OpConductorTestSuite) SetupSuite() {
	s.ctx = context.Background()
	s.log = testlog.Logger(s.T(), log.LevelDebug)
	s.metrics = &metrics.NoopMetricsImpl{}
	s.cfg = mockConfig()
	s.version = "v0.0.1"
	s.next = make(chan struct{})
}

func (s *OpConductorTestSuite) SetupTest() {
	// initialize for every test so that method call count starts from 0
	s.ctrl = &clientmocks.SequencerControl{}
	s.cons = &consensusmocks.Consensus{}
	s.hmon = &healthmocks.HealthMonitor{}
	s.cons.EXPECT().ServerID().Return("SequencerA")
	s.cons.EXPECT().LocalUnsafePayload().Return(nil).Maybe()
	s.cons.EXPECT().LeaderCh().Return(nil)
	s.hmon.EXPECT().Subscribe().Return(nil)

	conductor, err := NewOpConductor(s.ctx, &s.cfg, s.log, s.metrics, s.version, s.ctrl, s.cons, s.hmon)
	s.NoError(err)
	conductor.retryBackoff = func() time.Duration { return 0 } // disable retry backoff for tests
	s.conductor = conductor

	s.healthUpdateCh = make(chan error, 1)
	s.hmon.EXPECT().Start(mock.Anything).Return(nil)
	s.conductor.healthUpdateCh = s.healthUpdateCh

	s.leaderUpdateCh = make(chan bool, 1)
	s.conductor.leaderUpdateCh = s.leaderUpdateCh

	s.err = errors.New("error")
	s.syncEnabled = false   // default to no sync, turn it on by calling s.enableSynchronization()
	s.wg = sync.WaitGroup{} // create new wg for every test in case last test didn't finish the action loop during shutdown.
}

func (s *OpConductorTestSuite) TearDownTest() {
	s.hmon.EXPECT().Stop().Return(nil)
	s.cons.EXPECT().Shutdown().Return(nil)

	if s.syncEnabled {
		s.wg.Add(1)
		s.next <- struct{}{}
	}
	s.NoError(s.conductor.Stop(s.ctx))
	s.True(s.conductor.Stopped())
}

func (s *OpConductorTestSuite) startConductor() {
	err := s.conductor.Start(s.ctx)
	s.NoError(err)
	s.False(s.conductor.Stopped())
}

// enableSynchronization wraps conductor actionFn with extra synchronization logic
// so that we could control the execution of actionFn and observe the internal state transition in between.
func (s *OpConductorTestSuite) enableSynchronization() {
	s.syncEnabled = true
	s.conductor.loopActionFn = func() {
		<-s.next
		s.conductor.loopAction()
		s.wg.Done()
	}
	s.startConductor()
	s.executeAction()
}

func (s *OpConductorTestSuite) disableSynchronization() {
	s.syncEnabled = false
	s.startConductor()
}

func (s *OpConductorTestSuite) execute(fn func()) {
	s.wg.Add(1)
	if fn != nil {
		fn()
	}
	s.next <- struct{}{}
	s.wg.Wait()
}

func updateStatusAndExecuteAction[T any](s *OpConductorTestSuite, ch chan T, status T) {
	fn := func() {
		ch <- status
	}
	s.execute(fn) // this executes status update
	s.executeAction()
}

func (s *OpConductorTestSuite) updateLeaderStatusAndExecuteAction(status bool) {
	updateStatusAndExecuteAction(s, s.leaderUpdateCh, status)
}

func (s *OpConductorTestSuite) updateHealthStatusAndExecuteAction(status error) {
	updateStatusAndExecuteAction(s, s.healthUpdateCh, status)
}

func (s *OpConductorTestSuite) executeAction() {
	s.execute(nil)
}

type testLeadershipPolicy struct {
	interval time.Duration
	targets  func(LeadershipState) TransferTargets
	err      error
}

func (p testLeadershipPolicy) ReevaluateInterval() time.Duration { return p.interval }

func (p testLeadershipPolicy) HandoffTargets(_ context.Context, state LeadershipState, _ *consensus.ClusterMembership) (TransferTargets, error) {
	if p.err != nil {
		return TransferTargets{}, p.err
	}
	return p.targets(state), nil
}

func TestLeadershipPolicyReadsInitialActivityWithPositionalControl(t *testing.T) {
	cfg := mockConfig()
	ctrl := clientmocks.NewSequencerControl(t)
	cons := consensusmocks.NewConsensus(t)
	hmon := healthmocks.NewHealthMonitor(t)
	ctrl.EXPECT().SequencerActive(mock.Anything).Return(true, nil).Once()
	cons.EXPECT().LeaderCh().Return(nil).Once()
	cons.EXPECT().Shutdown().Return(nil).Once()
	hmon.EXPECT().Subscribe().Return(nil).Once()
	hmon.EXPECT().Stop().Return(nil).Once()

	oc, err := NewOpConductor(t.Context(), &cfg, testlog.Logger(t, log.LevelDebug), &metrics.NoopMetricsImpl{},
		"test", ctrl, cons, hmon, WithLeadershipPolicy(testLeadershipPolicy{}))
	require.NoError(t, err)
	require.True(t, oc.seqActive.Load())
	require.NoError(t, oc.Stop(t.Context()))
}

type testConsensusWithLeadershipStatus struct {
	consensus.Consensus
	status consensus.LeadershipStatus
}

func (c testConsensusWithLeadershipStatus) LeadershipStatus() consensus.LeadershipStatus {
	return c.status
}

func (s *OpConductorTestSuite) TestLeadershipPolicyReceivesRaftTerm() {
	oc := s.conductor
	oc.prevState = NewState(false, true, true)
	oc.seqActive.Store(true)
	oc.cons = testConsensusWithLeadershipStatus{
		Consensus: s.cons,
		status:    consensus.LeadershipStatus{Leader: true, Epoch: 2, ViaTransfer: true, RaftTerm: 42},
	}
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil).Once()
	var states []LeadershipState
	oc.leadershipPolicy = testLeadershipPolicy{targets: func(state LeadershipState) TransferTargets {
		states = append(states, state)
		return TransferTargets{}
	}}

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.Equal([]LeadershipState{{Self: "SequencerA", Healthy: true, Active: true, LeaderEpoch: 2, ViaTransfer: true, RaftTerm: 42}}, states)
}

func (s *OpConductorTestSuite) TestLeadershipPolicyBeforeSequencing() {
	oc := s.conductor
	oc.prevState = NewState(false, true, false)

	target := consensus.ServerInfo{ID: "other", Addr: "127.0.0.1:9000"}
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil)
	s.cons.EXPECT().TransferLeaderTo(target.ID, target.Addr).Return(errors.New("transfer failed")).Once()
	var states []LeadershipState
	oc.leadershipPolicy = testLeadershipPolicy{targets: func(state LeadershipState) TransferTargets {
		states = append(states, state)
		if len(states) == 1 {
			return TransferTargets{Targets: []consensus.ServerInfo{target}}
		}
		return TransferTargets{}
	}}

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.cons.AssertNotCalled(s.T(), "LatestUnsafePayload")
	s.Equal([]LeadershipState{{Self: "SequencerA", Healthy: true, LeaderEpoch: 1}}, states)
	s.Nil(oc.policyTicker)

	// The retry re-evaluates the same epoch. Empty targets let sequencing proceed.
	s.cons.EXPECT().LatestUnsafePayload().Return(nil, nil).Once()
	oc.loopAction()
	s.Require().Len(states, 2)
	s.Equal(states[0], states[1])
	s.cons.AssertNumberOfCalls(s.T(), "LatestUnsafePayload", 1)
	s.Require().Len(oc.actionCh, 1)
	<-oc.actionCh // Clear the retry caused by the missing test payload.

	oc.handleLeaderUpdate(false)
	oc.loopAction()
	s.Require().Len(states, 2)
	oc.seqActive.Store(true)
	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.Require().Len(states, 3)
	s.Equal(uint64(2), states[2].LeaderEpoch)
	s.True(states[2].Active)
}

func (s *OpConductorTestSuite) TestLeadershipPolicyErrorAllowsUnhealthyLeaderFailover() {
	oc := s.conductor
	oc.prevState = NewState(true, true, true)
	oc.healthy.Store(false)
	oc.seqActive.Store(true)
	oc.leadershipPolicy = testLeadershipPolicy{err: context.DeadlineExceeded}
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil).Once()
	stop := s.ctrl.On("StopSequencer", mock.Anything).Return(common.Hash{}, nil).Once()
	transfer := s.cons.On("TransferLeader").Return(nil).Once()
	mock.InOrder(stop, transfer)

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.False(oc.seqActive.Load())
	s.False(oc.leader.Load())
	s.False(oc.prevState.healthy)
	s.ctrl.AssertExpectations(s.T())
	s.cons.AssertExpectations(s.T())
}

func (s *OpConductorTestSuite) TestLeadershipPolicyRetriesAfterMembershipLookupFails() {
	oc := s.conductor
	oc.prevState = NewState(false, true, true)
	oc.seqActive.Store(true)
	evaluations := 0
	oc.leadershipPolicy = testLeadershipPolicy{targets: func(LeadershipState) TransferTargets {
		evaluations++
		return TransferTargets{}
	}}
	s.cons.EXPECT().ClusterMembership().Return(nil, errors.New("membership unavailable")).Once()
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil).Once()

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.Zero(evaluations)
	s.True(oc.prevState.leader)
	s.Require().Len(oc.actionCh, 1)
	oc.loopAction()
	s.Equal(1, evaluations)
	s.Empty(oc.actionCh)
}

func (s *OpConductorTestSuite) TestLeadershipPolicyTicker() {
	oc := s.conductor
	oc.prevState = NewState(false, true, true)
	oc.seqActive.Store(true)
	evaluations := 0
	oc.leadershipPolicy = testLeadershipPolicy{interval: time.Millisecond, targets: func(LeadershipState) TransferTargets {
		evaluations++
		return TransferTargets{}
	}}
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil)
	defer oc.stopPolicyTicker()

	s.Nil(oc.policyTicker)
	oc.handleLeaderUpdate(true)
	// Consume the immediate action directly so the pending ticker cannot win the select.
	<-oc.actionCh
	oc.action()
	s.Equal(1, evaluations)
	s.Require().NotNil(oc.policyTicker)
	oc.loopAction() // The next tick queues an action.
	s.Require().Len(oc.actionCh, 1)
	<-oc.actionCh
	oc.action()
	s.Equal(2, evaluations)
	oc.handleLeaderUpdate(false)
	s.Nil(oc.policyTicker)
}

func (s *OpConductorTestSuite) TestLeadershipPolicyStopsUnhealthySequencerBeforeTransfer() {
	oc := s.conductor
	oc.prevState = NewState(true, true, true)
	oc.seqActive.Store(true)
	oc.healthy.Store(false)
	target := consensus.ServerInfo{ID: "other", Addr: "127.0.0.1:9000"}
	WithLeadershipPolicy(testLeadershipPolicy{targets: func(state LeadershipState) TransferTargets {
		s.True(state.Active)
		return TransferTargets{Targets: []consensus.ServerInfo{target}}
	}})(oc)
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil)
	stop := s.ctrl.On("StopSequencer", mock.Anything).Return(common.Hash{}, nil).Once()
	transfer := s.cons.On("TransferLeaderTo", target.ID, target.Addr).Return(nil).Once()
	mock.InOrder(stop, transfer)

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.False(oc.seqActive.Load())
	s.False(oc.leader.Load())
	s.ctrl.AssertExpectations(s.T())
	s.cons.AssertExpectations(s.T())
}

func (s *OpConductorTestSuite) TestLeadershipPolicyTransfersBeforeStoppingHealthySequencer() {
	oc := s.conductor
	oc.prevState = NewState(true, true, true)
	oc.seqActive.Store(true)
	target := consensus.ServerInfo{ID: "other", Addr: "127.0.0.1:9000"}
	WithLeadershipPolicy(testLeadershipPolicy{targets: func(LeadershipState) TransferTargets {
		return TransferTargets{Targets: []consensus.ServerInfo{target}}
	}})(oc)
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil)
	transfer := s.cons.On("TransferLeaderTo", target.ID, target.Addr).Return(nil).Once()
	stop := s.ctrl.On("StopSequencer", mock.Anything).Return(common.Hash{}, nil).Once()
	mock.InOrder(transfer, stop)

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.True(oc.seqActive.Load())
	s.ctrl.AssertNotCalled(s.T(), "StopSequencer", mock.Anything)

	oc.handleLeaderUpdate(false)
	oc.loopAction()
	s.False(oc.seqActive.Load())
	s.ctrl.AssertExpectations(s.T())
	s.cons.AssertExpectations(s.T())
}

func (s *OpConductorTestSuite) TestLeadershipPolicyKeepsHealthySequencerActiveAfterFailedTransfers() {
	oc := s.conductor
	oc.prevState = NewState(true, true, true)
	oc.seqActive.Store(true)
	targets := []consensus.ServerInfo{
		{ID: "first", Addr: "127.0.0.1:9000"},
		{ID: "second", Addr: "127.0.0.1:9001"},
	}
	WithLeadershipPolicy(testLeadershipPolicy{targets: func(LeadershipState) TransferTargets {
		return TransferTargets{Targets: targets, AllowRaftFallback: false}
	}})(oc)
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil).Twice()
	transferErr := errors.New("transfer failed")
	for _, target := range targets {
		s.cons.EXPECT().TransferLeaderTo(target.ID, target.Addr).Return(transferErr).Twice()
	}
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Maybe()

	oc.handleLeaderUpdate(true)
	for range 2 {
		s.Require().Len(oc.actionCh, 1)
		oc.loopAction()
		s.True(oc.leader.Load())
		s.True(oc.seqActive.Load())
	}
	s.ctrl.AssertNotCalled(s.T(), "StopSequencer", mock.Anything)
	s.cons.AssertNotCalled(s.T(), "TransferLeader")
	s.cons.AssertExpectations(s.T())
}

type transferRecordingMetrics struct {
	metrics.NoopMetricsImpl
	transfers []bool
}

func (m *transferRecordingMetrics) RecordLeaderTransfer(success bool) {
	m.transfers = append(m.transfers, success)
}

func (s *OpConductorTestSuite) TestLeadershipPolicyWaitsForUpdateAfterLosingLeadership() {
	oc := s.conductor
	oc.prevState = NewState(true, true, true)
	oc.seqActive.Store(true)
	metricer := &transferRecordingMetrics{}
	oc.metrics = metricer
	targets := []consensus.ServerInfo{
		{ID: "first", Addr: "127.0.0.1:9000"},
		{ID: "second", Addr: "127.0.0.1:9001"},
	}
	oc.leadershipPolicy = testLeadershipPolicy{targets: func(LeadershipState) TransferTargets {
		return TransferTargets{Targets: targets, AllowRaftFallback: true}
	}}
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil).Once()
	s.cons.EXPECT().TransferLeaderTo(targets[0].ID, targets[0].Addr).Return(raft.ErrNotLeader).Once()
	s.cons.EXPECT().TransferLeaderTo(targets[1].ID, targets[1].Addr).Return(raft.ErrNotLeader).Maybe()
	s.cons.EXPECT().TransferLeader().Return(raft.ErrNotLeader).Maybe()

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.Empty(oc.actionCh)
	s.Empty(metricer.transfers)
	s.cons.AssertNotCalled(s.T(), "TransferLeaderTo", targets[1].ID, targets[1].Addr)
	s.cons.AssertNotCalled(s.T(), "TransferLeader")
	s.cons.AssertExpectations(s.T())

	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Once()
	oc.handleLeaderUpdate(false)
	oc.loopAction()
	s.False(oc.seqActive.Load())
	s.ctrl.AssertExpectations(s.T())
}

func (s *OpConductorTestSuite) TestLeadershipPolicyRetriesWhenTransferAlreadyInProgress() {
	oc := s.conductor
	oc.prevState = NewState(true, true, true)
	oc.seqActive.Store(true)
	metricer := &transferRecordingMetrics{}
	oc.metrics = metricer
	target := consensus.ServerInfo{ID: "other", Addr: "127.0.0.1:9000"}
	oc.leadershipPolicy = testLeadershipPolicy{targets: func(LeadershipState) TransferTargets {
		return TransferTargets{Targets: []consensus.ServerInfo{target}}
	}}
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil).Twice()
	s.cons.EXPECT().TransferLeaderTo(target.ID, target.Addr).Return(raft.ErrLeadershipTransferInProgress).Once()
	s.cons.EXPECT().TransferLeaderTo(target.ID, target.Addr).Return(nil).Once()

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.True(oc.leader.Load())
	s.True(oc.seqActive.Load())
	s.Empty(metricer.transfers)
	s.Require().Len(oc.actionCh, 1)

	oc.loopAction()
	s.False(oc.leader.Load())
	s.Equal([]bool{true}, metricer.transfers)
	s.cons.AssertExpectations(s.T())
}

func (s *OpConductorTestSuite) TestLeadershipPolicyTransfersAfterUnhealthySequencerStopFails() {
	oc := s.conductor
	oc.prevState = NewState(true, true, true)
	oc.seqActive.Store(true)
	oc.healthy.Store(false)
	target := consensus.ServerInfo{ID: "other", Addr: "127.0.0.1:9000"}
	WithLeadershipPolicy(testLeadershipPolicy{targets: func(LeadershipState) TransferTargets {
		return TransferTargets{Targets: []consensus.ServerInfo{target}}
	}})(oc)
	s.cons.EXPECT().ClusterMembership().Return(&consensus.ClusterMembership{}, nil)
	stop := s.ctrl.On("StopSequencer", mock.Anything).Return(common.Hash{}, health.ErrSequencerConnectionDown).Once()
	retry := s.ctrl.On("StopSequencer", mock.Anything).Return(common.Hash{}, nil).Once()
	transfer := s.cons.On("TransferLeaderTo", target.ID, target.Addr).Return(nil).Once()
	mock.InOrder(stop, transfer, retry)

	oc.handleLeaderUpdate(true)
	oc.loopAction()
	s.False(oc.leader.Load())
	s.True(oc.seqActive.Load())
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeaderTo", 1)
	s.Require().Len(oc.actionCh, 1)
	oc.loopAction()
	s.False(oc.seqActive.Load())
	s.ctrl.AssertExpectations(s.T())
	s.cons.AssertExpectations(s.T())
}

func (s *OpConductorTestSuite) TestSequencerHealthyRequiresHealthCheck() {
	oc := s.conductor
	s.True(oc.healthy.Load(), "the control loop assumes health at startup")
	s.False(oc.SequencerHealthy(s.ctx))

	oc.handleHealthUpdate(nil)
	s.True(oc.SequencerHealthy(s.ctx), "the first successful check confirms health")

	oc.handleHealthUpdate(health.ErrSequencerNotHealthy)
	s.False(oc.SequencerHealthy(s.ctx))

	oc.handleHealthUpdate(nil)
	s.True(oc.SequencerHealthy(s.ctx))
}

func TestClosedHealthChannelRetainsHealthAndWarns(t *testing.T) {
	logger, captured := testlog.CaptureLogger(t, log.LevelWarn)
	updates := make(chan error)
	close(updates)
	oc := &OpConductor{log: logger, healthUpdateCh: updates, shutdownCtx: t.Context()}

	oc.loopAction()

	require.Nil(t, oc.healthUpdateCh)
	require.False(t, oc.healthy.Load())
	require.Len(t, captured.FindLogs(
		testlog.NewMessageFilter("health update channel closed"),
		testlog.NewLevelFilter(log.LevelWarn),
		testlog.NewAttributesFilter("last_healthy", "false"),
	), 1)
}

func TestMetricsCollectorsUseConductorRegistry(t *testing.T) {
	metricer := metrics.NewMetrics()
	oc := &OpConductor{metrics: metricer}
	collector := prometheus.NewGauge(prometheus.GaugeOpts{Name: "conductor_test_gauge", Help: "Test gauge."})
	WithMetricsCollectors(collector)(oc)
	require.NoError(t, oc.registerMetricsCollectors())
	collector.Set(2)
	families, err := metricer.Registry().Gather()
	require.NoError(t, err)
	for _, family := range families {
		if family.GetName() == "conductor_test_gauge" {
			require.Equal(t, float64(2), family.Metric[0].GetGauge().GetValue())
			return
		}
	}
	t.Fatal("missing collector from conductor registry")
}

// Scenario 1: pause -> resume -> stop
func (s *OpConductorTestSuite) TestControlLoop1() {
	s.disableSynchronization()

	// Pause
	err := s.conductor.Pause(s.ctx)
	s.NoError(err)
	s.True(s.conductor.Paused())

	// Send health update, make sure it can still be consumed.
	s.healthUpdateCh <- nil
	s.healthUpdateCh <- nil

	// Resume
	s.ctrl.EXPECT().SequencerActive(mock.Anything).Return(false, nil)
	err = s.conductor.Resume(s.ctx)
	s.NoError(err)
	s.False(s.conductor.Paused())

	// Stop
	s.hmon.EXPECT().Stop().Return(nil)
	s.cons.EXPECT().Shutdown().Return(nil)
	err = s.conductor.Stop(s.ctx)
	s.NoError(err)
	s.True(s.conductor.Stopped())
}

// Scenario 2: pause -> pause -> resume -> resume
func (s *OpConductorTestSuite) TestControlLoop2() {
	s.disableSynchronization()

	// Pause
	err := s.conductor.Pause(s.ctx)
	s.NoError(err)
	s.True(s.conductor.Paused())

	// Pause again, this shouldn't block or cause any other issues
	err = s.conductor.Pause(s.ctx)
	s.NoError(err)
	s.True(s.conductor.Paused())

	// Resume
	s.ctrl.EXPECT().SequencerActive(mock.Anything).Return(false, nil)
	err = s.conductor.Resume(s.ctx)
	s.NoError(err)
	s.False(s.conductor.Paused())

	// Resume
	err = s.conductor.Resume(s.ctx)
	s.NoError(err)
	s.False(s.conductor.Paused())

	// Stop
	s.hmon.EXPECT().Stop().Return(nil)
	s.cons.EXPECT().Shutdown().Return(nil)
	err = s.conductor.Stop(s.ctx)
	s.NoError(err)
	s.True(s.conductor.Stopped())
}

// Scenario 3: pause -> stop
func (s *OpConductorTestSuite) TestControlLoop3() {
	s.disableSynchronization()

	// Pause
	err := s.conductor.Pause(s.ctx)
	s.NoError(err)
	s.True(s.conductor.Paused())

	// Stop
	s.hmon.EXPECT().Stop().Return(nil)
	s.cons.EXPECT().Shutdown().Return(nil)
	err = s.conductor.Stop(s.ctx)
	s.NoError(err)
	s.True(s.conductor.Stopped())
}

// In this test, we have a follower that is not healthy and not sequencing, it becomes leader through election.
// But since it does not have the same unsafe head as in consensus. We expect it to transfer leadership to another node.
// [follower, not healthy, not sequencing] -- become leader --> [leader, not healthy, not sequencing] -- transfer leadership --> [follower, not healthy, not sequencing]
func (s *OpConductorTestSuite) TestScenario1() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(false)
	s.conductor.healthy.Store(false)
	s.conductor.seqActive.Store(false)
	s.conductor.hcerr = health.ErrSequencerNotHealthy
	s.conductor.prevState = &state{
		leader:  false,
		healthy: false,
		active:  false,
	}

	// unsafe in consensus is different than unsafe in node.
	mockPayload := &eth.ExecutionPayloadEnvelope{
		ExecutionPayload: &eth.ExecutionPayload{
			BlockNumber: 3,
			BlockHash:   [32]byte{4, 5, 6},
		},
	}
	mockBlockInfo := &testutils.MockBlockInfo{
		InfoNum:  1,
		InfoHash: [32]byte{1, 2, 3},
	}
	s.cons.EXPECT().TransferLeader().Return(nil)
	s.cons.EXPECT().LatestUnsafePayload().Return(mockPayload, nil).Times(1)
	s.ctrl.EXPECT().LatestUnsafeBlock(mock.Anything).Return(mockBlockInfo, nil).Times(1)

	// become leader
	s.updateLeaderStatusAndExecuteAction(true)

	// expect to transfer leadership, go back to [follower, not healthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.Equal(health.ErrSequencerNotHealthy, s.conductor.hcerr)
	s.Equal(&state{
		leader:  true,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)
}

// In this test, we have a follower that is not healthy and not sequencing, it becomes leader through election.
// But since it fails to compare the unsafe head to the value stored in consensus, we expect it to transfer leadership to another node.
// [follower, not healthy, not sequencing] -- become leader --> [leader, not healthy, not sequencing] -- transfer leadership --> [follower, not healthy, not sequencing]
func (s *OpConductorTestSuite) TestScenario1Err() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(false)
	s.conductor.healthy.Store(false)
	s.conductor.seqActive.Store(false)
	s.conductor.hcerr = health.ErrSequencerNotHealthy
	s.conductor.prevState = &state{
		leader:  false,
		healthy: false,
		active:  false,
	}

	s.cons.EXPECT().LatestUnsafePayload().Return(nil, errors.New("fake connection error")).Times(1)
	s.cons.EXPECT().TransferLeader().Return(nil)

	// become leader
	s.updateLeaderStatusAndExecuteAction(true)

	// expect to transfer leadership, go back to [follower, not healthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.Equal(health.ErrSequencerNotHealthy, s.conductor.hcerr)
	s.Equal(&state{
		leader:  true,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)
}

// In this test, we have a follower that is not healthy and not sequencing. it becomes healthy and we expect it to stay as follower and not start sequencing.
// [follower, not healthy, not sequencing] -- become healthy --> [follower, healthy, not sequencing]
func (s *OpConductorTestSuite) TestScenario2() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(false)
	s.conductor.healthy.Store(false)
	s.conductor.seqActive.Store(false)

	// become healthy
	s.updateHealthStatusAndExecuteAction(nil)

	// expect to stay as follower, go to [follower, healthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.True(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
}

// In this test, we have a follower that is healthy and not sequencing, we send a leader update to it and expect it to start sequencing.
// [follower, healthy, not sequencing] -- become leader --> [leader, healthy, sequencing]
func (s *OpConductorTestSuite) TestScenario3() {
	s.enableSynchronization()

	mockPayload := &eth.ExecutionPayloadEnvelope{
		ExecutionPayload: &eth.ExecutionPayload{
			BlockNumber: 1,
			Timestamp:   hexutil.Uint64(time.Now().Unix()),
			BlockHash:   [32]byte{1, 2, 3},
		},
	}

	mockBlockInfo := &testutils.MockBlockInfo{
		InfoNum:  1,
		InfoHash: [32]byte{1, 2, 3},
	}
	s.cons.EXPECT().LatestUnsafePayload().Return(mockPayload, nil).Times(1)
	s.ctrl.EXPECT().LatestUnsafeBlock(mock.Anything).Return(mockBlockInfo, nil).Times(1)
	s.ctrl.EXPECT().StartSequencer(mock.Anything, mockPayload.ExecutionPayload.BlockHash).Return(nil).Times(1)

	// [follower, healthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.True(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())

	// become leader
	s.updateLeaderStatusAndExecuteAction(true)

	// [leader, healthy, sequencing]
	s.True(s.conductor.leader.Load())
	s.True(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.ctrl.AssertCalled(s.T(), "StartSequencer", mock.Anything, mock.Anything)
	s.ctrl.AssertCalled(s.T(), "LatestUnsafeBlock", mock.Anything)
}

// This test setup is the same as Scenario 3, the difference is that scenario 3 is all happy case and in this test, we try to exhaust all the error cases.
// [follower, healthy, not sequencing] -- become leader, unsafe head does not match, retry, eventually succeed --> [leader, healthy, sequencing]
func (s *OpConductorTestSuite) TestScenario4() {
	s.enableSynchronization()

	// unsafe in consensus is 1 block ahead of unsafe in sequencer, we try to post the unsafe payload to sequencer and return error to allow retry
	// this is normal because the latest unsafe (in consensus) might not arrive at sequencer through p2p yet
	mockPayload := &eth.ExecutionPayloadEnvelope{
		ExecutionPayload: &eth.ExecutionPayload{
			BlockNumber: 2,
			Timestamp:   hexutil.Uint64(time.Now().Unix()),
			BlockHash:   [32]byte{1, 2, 3},
		},
	}

	mockBlockInfo := &testutils.MockBlockInfo{
		InfoNum:  1,
		InfoHash: [32]byte{2, 3, 4},
	}
	s.cons.EXPECT().LatestUnsafePayload().Return(mockPayload, nil).Times(1)
	s.ctrl.EXPECT().LatestUnsafeBlock(mock.Anything).Return(mockBlockInfo, nil).Times(1)
	s.ctrl.EXPECT().PostUnsafePayload(mock.Anything, mockPayload).Return(errors.New("simulated PostUnsafePayload failure")).Times(1)
	s.ctrl.EXPECT().StartSequencer(mock.Anything, mockBlockInfo.InfoHash).Return(nil).Times(1)

	s.updateLeaderStatusAndExecuteAction(true)

	// [leader, healthy, not sequencing]
	s.True(s.conductor.leader.Load())
	s.True(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.cons.AssertNumberOfCalls(s.T(), "LatestUnsafePayload", 1)
	s.ctrl.AssertNumberOfCalls(s.T(), "LatestUnsafeBlock", 1)
	s.ctrl.AssertNumberOfCalls(s.T(), "PostUnsafePayload", 1)
	s.ctrl.AssertNotCalled(s.T(), "StartSequencer", mock.Anything, mock.Anything)

	s.cons.EXPECT().LatestUnsafePayload().Return(mockPayload, nil).Times(1)
	s.ctrl.EXPECT().LatestUnsafeBlock(mock.Anything).Return(mockBlockInfo, nil).Times(1)
	s.ctrl.EXPECT().PostUnsafePayload(mock.Anything, mockPayload).Return(nil).Times(1)
	s.ctrl.EXPECT().StartSequencer(mock.Anything, mockPayload.ExecutionPayload.BlockHash).Return(nil).Times(1)

	s.executeAction()

	// [leader, healthy, sequencing]
	s.True(s.conductor.leader.Load())
	s.True(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.cons.AssertNumberOfCalls(s.T(), "LatestUnsafePayload", 2)
	s.ctrl.AssertNumberOfCalls(s.T(), "LatestUnsafeBlock", 2)
	s.ctrl.AssertNumberOfCalls(s.T(), "PostUnsafePayload", 2)
	s.ctrl.AssertNumberOfCalls(s.T(), "StartSequencer", 1)
}

// In this test, we have a follower that is healthy and not sequencing, we send a unhealthy update to it and expect it to stay as follower and not start sequencing.
// [follower, healthy, not sequencing] -- become unhealthy --> [follower, not healthy, not sequencing]
func (s *OpConductorTestSuite) TestScenario5() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(false)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(false)

	// become unhealthy
	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	// expect to stay as follower, go to [follower, not healthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
}

// In this test, we have a leader that is healthy and sequencing, we send a leader update to it and expect it to stop sequencing.
// [leader, healthy, sequencing] -- step down as leader --> [follower, healthy, not sequencing]
func (s *OpConductorTestSuite) TestScenario6() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(true)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(true)

	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)

	// step down as leader
	s.updateLeaderStatusAndExecuteAction(false)

	// expect to stay as follower, go to [follower, healthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.True(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.ctrl.AssertCalled(s.T(), "StopSequencer", mock.Anything)
}

// In this test, we have a leader that is healthy and sequencing, we send a unhealthy update to it and expect it to stop sequencing and transfer leadership.
// 1. [leader, healthy, sequencing] -- become unhealthy -->
// 2. [leader, unhealthy, sequencing] -- stop sequencing, transfer leadership --> [follower, unhealthy, not sequencing]
func (s *OpConductorTestSuite) TestScenario7() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(true)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(true)

	s.cons.EXPECT().TransferLeader().Return(nil).Times(1)
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)

	// become unhealthy
	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	// expect to step down as leader and stop sequencing
	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.ctrl.AssertCalled(s.T(), "StopSequencer", mock.Anything)
	s.cons.AssertCalled(s.T(), "TransferLeader")
}

// In this test, we have a leader that is healthy and sequencing, we send a unhealthy update to it and expect it to stop sequencing and transfer leadership.
// However, the action we needed to take failed temporarily, so we expect it to retry until it succeeds.
// 1. [leader, healthy, sequencing] -- become unhealthy -->
// 2. [leader, unhealthy, sequencing] -- stop sequencing failed, transfer leadership failed, retry -->
// 3. [leader, unhealthy, sequencing] -- stop sequencing succeeded, transfer leadership failed, retry -->
// 4. [leader, unhealthy, not sequencing] -- transfer leadership succeeded -->
// 5. [follower, unhealthy, not sequencing]
func (s *OpConductorTestSuite) TestFailureAndRetry1() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(true)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(true)
	s.conductor.prevState = &state{
		leader:  true,
		healthy: true,
		active:  true,
	}

	// step 1 & 2: become unhealthy, stop sequencing failed, transfer leadership failed
	s.cons.EXPECT().TransferLeader().Return(s.err).Times(1)
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, s.err).Times(1)

	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	s.True(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.Equal(health.ErrSequencerNotHealthy, s.conductor.hcerr)
	s.Equal(&state{
		leader:  true,
		healthy: true,
		active:  true,
	}, s.conductor.prevState)
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 1)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)

	// step 3: [leader, unhealthy, sequencing] -- stop sequencing succeeded, transfer leadership failed, retry
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)
	s.cons.EXPECT().TransferLeader().Return(s.err).Times(1)

	s.executeAction()

	s.True(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.Equal(health.ErrSequencerNotHealthy, s.conductor.hcerr)
	s.Equal(&state{
		leader:  true,
		healthy: true,
		active:  true,
	}, s.conductor.prevState)
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 2)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 2)

	// step 4: [leader, unhealthy, not sequencing] -- transfer leadership succeeded
	s.cons.EXPECT().TransferLeader().Return(nil).Times(1)

	s.executeAction()

	// [follower, unhealthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.Equal(health.ErrSequencerNotHealthy, s.conductor.hcerr)
	s.Equal(&state{
		leader:  true,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 2)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 3)
}

// In this test, we have a leader that is healthy and sequencing, we send a unhealthy update to it and expect it to stop sequencing and transfer leadership.
// However, the action we needed to take failed temporarily, so we expect it to retry until it succeeds.
// 1. [leader, healthy, sequencing] -- become unhealthy -->
// 2. [leader, unhealthy, sequencing] -- stop sequencing failed, transfer leadership succeeded, retry -->
// 3. [follower, unhealthy, sequencing] -- stop sequencing succeeded -->
// 4. [follower, unhealthy, not sequencing]
func (s *OpConductorTestSuite) TestFailureAndRetry2() {
	s.enableSynchronization()

	// set initial state
	s.conductor.leader.Store(true)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(true)
	s.conductor.prevState = &state{
		leader:  true,
		healthy: true,
		active:  true,
	}

	// step 1 & 2: become unhealthy, stop sequencing failed, transfer leadership succeeded, retry
	s.cons.EXPECT().TransferLeader().Return(nil).Times(1)
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, s.err).Times(1)

	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.Equal(health.ErrSequencerNotHealthy, s.conductor.hcerr)
	s.Equal(&state{
		leader:  true,
		healthy: true,
		active:  true,
	}, s.conductor.prevState)
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 1)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)

	// step 3: [follower, unhealthy, sequencing] -- stop sequencing succeeded
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)

	s.executeAction()

	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.Equal(&state{
		leader:  false,
		healthy: false,
		active:  true,
	}, s.conductor.prevState)
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 2)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)
}

// In this test, we have a follower that is unhealthy (due to active sequencer not producing blocks)
// Then leadership transfer happened, and the follower became leader. We expect it to start sequencing and catch up eventually.
// 1. [follower, healthy, not sequencing] -- become unhealthy -->
// 2. [follower, unhealthy, not sequencing] -- gained leadership -->
// 3. [leader, unhealthy, not sequencing] -- start sequencing -->
// 4. [leader, unhealthy, sequencing] -> become healthy again -->
// 5. [leader, healthy, sequencing]
func (s *OpConductorTestSuite) TestFailureAndRetry3() {
	s.enableSynchronization()

	// set initial state, healthy follower
	s.conductor.leader.Store(false)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(false)
	s.conductor.prevState = &state{
		leader:  false,
		healthy: true,
		active:  false,
	}

	s.log.Info("1. become unhealthy")
	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.Equal(&state{
		leader:  false,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)

	s.log.Info("2 & 3. gained leadership, start sequencing")
	mockPayload := &eth.ExecutionPayloadEnvelope{
		ExecutionPayload: &eth.ExecutionPayload{
			BlockNumber: 1,
			BlockHash:   [32]byte{1, 2, 3},
		},
	}
	mockBlockInfo := &testutils.MockBlockInfo{
		InfoNum:  1,
		InfoHash: [32]byte{1, 2, 3},
	}
	s.cons.EXPECT().LatestUnsafePayload().Return(mockPayload, nil).Times(2)
	s.ctrl.EXPECT().LatestUnsafeBlock(mock.Anything).Return(mockBlockInfo, nil).Times(2)
	s.ctrl.EXPECT().StartSequencer(mock.Anything, mockBlockInfo.InfoHash).Return(nil).Times(1)

	s.updateLeaderStatusAndExecuteAction(true)

	s.True(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.Equal(&state{
		leader:  true,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)
	s.cons.AssertNumberOfCalls(s.T(), "LatestUnsafePayload", 1)
	s.ctrl.AssertNumberOfCalls(s.T(), "LatestUnsafeBlock", 1)
	s.ctrl.AssertNumberOfCalls(s.T(), "StartSequencer", 1)

	s.log.Info("4. stay unhealthy for a bit while catching up")
	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	s.True(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.Equal(&state{
		leader:  true,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)

	s.log.Info("5. become healthy again")
	s.updateHealthStatusAndExecuteAction(nil)

	// need to use eventually here because starting from step 4, the loop is gonna queue an action and retry until it became healthy again.
	// use eventually here avoids the situation where health update is consumed after the action is executed.
	s.Eventually(func() bool {
		res := s.conductor.leader.Load() == true &&
			s.conductor.healthy.Load() == true &&
			s.conductor.seqActive.Load() == true &&
			s.conductor.prevState.Equal(&state{
				leader:  true,
				healthy: true,
				active:  true,
			})
		if !res {
			s.executeAction()
		}
		return res
	}, 2*time.Second, time.Millisecond)
}

// This test is similar to TestFailureAndRetry3, but the consensus payload is one block ahead of the new leader's unsafe head.
// Then leadership transfer happened, and the follower became leader. We expect it to start sequencing and catch up eventually.
// 1. [follower, healthy, not sequencing] -- become unhealthy -->
// 2. [follower, unhealthy, not sequencing] -- gained leadership -->
// 3. [leader, unhealthy, not sequencing] -- start sequencing -->
// 4. [leader, unhealthy, sequencing] -> become healthy again -->
// 5. [leader, healthy, sequencing]
func (s *OpConductorTestSuite) TestFailureAndRetry4() {
	s.enableSynchronization()

	// set initial state, healthy follower
	s.conductor.leader.Store(false)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(false)
	s.conductor.prevState = &state{
		leader:  false,
		healthy: true,
		active:  false,
	}

	s.log.Info("1. become unhealthy")
	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	s.False(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.Equal(&state{
		leader:  false,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)

	s.log.Info("2 & 3. gained leadership, post unsafe payload and start sequencing")
	mockPayload := &eth.ExecutionPayloadEnvelope{
		ExecutionPayload: &eth.ExecutionPayload{
			BlockNumber: 2,
			BlockHash:   [32]byte{4, 5, 6},
		},
	}
	mockBlockInfo := &testutils.MockBlockInfo{
		InfoNum:  1,
		InfoHash: [32]byte{1, 2, 3},
	}
	s.cons.EXPECT().LatestUnsafePayload().Return(mockPayload, nil).Times(2)
	s.ctrl.EXPECT().LatestUnsafeBlock(mock.Anything).Return(mockBlockInfo, nil).Times(2)
	s.ctrl.EXPECT().PostUnsafePayload(mock.Anything, mockPayload).Return(nil).Times(1)
	s.ctrl.EXPECT().StartSequencer(mock.Anything, mockPayload.ExecutionPayload.BlockHash).Return(nil).Times(1)

	s.updateLeaderStatusAndExecuteAction(true)

	s.True(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.Equal(&state{
		leader:  true,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)
	s.cons.AssertNumberOfCalls(s.T(), "LatestUnsafePayload", 1)
	s.ctrl.AssertNumberOfCalls(s.T(), "LatestUnsafeBlock", 1)
	s.ctrl.AssertNumberOfCalls(s.T(), "PostUnsafePayload", 1)
	s.ctrl.AssertNumberOfCalls(s.T(), "StartSequencer", 1)

	s.log.Info("4. stay unhealthy for a bit while catching up")
	s.updateHealthStatusAndExecuteAction(health.ErrSequencerNotHealthy)

	s.True(s.conductor.leader.Load())
	s.False(s.conductor.healthy.Load())
	s.True(s.conductor.seqActive.Load())
	s.Equal(&state{
		leader:  true,
		healthy: false,
		active:  false,
	}, s.conductor.prevState)

	s.log.Info("5. become healthy again")
	s.updateHealthStatusAndExecuteAction(nil)

	// need to use eventually here because starting from step 4, the loop is gonna queue an action and retry until it became healthy again.
	// use eventually here avoids the situation where health update is consumed after the action is executed.
	s.Eventually(func() bool {
		res := s.conductor.leader.Load() == true &&
			s.conductor.healthy.Load() == true &&
			s.conductor.seqActive.Load() == true &&
			s.conductor.prevState.Equal(&state{
				leader:  true,
				healthy: true,
				active:  true,
			})
		if !res {
			s.executeAction()
		}
		return res
	}, 2*time.Second, 100*time.Millisecond)
}

func (s *OpConductorTestSuite) TestConductorRestart() {
	// set initial state
	s.conductor.leader.Store(false)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(true)
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)

	s.enableSynchronization()

	// expect to stay as follower, go to [follower, healthy, not sequencing]
	s.False(s.conductor.leader.Load())
	s.True(s.conductor.healthy.Load())
	s.False(s.conductor.seqActive.Load())
	s.ctrl.AssertCalled(s.T(), "StopSequencer", mock.Anything)
}

func (s *OpConductorTestSuite) TestHandleInitError() {
	// This will cause an error in the init function, which should cause the conductor to stop successfully without issues.
	_, err := New(s.ctx, &s.cfg, s.log, s.version)
	// error should not be a joined error, this means that init failed, but Stop() succeeded, which is what we expect.
	type multiUnwrap interface{ Unwrap() []error }
	_, ok := err.(multiUnwrap)
	s.False(ok)
}

// TestRollupBoostHealthFailure tests that OpConductor correctly handles rollup boost health failures
func (s *OpConductorTestSuite) TestRollupBoostHealthFailure() {
	s.enableSynchronization()

	// set initial state as a leader that is healthy and sequencing
	s.conductor.leader.Store(true)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(true)
	s.conductor.prevState = &state{
		leader:  true,
		healthy: true,
		active:  true,
	}

	// Setup expectations - leader with unhealthy rollup boost should stop sequencing and transfer leadership
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)
	s.cons.EXPECT().TransferLeader().Return(nil).Times(1)

	// Simulate a rollup boost health failure
	s.updateHealthStatusAndExecuteAction(health.ErrRollupBoostNotHealthy)

	// Verify the OpConductor transitions to follower state and stops sequencing
	s.False(s.conductor.leader.Load(), "Should transition to follower")
	s.False(s.conductor.healthy.Load(), "Should be marked as unhealthy")
	s.False(s.conductor.seqActive.Load(), "Sequencer should be stopped")
	s.Equal(health.ErrRollupBoostNotHealthy, s.conductor.hcerr, "Error should be stored")

	// Verify method calls
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 1)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)
}

// TestRollupBoostConnectionDown tests that OpConductor correctly handles rollup boost connection failures
func (s *OpConductorTestSuite) TestRollupBoostConnectionDown() {
	s.enableSynchronization()

	// set initial state as a leader that is healthy and sequencing
	s.conductor.leader.Store(true)
	s.conductor.healthy.Store(true)
	s.conductor.seqActive.Store(true)
	s.conductor.prevState = &state{
		leader:  true,
		healthy: true,
		active:  true,
	}

	// Setup expectations - leader with rollup boost connection down should stop sequencing and transfer leadership
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)
	s.cons.EXPECT().TransferLeader().Return(nil).Times(1)

	// Simulate a rollup boost connection failure
	s.updateHealthStatusAndExecuteAction(health.ErrRollupBoostConnectionDown)

	// Verify the OpConductor transitions to follower state and stops sequencing
	s.False(s.conductor.leader.Load(), "Should transition to follower")
	s.False(s.conductor.healthy.Load(), "Should be marked as unhealthy")
	s.False(s.conductor.seqActive.Load(), "Sequencer should be stopped")
	s.Equal(health.ErrRollupBoostConnectionDown, s.conductor.hcerr, "Error should be stored")

	// Verify method calls
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 1)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)
}

func TestControlLoop(t *testing.T) {
	suite.Run(t, new(OpConductorTestSuite))
}

// TestFlashblocksHandlerIntegration tests that the flashblocks handler is properly initialized and started
func (s *OpConductorTestSuite) TestFlashblocksHandlerIntegration() {

	// Channels for coordination without timing dependencies
	testCtx, testCancel := context.WithCancel(context.Background())
	defer testCancel()

	serverConnected := make(chan struct{})
	clientConnected := make(chan struct{})
	messagesSent := make(chan struct{})

	// Use sync.Once to prevent double-closing channels
	var serverConnectedOnce, messagesSentOnce sync.Once

	// Create a test HTTP server for rollup boost WebSocket using coder/websocket
	rollupBoostServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Accept the WebSocket connection using coder/websocket
		conn, err := websocket.Accept(w, r, &websocket.AcceptOptions{
			CompressionMode: websocket.CompressionDisabled,
		})
		if err != nil {
			s.T().Logf("Failed to accept WebSocket connection: %v", err)
			return
		}
		defer conn.Close(websocket.StatusNormalClosure, "test complete")

		// Signal that connection is established (only once)
		serverConnectedOnce.Do(func() {
			close(serverConnected)
		})

		// Wait for client to connect before sending messages
		select {
		case <-clientConnected:
			// Client is connected, proceed with sending messages
		case <-testCtx.Done():
			return
		}

		// Send test messages and signal completion
		messages := []string{"Hello", "World", "Test"}
		for _, msg := range messages {
			err := conn.Write(testCtx, websocket.MessageText, []byte(msg))
			if err != nil {
				s.T().Logf("Failed to write message: %v", err)
				return // Connection closed
			}
		}

		// Signal messages sent (only once)
		messagesSentOnce.Do(func() {
			close(messagesSent)
		})

		// Keep connection alive by reading until context is cancelled
		for {
			select {
			case <-testCtx.Done():
				return
			default:
				// Read with timeout to avoid blocking indefinitely
				readCtx, cancel := context.WithTimeout(testCtx, 100*time.Millisecond)
				_, _, err := conn.Read(readCtx)
				cancel()

				if err != nil {
					// Expected on timeout or connection close
					if errors.Is(err, context.DeadlineExceeded) {
						continue // Timeout is expected, continue loop
					}
					return // Other errors mean connection is closed
				}
			}
		}
	}))
	defer rollupBoostServer.Close()

	// Convert HTTP URL to WebSocket URL for rollup boost
	rollupBoostWsURL := strings.Replace(rollupBoostServer.URL, "http", "ws", 1)

	// Create a copy of the config to avoid modifying the shared config object
	testCfg := s.cfg
	testCfg.RollupBoostWsURL = rollupBoostWsURL
	// Bind port dynamically via handler (use port 0)
	testCfg.WebsocketServerPort = 0

	// Create a new conductor with the updated config
	conductor, err := NewOpConductor(s.ctx, &testCfg, s.log, s.metrics, s.version, s.ctrl, s.cons, s.hmon)
	s.NoError(err)

	// Set up mock expectation for Leader() calls - the flashblocks handler checks leadership
	// before forwarding messages, so we need to mock this to return true
	s.cons.EXPECT().Leader().Return(true)

	// Start the conductor, which should initialize and start the flashblocks handler
	s.hmon.EXPECT().Start(mock.Anything).Return(nil)

	s.NotNil(conductor.flashblocksHandler, "flashblocks handler should be initialized before starting the conductor")
	err = conductor.Start(s.ctx)
	s.NoError(err)

	boundPort := conductor.flashblocksHandler.BoundPort()
	s.NotZero(boundPort, "bound port should be non-zero")

	// Wait for rollup boost server connection (event-driven, not time-based)
	select {
	case <-serverConnected:
		// Connection established
	case <-time.After(5 * time.Second):
		s.Fail("Timeout waiting for rollup boost server connection")
	}

	// Connect to the WebSocket server BEFORE messages are sent
	wsURL := fmt.Sprintf("ws://127.0.0.1:%d/ws", boundPort)

	// Create connection context
	connCtx, connCancel := context.WithTimeout(testCtx, 10*time.Second)
	defer connCancel()

	var client *websocket.Conn
	var resp *http.Response

	// Simple retry loop with context timeout
	for {
		select {
		case <-connCtx.Done():
			s.Fail("Failed to connect to WebSocket server within timeout")
		default:
			client, resp, err = websocket.Dial(connCtx, wsURL, nil)
			if resp != nil && resp.Body != nil {
				resp.Body.Close()
			}
			if err == nil && resp.StatusCode == http.StatusSwitchingProtocols {
				goto connected
			}
			// Brief pause before retry
			select {
			case <-connCtx.Done():
				s.Failf("Failed to connect to WebSocket server", "Last error: %v", err)
			case <-time.After(25 * time.Millisecond):
				// Continue loop
			}
		}
	}

connected:
	defer client.Close(websocket.StatusNormalClosure, "test complete")

	// Signal that client is connected so rollup boost server can send messages
	close(clientConnected)

	// Wait for messages to be sent (event-driven)
	select {
	case <-messagesSent:
		// Messages sent
	case <-time.After(2 * time.Second):
		s.Fail("Timeout waiting for messages to be sent")
	}

	// Wait for and verify we receive messages from rollup boost (event-driven)
	expectedMessages := []string{"Hello", "World", "Test"}
	receivedMessages := make([]string, 0, len(expectedMessages))

	// Read messages with timeout
	readCtx, readCancel := context.WithTimeout(testCtx, 10*time.Second)
	defer readCancel()

	for len(receivedMessages) < len(expectedMessages) {
		_, message, err := client.Read(readCtx)
		if err != nil {
			if errors.Is(err, context.DeadlineExceeded) {
				s.Failf("Timeout waiting for messages", "Received %d/%d messages: %v",
					len(receivedMessages), len(expectedMessages), receivedMessages)
			} else {
				s.Failf("Error reading messages", "Error: %v", err)
			}
			break
		}
		receivedMessages = append(receivedMessages, string(message))
	}

	// Verify we received the expected messages
	s.Equal(len(expectedMessages), len(receivedMessages), "Should receive all expected messages")
	for i, expected := range expectedMessages {
		if i < len(receivedMessages) {
			s.Equal(expected, receivedMessages[i], "Message content should match")
		}
	}
	s.T().Log("Successfully received all messages from rollup boost via op-conductor")

	// Stop the conductor, which should also stop the flashblocks handler
	s.hmon.EXPECT().Stop().Return(nil)
	s.cons.EXPECT().Shutdown().Return(nil)
	err = conductor.Stop(s.ctx)
	s.NoError(err)

	// Verify that the conductor is stopped
	s.True(conductor.Stopped())
}

// TestRollupBoostPartialFailure tests that OpConductor correctly handles rollup boost partial health failures.
// This test verifies that when a leader is unhealthy and actively sequencing due to ErrRollupBoostPartiallyHealthy,
// it should stop sequencing and transfer leadership instead of waiting for health recovery.
// Scenario: [leader, unhealthy, active] with prevState [leader, unhealthy, inactive] and ErrRollupBoostPartiallyHealthy
// Expected: Stop sequencing and transfer leadership (not wait for recovery)
func (s *OpConductorTestSuite) TestRollupBoostPartialFailure() {
	s.enableSynchronization()

	// Set initial state: leader is unhealthy and actively sequencing
	// Previous state was [leader, unhealthy, inactive] - this simulates the scenario where
	// the leader started sequencing during a network stall but rollup boost is partially healthy
	s.conductor.leader.Store(true)
	s.conductor.healthy.Store(false)
	s.conductor.seqActive.Store(true)
	s.conductor.prevState = &state{
		leader:  true,
		healthy: false,
		active:  false,
	}
	s.conductor.cfg.RollupBoostEnabled = true

	// Setup expectations - with ErrRollupBoostPartiallyHealthy, conductor should NOT wait for recovery
	// Instead, it should stop sequencing and transfer leadership to another node
	s.ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Times(1)
	s.cons.EXPECT().TransferLeader().Return(nil).Times(1)

	// Trigger the health update with rollup boost partial failure
	s.updateHealthStatusAndExecuteAction(health.ErrRollupBoostPartiallyHealthy)

	// Verify the conductor stops sequencing and transfers leadership instead of waiting for recovery
	s.False(s.conductor.leader.Load(), "Should transfer leadership to another node")
	s.False(s.conductor.healthy.Load(), "Should remain marked as unhealthy")
	s.False(s.conductor.seqActive.Load(), "Should stop sequencing")
	s.Equal(health.ErrRollupBoostPartiallyHealthy, s.conductor.hcerr, "Should store the rollup boost error")

	// Verify the expected actions were taken
	s.ctrl.AssertNumberOfCalls(s.T(), "StopSequencer", 1)
	s.cons.AssertNumberOfCalls(s.T(), "TransferLeader", 1)
}

type unsafeHeadMetrics struct {
	metrics.NoopMetricsImpl
	raftUnsafeHead uint64
}

func (m *unsafeHeadMetrics) RecordRaftUnsafeHead(num uint64) { m.raftUnsafeHead = num }

func TestHandleHealthUpdateRecordsRaftUnsafeHead(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		payload *eth.ExecutionPayloadEnvelope
		want    uint64
	}{
		{"head", &eth.ExecutionPayloadEnvelope{ExecutionPayload: &eth.ExecutionPayload{BlockNumber: 42}}, 42},
		{"no head yet", nil, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			cons := &consensusmocks.Consensus{}
			cons.EXPECT().ServerID().Return("SequencerA")
			cons.EXPECT().LocalUnsafePayload().Return(tc.payload)
			m := &unsafeHeadMetrics{}
			oc := &OpConductor{log: testlog.Logger(t, log.LevelInfo), metrics: m, cons: cons}

			oc.handleHealthUpdate(nil)

			require.Equal(t, tc.want, m.raftUnsafeHead)
		})
	}
}

type transferStrategyFunc func(context.Context, string, *consensus.ClusterMembership) (TransferTargets, error)

func (f transferStrategyFunc) SelectTargets(ctx context.Context, self string, membership *consensus.ClusterMembership) (TransferTargets, error) {
	return f(ctx, self, membership)
}

func TestHealthDrivenTransferSelectsBeforeStop(t *testing.T) {
	membership := voters("seq1", "seq2", "seq3")
	newConductor := func(t *testing.T, strategy TransferStrategy) (*OpConductor, *consensusmocks.Consensus, *clientmocks.SequencerControl) {
		t.Helper()
		cons := consensusmocks.NewConsensus(t)
		ctrl := clientmocks.NewSequencerControl(t)
		oc := &OpConductor{
			log:              testlog.Logger(t, log.LevelDebug),
			metrics:          &metrics.NoopMetricsImpl{},
			cons:             cons,
			ctrl:             ctrl,
			transferStrategy: strategy,
			shutdownCtx:      t.Context(),
			prevState:        NewState(true, true, true),
			actionCh:         make(chan struct{}, 1),
			retryBackoff:     func() time.Duration { return 0 },
		}
		oc.leader.Store(true)
		oc.seqActive.Store(true)
		return oc, cons, ctrl
	}

	t.Run("select once and try candidates in order after stopping", func(t *testing.T) {
		var selections int
		strategy := transferStrategyFunc(func(_ context.Context, _ string, membership *consensus.ClusterMembership) (TransferTargets, error) {
			selections++
			return TransferTargets{Targets: membership.Servers[1:]}, nil
		})
		oc, cons, ctrl := newConductor(t, strategy)
		cons.EXPECT().ServerID().Return("seq1")
		mock.InOrder(
			cons.EXPECT().ClusterMembership().Return(membership, nil).Once(),
			ctrl.EXPECT().StopSequencer(mock.Anything).Run(func(context.Context) {
				require.Equal(t, 1, selections)
			}).Return(common.Hash{}, nil).Once(),
			cons.EXPECT().TransferLeaderTo("seq2", "seq2:50050").Return(errors.New("target unavailable")).Once(),
			cons.EXPECT().TransferLeaderTo("seq3", "seq3:50050").Return(nil).Once(),
		)
		oc.action()
		require.Equal(t, 1, selections)
		require.False(t, oc.seqActive.Load())
		require.False(t, oc.leader.Load())
	})

	t.Run("stop failure still attempts transfer", func(t *testing.T) {
		strategy := transferStrategyFunc(func(context.Context, string, *consensus.ClusterMembership) (TransferTargets, error) {
			return TransferTargets{Targets: membership.Servers[1:2]}, nil
		})
		oc, cons, ctrl := newConductor(t, strategy)
		metricer := &transferRecordingMetrics{}
		oc.metrics = metricer
		stopErr := errors.New("stop failed")
		cons.EXPECT().ServerID().Return("seq1")
		mock.InOrder(
			cons.EXPECT().ClusterMembership().Return(membership, nil).Once(),
			ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, stopErr).Once(),
			cons.EXPECT().TransferLeaderTo("seq2", "seq2:50050").Return(nil).Once(),
		)
		require.ErrorIs(t, oc.stopAndTransfer(), stopErr)
		require.Equal(t, []bool{true}, metricer.transfers)
		require.False(t, oc.leader.Load())
	})

	for _, tc := range []struct {
		name       string
		active     bool
		err        error
		wantQueued int
	}{
		{name: "empty list keeps sequencing", active: true},
		{name: "selection error retries while active", active: true, err: errors.New("selection failed"), wantQueued: 1},
		{name: "selection error retries while stopped", err: errors.New("selection failed"), wantQueued: 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			strategy := transferStrategyFunc(func(context.Context, string, *consensus.ClusterMembership) (TransferTargets, error) {
				return TransferTargets{}, tc.err
			})
			oc, cons, _ := newConductor(t, strategy)
			metricer := &transferRecordingMetrics{}
			oc.metrics = metricer
			oc.seqActive.Store(tc.active)
			cons.EXPECT().ServerID().Return("seq1")
			cons.EXPECT().ClusterMembership().Return(membership, nil).Once()

			oc.action()
			require.Equal(t, tc.active, oc.seqActive.Load())
			require.True(t, oc.leader.Load())
			require.Len(t, oc.actionCh, tc.wantQueued)
			require.Empty(t, metricer.transfers)
		})
	}

	t.Run("round robin keeps sequencing when there is only one voter", func(t *testing.T) {
		oc, cons, _ := newConductor(t, RoundRobinTransferStrategy{})
		cons.EXPECT().ServerID().Return("seq1")
		cons.EXPECT().ClusterMembership().Return(voters("seq1"), nil).Once()

		oc.action()
		require.True(t, oc.seqActive.Load())
		require.True(t, oc.leader.Load())
	})

	t.Run("empty list with Raft fallback stops before transferring", func(t *testing.T) {
		strategy := transferStrategyFunc(func(context.Context, string, *consensus.ClusterMembership) (TransferTargets, error) {
			return TransferTargets{AllowRaftFallback: true}, nil
		})
		oc, cons, ctrl := newConductor(t, strategy)
		cons.EXPECT().ServerID().Return("seq1")
		mock.InOrder(
			cons.EXPECT().ClusterMembership().Return(membership, nil).Once(),
			ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Once(),
			cons.EXPECT().TransferLeader().Return(nil).Once(),
		)
		oc.action()
		require.False(t, oc.seqActive.Load())
		require.False(t, oc.leader.Load())
	})

	t.Run("default Raft stops before transferring", func(t *testing.T) {
		oc, cons, ctrl := newConductor(t, nil)
		cons.EXPECT().ServerID().Return("seq1")
		mock.InOrder(
			ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Once(),
			cons.EXPECT().TransferLeader().Return(nil).Once(),
		)
		oc.action()
		require.False(t, oc.seqActive.Load())
		require.False(t, oc.leader.Load())
	})
}

func TestHealthDrivenTransferReportsNoTargets(t *testing.T) {
	const metricName = "op_conductor_unhealthy_leader_no_transfer_targets"
	cons := consensusmocks.NewConsensus(t)
	ctrl := clientmocks.NewSequencerControl(t)
	m := metrics.NewMetrics()
	var selection TransferTargets
	var selectionErr error
	oc := &OpConductor{
		log:          testlog.Logger(t, log.LevelDebug),
		metrics:      m,
		cons:         cons,
		ctrl:         ctrl,
		shutdownCtx:  t.Context(),
		prevState:    NewState(true, false, true),
		retryBackoff: func() time.Duration { return 0 },
		transferStrategy: transferStrategyFunc(func(context.Context, string, *consensus.ClusterMembership) (TransferTargets, error) {
			return selection, selectionErr
		}),
	}
	oc.leader.Store(true)
	oc.seqActive.Store(true)
	membership := voters("seq1", "seq2")
	cons.EXPECT().ServerID().Return("seq1")
	cons.EXPECT().ClusterMembership().Return(membership, nil)

	requireGauge := func(want float64) {
		t.Helper()
		families, err := m.Registry().Gather()
		require.NoError(t, err)
		for _, family := range families {
			if family.GetName() == metricName {
				require.Len(t, family.GetMetric(), 1)
				require.Equal(t, want, family.GetMetric()[0].GetGauge().GetValue())
				return
			}
		}
		t.Fatalf("metric %s not found", metricName)
	}

	requireGauge(0)
	oc.action()
	requireGauge(1)
	oc.action()
	selectionErr = errors.New("selection failed")
	oc.action()
	requireGauge(1)

	selectionErr = nil
	selection.Targets = membership.Servers[1:]
	ctrl.EXPECT().StopSequencer(mock.Anything).Return(common.Hash{}, nil).Once()
	cons.EXPECT().TransferLeaderTo("seq2", "seq2:50050").Return(errors.New("target unavailable")).Once()
	oc.action()
	requireGauge(0)

	selection.Targets = nil
	oc.action()
	requireGauge(1)
}

func TestTransferLeaderStrategy(t *testing.T) {
	newConductor := func(t *testing.T, membership *consensus.ClusterMembership, strategy TransferStrategy) (*OpConductor, *consensusmocks.Consensus) {
		t.Helper()
		cons := consensusmocks.NewConsensus(t)
		cons.EXPECT().ServerID().Return("seq1")
		cons.EXPECT().ClusterMembership().Return(membership, nil).Once()
		oc := &OpConductor{
			log:              testlog.Logger(t, log.LevelDebug),
			metrics:          &metrics.NoopMetricsImpl{},
			cons:             cons,
			transferStrategy: strategy,
			shutdownCtx:      context.Background(),
		}
		oc.leader.Store(true)
		return oc, cons
	}

	t.Run("single voter skips transfer", func(t *testing.T) {
		oc, _ := newConductor(t, voters("seq1"), RoundRobinTransferStrategy{})
		require.NoError(t, oc.transferLeader())
		require.True(t, oc.leader.Load())
	})

	t.Run("manual transfer with no eligible targets returns an error", func(t *testing.T) {
		oc, _ := newConductor(t, voters("seq1"), RoundRobinTransferStrategy{})
		require.ErrorIs(t, oc.TransferLeader(t.Context()), errNoTransferTargets)
	})

	t.Run("round robin falls back after targets fail", func(t *testing.T) {
		oc, cons := newConductor(t, voters("seq1", "seq2"), RoundRobinTransferStrategy{})
		mock.InOrder(
			cons.EXPECT().TransferLeaderTo("seq2", "seq2:50050").Return(errors.New("target unavailable")).Once(),
			cons.EXPECT().TransferLeader().Return(nil).Once(),
		)
		require.NoError(t, oc.transferLeader())
		require.False(t, oc.leader.Load())
	})

	for _, tc := range []struct {
		name     string
		transfer func(*OpConductor) error
	}{
		{name: "automatic transfer", transfer: (*OpConductor).transferLeader},
		{name: "manual transfer", transfer: func(oc *OpConductor) error { return oc.TransferLeader(t.Context()) }},
	} {
		t.Run(tc.name+" respects excluded targets", func(t *testing.T) {
			targetErr := errors.New("target unavailable")
			oc, cons := newConductor(t, voters("seq1", "seq2", "excluded-seq"), transferStrategyFunc(func(_ context.Context, _ string, membership *consensus.ClusterMembership) (TransferTargets, error) {
				return TransferTargets{Targets: membership.Servers[1:2]}, nil
			}))
			cons.EXPECT().TransferLeaderTo("seq2", "seq2:50050").Return(targetErr).Once()
			require.ErrorIs(t, tc.transfer(oc), targetErr)
			require.True(t, oc.leader.Load())
		})
	}

	t.Run("empty targets can opt into raft fallback", func(t *testing.T) {
		oc, cons := newConductor(t, voters("seq1", "seq2"), transferStrategyFunc(func(context.Context, string, *consensus.ClusterMembership) (TransferTargets, error) {
			return TransferTargets{AllowRaftFallback: true}, nil
		}))
		logger, captured := testlog.CaptureLogger(t, log.LevelInfo)
		oc.log = logger
		cons.EXPECT().TransferLeader().Return(nil).Once()
		require.NoError(t, oc.TransferLeader(t.Context()))
		require.NotNil(t, captured.FindLog(
			testlog.NewMessageFilter("no strategy target accepted, falling back to default leader transfer"),
			testlog.NewAttributesFilter("targetCount", "0"),
		))
	})

	t.Run("explicit target bypasses strategy", func(t *testing.T) {
		cons := consensusmocks.NewConsensus(t)
		oc := &OpConductor{cons: cons, transferStrategy: RoundRobinTransferStrategy{}}
		cons.EXPECT().TransferLeaderTo("seq2", "seq2:50050").Return(nil).Once()
		require.NoError(t, oc.TransferLeaderToServer(t.Context(), "seq2", "seq2:50050"))
	})

	t.Run("manual transfer without a strategy delegates directly to raft", func(t *testing.T) {
		cons := consensusmocks.NewConsensus(t)
		oc := &OpConductor{cons: cons}
		raftErr := errors.New("cannot find peer")
		cons.EXPECT().TransferLeader().Return(raftErr).Once()
		require.ErrorIs(t, oc.TransferLeader(t.Context()), raftErr)
	})

	t.Run("manual selection uses the request context", func(t *testing.T) {
		oc, _ := newConductor(t, voters("seq1", "seq2"), transferStrategyFunc(func(ctx context.Context, _ string, _ *consensus.ClusterMembership) (TransferTargets, error) {
			require.ErrorIs(t, ctx.Err(), context.Canceled)
			return TransferTargets{AllowRaftFallback: true}, nil
		}))
		ctx, cancel := context.WithCancel(t.Context())
		cancel()
		require.ErrorIs(t, oc.TransferLeader(ctx), context.Canceled)
	})

	t.Run("selection deadline aborts transfer", func(t *testing.T) {
		oc, _ := newConductor(t, voters("seq1", "seq2"), transferStrategyFunc(func(ctx context.Context, _ string, _ *consensus.ClusterMembership) (TransferTargets, error) {
			_, ok := ctx.Deadline()
			require.True(t, ok)
			<-ctx.Done()
			return TransferTargets{AllowRaftFallback: true}, ctx.Err()
		}))
		require.ErrorIs(t, oc.transferLeader(), context.DeadlineExceeded)
		require.True(t, oc.leader.Load())
	})
}

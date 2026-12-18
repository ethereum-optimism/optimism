package filter

import (
	"context"
	"errors"
	"log/slog"
	"strings"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-core/interop"
	"github.com/ethereum-optimism/optimism/op-interop-filter/flags"
	"github.com/ethereum-optimism/optimism/op-interop-filter/metrics"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/testlog"

	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
	safety "github.com/ethereum-optimism/optimism/op-service/eth/safety"
)

// Test constants
const (
	testExpiryWindow = uint64(100)
	testChainA       = uint64(900)
	testChainB       = uint64(901)
)

// =============================================================================
// Test Helpers
// =============================================================================

func newTestBackend() *Backend {
	return NewBackend(context.Background(), BackendParams{
		Logger:         testlog.Logger(&testing.T{}, log.LevelCrit),
		Metrics:        metrics.NoopMetrics,
		Chains:         make(map[eth.ChainID]ChainIngester),
		CrossValidator: &mockCrossValidator{},
	})
}

func newTestBackendWithMockChain(chainID uint64) (*Backend, *mockChainIngester) {
	mock := newMockChainIngester()
	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(chainID): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)
	return NewBackend(context.Background(), BackendParams{
		Logger:         testlog.Logger(&testing.T{}, log.LevelCrit),
		Metrics:        metrics.NoopMetrics,
		Chains:         chains,
		CrossValidator: cv,
	}), mock
}

func newTestCrossValidator(chains map[eth.ChainID]ChainIngester, expiryWindow uint64, startTimestamp uint64) *LockstepCrossValidator {
	return NewLockstepCrossValidator(
		context.Background(),
		testlog.Logger(&testing.T{}, log.LevelCrit),
		metrics.NoopMetrics,
		expiryWindow,
		startTimestamp,
		time.Hour, // Long interval - won't tick in tests
		chains,
	)
}

// makeAccess creates a test access entry
func makeAccess(chainID, timestamp, blockNum uint64, logIdx uint32, checksum messages.MessageChecksum) messages.Access {
	return messages.Access{
		ChainID:     eth.ChainIDFromUInt64(chainID),
		Timestamp:   timestamp,
		BlockNumber: blockNum,
		LogIndex:    logIdx,
		Checksum:    checksum,
	}
}

// makeExecDescriptor creates a test executing descriptor
func makeExecDescriptor(chainID, timestamp, timeout uint64) messages.ExecutingDescriptor {
	return messages.ExecutingDescriptor{
		ChainID:   eth.ChainIDFromUInt64(chainID),
		Timestamp: timestamp,
		Timeout:   timeout,
	}
}

// =============================================================================
// Backend Failsafe Tests
// =============================================================================

func TestBackend_Failsafe_CrossValidatorError(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetReady(true)
	mock.SetLatestTimestamp(100) // Lazy init will set crossValidatedTs=100

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	backend := NewBackend(context.Background(), BackendParams{
		Logger:         testlog.Logger(t, log.LevelCrit),
		Metrics:        metrics.NoopMetrics,
		Chains:         chains,
		CrossValidator: cv,
	})

	// Initially not enabled
	require.False(t, backend.FailsafeEnabled())

	// Trigger lazy init (sets crossValidatedTs=100)
	cv.advanceValidation()

	// Add an invalid exec message at timestamp 101 (which we'll validate next)
	mock.AddExecMsg(IncludedMessage{
		ExecutingMessage: &messages.ExecutingMessage{
			ChainID:   eth.ChainIDFromUInt64(testChainA),
			BlockNum:  999, // Non-existent
			LogIdx:    0,
			Timestamp: 50,
			Checksum:  messages.MessageChecksum{0xFF},
		},
		InclusionBlockNum:  10,
		InclusionTimestamp: 101, // Will be validated when advancing from 100 to 101
	})
	mock.SetLatestTimestamp(101)

	// This should try to validate timestamp 101 and fail
	cv.advanceValidation()

	// Cross-validator error should enable failsafe
	require.NotNil(t, cv.Error())
	require.True(t, backend.FailsafeEnabled())
}

func TestBackend_Failsafe_AllClear(t *testing.T) {
	backend, mock := newTestBackendWithMockChain(testChainA)

	// Set everything to a good state
	mock.SetReady(true)
	mock.SetLatestTimestamp(200)

	// Failsafe should be off
	require.False(t, backend.FailsafeEnabled())

	// Even after some operations, failsafe stays off
	mock.SetLatestTimestamp(300)
	require.False(t, backend.FailsafeEnabled())
}

func TestBackend_ReorgRecovery_NoErrorIsNotResolvable(t *testing.T) {
	mock := newMockChainIngester()
	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	backend := NewBackend(context.Background(), BackendParams{Logger: testlog.Logger(t, log.LevelCrit), Metrics: metrics.NoopMetrics, Chains: chains, CrossValidator: &mockCrossValidator{}})

	_, _, err := backend.recoverChainReorg(context.Background(), eth.ChainIDFromUInt64(testChainA), mock)
	require.Error(t, err)
	require.Contains(t, err.Error(), "no ingester error")
	require.Equal(t, 0, mock.rewindToFinalizedCount)
}

// pausingIngester blocks the validator's GetExecMsgsAtTimestamp(pauseAt) call
// until resume is closed, so a test can run recovery mid validation pass.
type pausingIngester struct {
	*mockChainIngester
	pauseAt uint64
	paused  chan struct{}
	resume  chan struct{}
}

func (p *pausingIngester) GetExecMsgsAtTimestamp(timestamp uint64) ([]IncludedMessage, error) {
	if timestamp == p.pauseAt {
		close(p.paused)
		<-p.resume
	}
	return p.mockChainIngester.GetExecMsgsAtTimestamp(timestamp)
}

func TestBackend_ReorgRecovery_DuringValidationPassDoesNotKeepStaleWatermark(t *testing.T) {
	mock := &pausingIngester{
		mockChainIngester: newMockChainIngester(),
		pauseAt:           102,
		paused:            make(chan struct{}),
		resume:            make(chan struct{}),
	}
	mock.SetLatestTimestamp(100)
	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)
	backend := NewBackend(context.Background(), BackendParams{Logger: testlog.Logger(t, log.LevelCrit), Metrics: metrics.NoopMetrics, Chains: chains, CrossValidator: cv})
	cv.advanceValidation() // Initialise at timestamp 100

	// Start a pass towards 105 and pause it at 102, after 101 is stored.
	mock.SetLatestTimestamp(105)
	passDone := make(chan struct{})
	go func() {
		defer close(passDone)
		cv.advanceValidation()
	}()
	select {
	case <-mock.paused:
	case <-time.After(5 * time.Second):
		t.Fatal("validation pass never reached timestamp 102")
	}

	// The ingester detects a reorg; recovery rewinds the logs DB to finalized (100).
	mock.SetError(ErrorReorg, "reorg")
	mock.SetLatestTimestamp(100)
	recovered := make(chan struct{})
	go func() {
		defer close(recovered)
		backend.tryResolveReorgs(context.Background())
	}()
	// Recovery blocks on the in-flight pass, so this delay does not change the outcome.
	select {
	case <-recovered:
	case <-time.After(100 * time.Millisecond):
	}

	close(mock.resume)
	<-passDone
	<-recovered

	require.Nil(t, mock.Error())
	require.Nil(t, cv.Error())
	require.False(t, backend.FailsafeEnabled())
	ts, ok := cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, uint64(100), ts, "watermark must not keep progress from before the rewind")

	// Canonical blocks are re-ingested; validation resumes from the reset watermark.
	mock.pauseAt = 0
	mock.SetLatestTimestamp(101)
	cv.advanceValidation()
	ts, ok = cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, uint64(101), ts, "validation must resume from 100")
}

func TestBackend_ReorgRecovery_UninitializedValidatorDoesNotSkipWindow(t *testing.T) {
	const (
		startTs     = uint64(1200)
		badTs       = uint64(1201)
		finalizedTs = uint64(1260)
	)

	mockA := newMockChainIngester()
	mockA.SetReady(true)
	mockA.SetLatestTimestamp(finalizedTs)
	validChecksum := messages.MessageChecksum{0x01}
	mockA.AddLog(1205, 20, 0, validChecksum, messages.BlockSeal{})
	mockA.SetLatestTimestamp(finalizedTs)

	// Chain B is still backfilling and contains an invalid executing message at badTs.
	mockB := newMockChainIngester()
	mockB.SetReady(false)
	mockB.AddExecMsg(IncludedMessage{
		ExecutingMessage: &messages.ExecutingMessage{
			ChainID:   eth.ChainIDFromUInt64(testChainA),
			BlockNum:  999, // Non-existent initiating log
			LogIdx:    0,
			Timestamp: 1190,
			Checksum:  messages.MessageChecksum{0xFF},
		},
		InclusionBlockNum:  11,
		InclusionTimestamp: badTs,
	})

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mockA,
		eth.ChainIDFromUInt64(testChainB): mockB,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, startTs)
	backend := NewBackend(context.Background(), BackendParams{
		Logger:         testlog.Logger(t, log.LevelCrit),
		Metrics:        metrics.NoopMetrics,
		Chains:         chains,
		CrossValidator: cv,
	})

	// Chain B is unready, so the validator stays uninitialized.
	cv.advanceValidation()
	_, ok := cv.CrossValidatedTimestamp()
	require.False(t, ok)

	// Chain A hits a reorg and recovers to finalizedTs (> startTs) while chain B is still unready.
	mockA.SetError(ErrorReorg, "reorg")
	backend.tryResolveReorgs(context.Background())
	require.Equal(t, 1, mockA.rewindToFinalizedCount)
	require.Nil(t, mockA.Error())
	_, ok = cv.CrossValidatedTimestamp()
	require.False(t, ok, "reorg recovery must not initialize/advance watermark past startTimestamp")

	// Once chain B finishes backfilling, validation initializes at startTs and catches badTs.
	mockA.SetLatestTimestamp(1300)
	mockB.SetLatestTimestamp(1300)
	mockB.SetReady(true)

	cv.advanceValidation() // Lazy init to startTs
	ts, ok := cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, startTs, ts)

	cv.advanceValidation() // Must validate badTs=1201 rather than skipping to finalizedTs+1
	require.NotNil(t, cv.Error(), "validator must catch invalid executing message at badTs")
	require.Contains(t, cv.Error().Message, "1201")
	require.True(t, backend.FailsafeEnabled())

	ts, ok = cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, startTs, ts, "watermark must not advance past failed timestamp")

	access := makeAccess(testChainA, 1205, 20, 0, validChecksum)
	exec := makeExecDescriptor(testChainB, 1250, 0)
	err := cv.ValidateAccessEntry(access, safety.CrossUnsafe, exec)
	require.ErrorIs(t, err, interop.ErrOutOfScope)
}

func TestBackend_Ready(t *testing.T) {
	// No chains = not ready
	backend := newTestBackend()
	require.False(t, backend.Ready(), "should not be ready with no chains")

	// With chains
	backend, mock := newTestBackendWithMockChain(testChainA)
	mock.SetReady(true)
	require.True(t, backend.Ready(), "should be ready when chains are ready")

	mock.SetReady(false)
	require.False(t, backend.Ready(), "should not be ready when chains are not ready")
}

func TestBackend_CheckAccessList_SupportLegacyCheckAccessListFormat(t *testing.T) {
	backend, mock := newTestBackendWithMockChain(testChainA)
	backend.legacyCheckAccessListFormat = true
	mock.SetReady(true)
	mock.SetLatestTimestamp(200)

	err := backend.CheckAccessList(context.Background(), nil, safety.LocalUnsafe, makeExecDescriptor(0, 150, 0))
	require.NoError(t, err)
}

func newTestBackendWithMockValidator(chainID uint64) (*Backend, *mockCrossValidator) {
	return newTestBackendWithMaxAccessEntries(chainID, 0)
}

func newTestBackendWithMaxAccessEntries(chainID uint64, maxAccessEntries int) (*Backend, *mockCrossValidator) {
	cv := &mockCrossValidator{}
	return NewBackend(context.Background(), BackendParams{
		Logger:           testlog.Logger(&testing.T{}, log.LevelCrit),
		Metrics:          metrics.NoopMetrics,
		Chains:           map[eth.ChainID]ChainIngester{eth.ChainIDFromUInt64(chainID): newMockChainIngester()},
		CrossValidator:   cv,
		MaxAccessEntries: maxAccessEntries,
	}), cv
}

// validAccess builds an encodable access entry on testChainA.
func validAccess(timestamp, blockNum uint64, logIdx uint32) messages.Access {
	checksum := messages.ChecksumArgs{
		BlockNumber: blockNum,
		LogIndex:    logIdx,
		Timestamp:   timestamp,
		ChainID:     eth.ChainIDFromUInt64(testChainA),
	}.Checksum()
	return makeAccess(testChainA, timestamp, blockNum, logIdx, checksum)
}

// A repeated entry must not cost a block-record read per copy.
func TestBackend_CheckAccessList_ValidatesRepeatedEntryOnce(t *testing.T) {
	backend, cv := newTestBackendWithMockValidator(testChainA)
	access := validAccess(100, 10, 0)
	accesses := make([]messages.Access, flags.DefaultMaxAccessEntries)
	for i := range accesses {
		accesses[i] = access
	}

	err := backend.CheckAccessList(context.Background(), messages.EncodeAccessList(accesses),
		safety.LocalUnsafe, makeExecDescriptor(testChainA, 150, 0))
	require.NoError(t, err)
	require.Equal(t, 1, cv.validateCalls)
}

func TestBackend_CheckAccessList_DistinctEntriesAllValidated(t *testing.T) {
	backend, cv := newTestBackendWithMockValidator(testChainA)
	accesses := []messages.Access{
		validAccess(100, 10, 0),
		validAccess(100, 10, 1),
		validAccess(100, 10, 0),
		validAccess(101, 11, 0),
	}

	err := backend.CheckAccessList(context.Background(), messages.EncodeAccessList(accesses),
		safety.LocalUnsafe, makeExecDescriptor(testChainA, 150, 0))
	require.NoError(t, err)
	require.Equal(t, 3, cv.validateCalls)
}

func TestBackend_CheckAccessList_RejectsTooManyEntriesBeforeValidating(t *testing.T) {
	backend, cv := newTestBackendWithMaxAccessEntries(testChainA, 2)
	exec := makeExecDescriptor(testChainA, 150, 0)

	atCap := []messages.Access{validAccess(100, 10, 0), validAccess(100, 10, 1)}
	require.NoError(t, backend.CheckAccessList(context.Background(), messages.EncodeAccessList(atCap), safety.LocalUnsafe, exec))
	require.Equal(t, 2, cv.validateCalls)

	cv.validateCalls = 0
	distinct := []messages.Access{atCap[0], atCap[1], validAccess(100, 10, 2)}
	err := backend.CheckAccessList(context.Background(), messages.EncodeAccessList(distinct), safety.LocalUnsafe, exec)
	require.ErrorIs(t, err, ErrTooManyAccessEntries)
	require.Equal(t, interop.GetErrorCode(errors.New("unknown")), interop.GetErrorCode(err))

	// Repeats count towards the cap: they have no use, and only inflate the request.
	repeated := []messages.Access{validAccess(100, 10, 0), validAccess(100, 10, 0), validAccess(100, 10, 0)}
	err = backend.CheckAccessList(context.Background(), messages.EncodeAccessList(repeated), safety.LocalUnsafe, exec)
	require.ErrorIs(t, err, ErrTooManyAccessEntries)
	require.Zero(t, cv.validateCalls)
}

func TestBackend_DefaultsMaxAccessEntries(t *testing.T) {
	backend, _ := newTestBackendWithMockValidator(testChainA)
	require.Equal(t, flags.DefaultMaxAccessEntries, backend.maxAccessEntries)
}

// The caller (op-reth) gives up after a timeout; the filter must stop working for it too.
func TestBackend_CheckAccessList_StopsWhenContextCancelled(t *testing.T) {
	backend, cv := newTestBackendWithMockValidator(testChainA)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	cv.onValidate = cancel
	accesses := []messages.Access{
		validAccess(100, 10, 0),
		validAccess(100, 10, 1),
		validAccess(100, 10, 2),
	}

	err := backend.CheckAccessList(ctx, messages.EncodeAccessList(accesses),
		safety.LocalUnsafe, makeExecDescriptor(testChainA, 150, 0))
	require.ErrorIs(t, err, context.Canceled)
	require.Equal(t, 1, cv.validateCalls)
}

// checkMetrics records the outcome metrics of CheckAccessList.
type checkMetrics struct {
	metrics.Metricer
	checks     []bool
	rejections []string
	cancelled  int
}

func (m *checkMetrics) RecordCheckAccessList(success bool) { m.checks = append(m.checks, success) }
func (m *checkMetrics) RecordCheckAccessListRejection(r string) {
	m.rejections = append(m.rejections, r)
}
func (m *checkMetrics) RecordCheckAccessListCancelled()         { m.cancelled++ }
func (m *checkMetrics) RecordCheckAccessListDuration(_ float64) {}

// A request the caller gave up on got no answer, so it is neither a failed check nor a rejection.
func TestBackend_CheckAccessList_CancellationIsNotAFailedCheck(t *testing.T) {
	m := &checkMetrics{Metricer: metrics.NoopMetrics}
	cv := &mockCrossValidator{}
	backend := NewBackend(context.Background(), BackendParams{
		Logger:         testlog.Logger(&testing.T{}, log.LevelCrit),
		Metrics:        m,
		Chains:         map[eth.ChainID]ChainIngester{eth.ChainIDFromUInt64(testChainA): newMockChainIngester()},
		CrossValidator: cv,
	})
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	cv.onValidate = cancel
	accesses := []messages.Access{validAccess(100, 10, 0), validAccess(100, 10, 1)}

	err := backend.CheckAccessList(ctx, messages.EncodeAccessList(accesses),
		safety.LocalUnsafe, makeExecDescriptor(testChainA, 150, 0))

	require.ErrorIs(t, err, context.Canceled)
	require.Empty(t, m.checks)
	require.Empty(t, m.rejections)
	require.Equal(t, 1, m.cancelled)
}

// =============================================================================
// Failsafe reason logging
// =============================================================================

func TestFailsafeReasonDetail(t *testing.T) {
	chain900 := eth.ChainIDFromUInt64(900)
	chain1000 := eth.ChainIDFromUInt64(1000)

	tests := []struct {
		name      string
		manual    bool
		chainErrs map[eth.ChainID]*IngesterError
		cvErr     *ValidatorError
		want      string
	}{
		{
			name: "none active",
			want: failsafeReasonNone,
		},
		{
			name:   "manual only",
			manual: true,
			want:   "manual override",
		},
		{
			name:      "chain error includes reason and message",
			chainErrs: map[eth.ChainID]*IngesterError{chain900: {Reason: ErrorReorg, Message: "parent hash mismatch at block 175901"}},
			want:      "chain[900] reorg: parent hash mismatch at block 175901",
		},
		{
			name:  "cross-validation includes message",
			cvErr: &ValidatorError{Message: "invalid executing message at ts 42"},
			want:  "cross-validation: invalid executing message at ts 42",
		},
		{
			name:      "combined sources joined with semicolons",
			manual:    true,
			chainErrs: map[eth.ChainID]*IngesterError{chain900: {Reason: ErrorConflict, Message: "db conflict"}},
			cvErr:     &ValidatorError{Message: "validation failed"},
			want:      "manual override; chain[900] conflict: db conflict; cross-validation: validation failed",
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			require.Equal(t, tt.want, failsafeReasonDetail(tt.manual, tt.chainErrs, tt.cvErr))
		})
	}

	t.Run("chains ordered numerically not lexicographically", func(t *testing.T) {
		errs := map[eth.ChainID]*IngesterError{
			chain1000: {Reason: ErrorReorg, Message: "r1000"},
			chain900:  {Reason: ErrorReorg, Message: "r900"},
		}
		got := failsafeReasonDetail(false, errs, nil)
		require.Less(t, strings.Index(got, "chain[900]"), strings.Index(got, "chain[1000]"),
			"chains must be ordered numerically, got %q", got)
	})
}

func TestBackend_FailsafeHeartbeat_LogsReasonWhileActive(t *testing.T) {
	logger, logs := testlog.CaptureLogger(t, log.LevelInfo)
	mock := newMockChainIngester()
	b := NewBackend(context.Background(), BackendParams{
		Logger:         logger,
		Metrics:        metrics.NoopMetrics,
		Chains:         map[eth.ChainID]ChainIngester{eth.ChainIDFromUInt64(testChainA): mock},
		CrossValidator: &mockCrossValidator{},
	})

	const heartbeatMsg = "Failsafe still active"

	// Not in failsafe -> heartbeat is silent.
	b.logFailsafeIfActive()
	require.Nil(t, logs.FindLog(testlog.NewMessageFilter(heartbeatMsg)),
		"heartbeat must not log when failsafe is inactive")

	// In failsafe -> heartbeat logs the reason and the underlying "why" at Warn.
	mock.SetError(ErrorReorg, "parent hash mismatch at block 175901")
	b.logFailsafeIfActive()
	rec := logs.FindLog(testlog.NewMessageFilter(heartbeatMsg), testlog.NewLevelFilter(slog.LevelWarn))
	require.NotNil(t, rec, "heartbeat must log at Warn while failsafe is active")
	require.Contains(t, rec.AttrValue("reasons"), "reorg")
	require.Contains(t, rec.AttrValue("detail"), "parent hash mismatch at block 175901")

	// Cleared -> heartbeat goes silent again.
	logs.Clear()
	mock.ClearError()
	b.logFailsafeIfActive()
	require.Nil(t, logs.FindLog(testlog.NewMessageFilter(heartbeatMsg)),
		"heartbeat must stop once failsafe clears")
}

func TestBackend_FailsafeLogInterval_Configured(t *testing.T) {
	newBackend := func(interval time.Duration) *Backend {
		return NewBackend(context.Background(), BackendParams{
			Logger:              testlog.Logger(t, log.LevelError),
			Metrics:             metrics.NoopMetrics,
			Chains:              map[eth.ChainID]ChainIngester{},
			CrossValidator:      &mockCrossValidator{},
			FailsafeLogInterval: interval,
		})
	}

	// Configured interval is honored.
	require.Equal(t, 15*time.Second, newBackend(15*time.Second).failsafeLogInterval)

	// Unset (zero) falls back to the default — guards against time.NewTicker(0) panicking.
	require.Equal(t, defaultFailsafeLogInterval, newBackend(0).failsafeLogInterval)
}

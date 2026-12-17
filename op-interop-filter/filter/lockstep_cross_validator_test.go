package filter

import (
	"context"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-interop-filter/metrics"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/testlog"

	"github.com/ethereum-optimism/optimism/op-core/interop"
	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
	safety "github.com/ethereum-optimism/optimism/op-service/eth/safety"
	"github.com/ethereum-optimism/optimism/op-service/log"
)

// Note: Test helpers (newTestCrossValidator, makeAccess, makeExecDescriptor) and
// constants (testExpiryWindow, testChainA) are defined in backend_test.go

// =============================================================================
// Timeout Expiry Tests
// =============================================================================

func TestCrossValidator_TimeoutExceedsExpiry(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(200)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	access := makeAccess(testChainA, 100, 10, 0, checksum)
	// init=100, expiry=100, so expiresAt=200
	// exec=150, timeout=51, so maxExecTs=201
	// 200 < 201, so should fail
	exec := makeExecDescriptor(testChainA, 150, 51)

	err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrConflict)
	require.Contains(t, err.Error(), "expire before timeout")
}

// =============================================================================
// CrossUnsafe Timestamp Tests
// =============================================================================

func TestCrossValidator_CrossUnsafe_Boundary(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.AddLog(101, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(100)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Trigger initialization (sets crossValidatedTs=100)
	cv.advanceValidation()

	// At boundary: access at timestamp 100 == crossValidatedTs=100 should pass
	access := makeAccess(testChainA, 100, 10, 0, checksum)
	exec := makeExecDescriptor(testChainA, 150, 0)
	err := cv.ValidateAccessEntry(access, safety.CrossUnsafe, exec)
	require.NoError(t, err)

	// Beyond boundary: access at timestamp 101 > crossValidatedTs=100 should fail
	access = makeAccess(testChainA, 101, 10, 0, checksum)
	err = cv.ValidateAccessEntry(access, safety.CrossUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrOutOfScope)
}

func TestCrossValidator_CrossUnsafe_NotYetValidated(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(100)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// No validation pass has run yet, so there is no cross-validated timestamp
	access := makeAccess(testChainA, 100, 10, 0, checksum)
	exec := makeExecDescriptor(testChainA, 150, 0)
	err := cv.ValidateAccessEntry(access, safety.CrossUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrOutOfScope)
	require.Contains(t, err.Error(), "cross-validated timestamp not available")
}

// =============================================================================
// Unknown Chain Tests
// =============================================================================

func TestCrossValidator_KnownChain(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(200)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	access := makeAccess(testChainA, 100, 10, 0, checksum)
	exec := makeExecDescriptor(testChainA, 150, 0)

	err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
	require.NoError(t, err)
}

func TestCrossValidator_UnknownChain(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetLatestTimestamp(200)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Access from chain 902 which is not registered
	unknownChainID := uint64(902)
	access := makeAccess(unknownChainID, 100, 10, 0, messages.MessageChecksum{0x01})
	exec := makeExecDescriptor(testChainA, 150, 0)

	err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrUnknownChain)
}

func TestCrossValidator_InitiatingMessageNotFound(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetLatestTimestamp(200)
	// Don't add any logs - the initiating message won't exist

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Valid chain, valid timing, but log doesn't exist
	access := makeAccess(testChainA, 100, 10, 0, messages.MessageChecksum{0x01})
	exec := makeExecDescriptor(testChainA, 150, 0)

	err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrConflict)
}

// TestCrossValidator_UsesSourceChainLagoonActivation checks the initiating message
// against the activation of the chain that holds it. The source chain and the
// destination chain activate Lagoon at different timestamps. A check against the
// destination chain gives the wrong result in every subtest.
func TestCrossValidator_UsesSourceChainLagoonActivation(t *testing.T) {
	checksum := messages.MessageChecksum{0x01}
	const (
		preActivationTs  = uint64(102)
		postActivationTs = uint64(104)
		inclusionTs      = uint64(106)
	)

	// The source chain accepts initiating messages from postActivationTs onwards.
	// The destination chain accepts none of the timestamps in this test.
	newChains := func() (*mockChainIngester, *mockChainIngester, map[eth.ChainID]ChainIngester) {
		source := newMockChainIngester()
		source.SetFirstValidInitiatingTimestamp(postActivationTs)
		source.AddLog(preActivationTs, 10, 0, checksum, messages.BlockSeal{})
		source.AddLog(postActivationTs, 11, 0, checksum, messages.BlockSeal{})
		source.SetLatestTimestamp(110)

		destination := newMockChainIngester()
		destination.SetFirstValidInitiatingTimestamp(1000)
		destination.SetLatestTimestamp(110)

		return source, destination, map[eth.ChainID]ChainIngester{
			eth.ChainIDFromUInt64(testChainA): source,
			eth.ChainIDFromUInt64(testChainB): destination,
		}
	}

	addExecMsg := func(destination *mockChainIngester, initTs uint64, blockNum uint64) {
		destination.AddExecMsg(IncludedMessage{
			ExecutingMessage: &messages.ExecutingMessage{
				ChainID:   eth.ChainIDFromUInt64(testChainA),
				BlockNum:  blockNum,
				LogIdx:    0,
				Timestamp: initTs,
				Checksum:  checksum,
			},
			InclusionBlockNum:  20,
			InclusionTimestamp: inclusionTs,
		})
		destination.SetLatestTimestamp(110)
	}

	t.Run("access list rejects source message from the activation block", func(t *testing.T) {
		_, _, chains := newChains()
		cv := newTestCrossValidator(chains, testExpiryWindow, 105)

		access := makeAccess(testChainA, preActivationTs, 10, 0, checksum)
		exec := makeExecDescriptor(testChainB, inclusionTs, 0)

		err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
		require.ErrorIs(t, err, interop.ErrConflict)
		require.ErrorContains(t, err, "Lagoon activation")
		require.ErrorContains(t, err, eth.ChainIDFromUInt64(testChainA).String())
	})

	t.Run("access list accepts source message the destination chain predates", func(t *testing.T) {
		_, _, chains := newChains()
		cv := newTestCrossValidator(chains, testExpiryWindow, 105)

		access := makeAccess(testChainA, postActivationTs, 11, 0, checksum)
		exec := makeExecDescriptor(testChainB, inclusionTs, 0)

		require.NoError(t, cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec))
	})

	t.Run("background validation rejects source message from the activation block", func(t *testing.T) {
		_, destination, chains := newChains()
		addExecMsg(destination, preActivationTs, 10)
		cv := newTestCrossValidator(chains, testExpiryWindow, 105)

		cv.advanceValidation() // Initialise at timestamp 105
		cv.advanceValidation() // Validate the executing message included at timestamp 106

		require.NotNil(t, cv.Error())
		require.Contains(t, cv.Error().Message, "Lagoon activation")
		require.Contains(t, cv.Error().Message, eth.ChainIDFromUInt64(testChainA).String())

		ts, ok := cv.CrossValidatedTimestamp()
		require.True(t, ok)
		require.Equal(t, uint64(105), ts)
	})

	t.Run("background validation accepts source message the destination chain predates", func(t *testing.T) {
		_, destination, chains := newChains()
		addExecMsg(destination, postActivationTs, 11)
		cv := newTestCrossValidator(chains, testExpiryWindow, 105)

		cv.advanceValidation() // Initialise at timestamp 105
		cv.advanceValidation() // Validate the executing message included at timestamp 106

		require.Nil(t, cv.Error())

		ts, ok := cv.CrossValidatedTimestamp()
		require.True(t, ok)
		require.Equal(t, uint64(110), ts)
	})
}

// =============================================================================
// Validation Failure Propagation Test
// =============================================================================

func TestCrossValidator_ValidationFailureSetsError(t *testing.T) {
	// Setup two chains
	mockA := newMockChainIngester()
	mockB := newMockChainIngester()

	checksumA := messages.MessageChecksum{0x01}

	// Add valid log on chain A
	mockA.AddLog(100, 10, 0, checksumA, messages.BlockSeal{})
	mockA.SetLatestTimestamp(101)

	// Add INVALID executing message on chain B that references a non-existent log
	mockB.AddExecMsg(IncludedMessage{
		ExecutingMessage: &messages.ExecutingMessage{
			ChainID:   eth.ChainIDFromUInt64(testChainA), // References chain A
			BlockNum:  999,                               // Non-existent block
			LogIdx:    0,
			Timestamp: 50,                             // Init timestamp
			Checksum:  messages.MessageChecksum{0xFF}, // Non-existent checksum
		},
		InclusionBlockNum:  11,
		InclusionTimestamp: 101,
	})
	mockB.SetLatestTimestamp(101)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA):     mockA,
		eth.ChainIDFromUInt64(testChainA + 1): mockB,
	}

	cv := NewLockstepCrossValidator(
		context.Background(),
		testlog.Logger(t, log.LevelCrit),
		metrics.NoopMetrics,
		testExpiryWindow,
		101,              // startTimestamp - matches what chains report
		time.Millisecond, // Short interval for test
		chains,
	)

	// Both chains should have no errors initially
	require.Nil(t, mockA.Error())
	require.Nil(t, mockB.Error())

	// First call triggers initialization (sets crossValidatedTs to minIngestedTs=101)
	cv.advanceValidation()

	// Simulate chains ingesting one more block (timestamp 102)
	mockA.SetLatestTimestamp(102)
	mockB.SetLatestTimestamp(102)

	// Update the invalid exec msg to have inclusionTimestamp=102
	mockB.ClearExecMsgs()
	mockB.AddExecMsg(IncludedMessage{
		ExecutingMessage: &messages.ExecutingMessage{
			ChainID:   eth.ChainIDFromUInt64(testChainA),
			BlockNum:  999,
			LogIdx:    0,
			Timestamp: 50,
			Checksum:  messages.MessageChecksum{0xFF},
		},
		InclusionBlockNum:  12,
		InclusionTimestamp: 102,
	})

	// This will try to validate timestamp 102, which will fail
	cv.advanceValidation()

	// Chain ingesters should NOT have errors - validation errors are tracked by cross-validator
	require.Nil(t, mockA.Error(), "chain ingesters should not have validation errors")
	require.Nil(t, mockB.Error(), "chain ingesters should not have validation errors")

	// Cross-validator should have an error
	require.NotNil(t, cv.Error(), "cross-validator should have error after validation failure")
	require.Contains(t, cv.Error().Message, "validation failed")

	// Cross-validated timestamp should NOT have advanced past 101
	ts, ok := cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, uint64(101), ts, "cross-validated timestamp should not advance after failure")
}

func TestCrossValidator_StartTimestampZeroStillAdvances(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetLatestTimestamp(1)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 0)

	// First advancement initializes the validator at timestamp 0.
	cv.advanceValidation()

	ts, ok := cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, uint64(0), ts)

	// Second advancement should move past 0 once chains have ingested timestamp 1.
	cv.advanceValidation()

	ts, ok = cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, uint64(1), ts)
}

// =============================================================================
// ValidateAccessEntry Timestamp Ingestion Tests
// =============================================================================

func TestValidateAccessEntry_TimestampNotIngested(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(100) // Only ingested up to 100

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Access at timestamp 150, but we've only ingested up to 100
	access := makeAccess(testChainA, 150, 10, 0, checksum)
	exec := makeExecDescriptor(testChainA, 200, 0)

	err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrOutOfScope)
	require.Contains(t, err.Error(), "not yet ingested")
}

func TestValidateAccessEntry_InitNotBeforeExec_BeforeIngestionGate(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(100) // Only ingested up to 100

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Access at timestamp 152 is not ingested yet, but it is also at/after the exec
	// timestamp, which is invalid regardless of ingestion progress (Rule 1).
	// The definitive ErrConflict must win over the ErrOutOfScope of the ingestion gate.
	for _, execTs := range []uint64{152, 150} {
		access := makeAccess(testChainA, 152, 10, 0, checksum)
		exec := makeExecDescriptor(testChainA, execTs, 0)

		err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
		require.Error(t, err)
		require.ErrorIs(t, err, interop.ErrConflict)
		require.NotErrorIs(t, err, interop.ErrOutOfScope)
		require.Contains(t, err.Error(), "not before inclusion")
	}
}

func TestValidateAccessEntry_InitNotBeforeExec_BeforeCrossUnsafeGate(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(100)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// No validation pass has run yet, so there is no cross-validated timestamp, but
	// init == exec is invalid regardless and must not be reported as ErrOutOfScope.
	access := makeAccess(testChainA, 100, 10, 0, checksum)
	exec := makeExecDescriptor(testChainA, 100, 0)

	err := cv.ValidateAccessEntry(access, safety.CrossUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrConflict)
	require.NotErrorIs(t, err, interop.ErrOutOfScope)
	require.Contains(t, err.Error(), "not before inclusion")
}

// =============================================================================
// validateExecutingMessage Timing Tests
// =============================================================================

func TestValidateExecMsg_InitBeforeInclusion(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(200)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Init timestamp = 100, Inclusion timestamp = 100 (equal, not before)
	access := makeAccess(testChainA, 100, 10, 0, checksum)
	exec := makeExecDescriptor(testChainA, 100, 0) // Same as init timestamp

	err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrConflict)
	require.Contains(t, err.Error(), "not before inclusion")
}

func TestValidateExecMsg_MessageExpired(t *testing.T) {
	mock := newMockChainIngester()
	checksum := messages.MessageChecksum{0x01}
	mock.AddLog(100, 10, 0, checksum, messages.BlockSeal{})
	mock.SetLatestTimestamp(300)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100) // expiry window = 100

	// Init timestamp = 100, expiry = 100, so expires at 200
	// Inclusion at 250 - message has expired
	access := makeAccess(testChainA, 100, 10, 0, checksum)
	exec := makeExecDescriptor(testChainA, 250, 0)

	err := cv.ValidateAccessEntry(access, safety.LocalUnsafe, exec)
	require.Error(t, err)
	require.ErrorIs(t, err, interop.ErrConflict)
	require.Contains(t, err.Error(), "expired")
}

// =============================================================================
// advanceValidation Tests
// =============================================================================

func TestAdvanceValidation_WaitsForChainsReady(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetReady(false) // Not ready
	mock.SetLatestTimestamp(100)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Should not initialize when chains not ready
	cv.advanceValidation()
	_, ok := cv.CrossValidatedTimestamp()
	require.False(t, ok, "should not initialize when chains not ready")

	// Once ready, should initialize
	mock.SetReady(true)
	cv.advanceValidation()
	ts, ok := cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, uint64(100), ts)
}

func TestAdvanceValidation_InitializesToStartTimestamp(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetReady(true)
	mock.SetLatestTimestamp(150) // Chains have ingested up to 150

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100) // startTimestamp = 100

	// Before first advance, no cross-validated timestamp
	_, ok := cv.CrossValidatedTimestamp()
	require.False(t, ok)

	// First advance initializes to startTimestamp
	cv.advanceValidation()
	ts, ok := cv.CrossValidatedTimestamp()
	require.True(t, ok)
	require.Equal(t, uint64(100), ts, "should initialize to startTimestamp")
}

func TestAdvanceValidation_AdvancesTimestamp(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetReady(true)
	mock.SetLatestTimestamp(100)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA): mock,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Initialize
	cv.advanceValidation()
	ts, _ := cv.CrossValidatedTimestamp()
	require.Equal(t, uint64(100), ts)

	// Advance chain
	mock.SetLatestTimestamp(103)

	// Should advance to 103 (validates 101, 102, 103)
	cv.advanceValidation()
	ts, _ = cv.CrossValidatedTimestamp()
	require.Equal(t, uint64(103), ts)
}

// validatedTsMetrics records the last reported cross-validated timestamp.
type validatedTsMetrics struct {
	metrics.Metricer
	ts uint64
}

func (m *validatedTsMetrics) RecordCrossUnsafeValidatedTimestamp(timestamp uint64) {
	m.ts = timestamp
}

func TestAdvanceValidation_RecordsTimestampMetric(t *testing.T) {
	mock := newMockChainIngester()
	mock.SetReady(true)
	mock.SetLatestTimestamp(100)

	m := &validatedTsMetrics{Metricer: metrics.NoopMetrics}
	cv := NewLockstepCrossValidator(
		context.Background(),
		testlog.Logger(t, log.LevelCrit),
		m,
		testExpiryWindow,
		100,
		time.Hour,
		map[eth.ChainID]ChainIngester{eth.ChainIDFromUInt64(testChainA): mock},
	)

	cv.advanceValidation()
	require.Equal(t, uint64(100), m.ts, "initialization is reported")

	mock.SetLatestTimestamp(103)
	cv.advanceValidation()
	require.Equal(t, uint64(103), m.ts, "advance is reported")

	cv.ResetCrossValidatedTimestamp(101)
	require.Equal(t, uint64(101), m.ts, "rewind is reported")
}

func TestAdvanceValidation_StopsAtMinIngested(t *testing.T) {
	mockA := newMockChainIngester()
	mockB := newMockChainIngester()
	mockA.SetReady(true)
	mockB.SetReady(true)
	mockA.SetLatestTimestamp(100)
	mockB.SetLatestTimestamp(100)

	chains := map[eth.ChainID]ChainIngester{
		eth.ChainIDFromUInt64(testChainA):     mockA,
		eth.ChainIDFromUInt64(testChainA + 1): mockB,
	}
	cv := newTestCrossValidator(chains, testExpiryWindow, 100)

	// Initialize
	cv.advanceValidation()
	ts, _ := cv.CrossValidatedTimestamp()
	require.Equal(t, uint64(100), ts)

	// Only chain A advances
	mockA.SetLatestTimestamp(105)
	// Chain B stays at 100

	// Should not advance past 100 (min of both chains)
	cv.advanceValidation()
	ts, _ = cv.CrossValidatedTimestamp()
	require.Equal(t, uint64(100), ts, "should not advance past slow chain")
}

// =============================================================================
// validateMessageTiming Tests
// =============================================================================

func TestValidateMessageTiming(t *testing.T) {
	tests := []struct {
		name                string
		initTimestamp       uint64
		inclusionTimestamp  uint64
		messageExpiryWindow uint64
		timeout             uint64
		execTimestamp       uint64
		wantErr             bool
		errContains         string
	}{
		{
			name:                "valid: basic case without timeout",
			initTimestamp:       100,
			inclusionTimestamp:  150,
			messageExpiryWindow: 100,
			timeout:             0,
			execTimestamp:       0,
			wantErr:             false,
		},
		{
			name:                "valid: message expires exactly at inclusion",
			initTimestamp:       100,
			inclusionTimestamp:  200,
			messageExpiryWindow: 100, // expiresAt = 200
			timeout:             0,
			execTimestamp:       0,
			wantErr:             false,
		},
		{
			name:                "valid: with timeout, message expires after deadline",
			initTimestamp:       100,
			inclusionTimestamp:  150,
			messageExpiryWindow: 100, // expiresAt = 200
			timeout:             40,  // maxExecTs = 150 + 40 = 190
			execTimestamp:       150, // 200 >= 190, valid
			wantErr:             false,
		},
		{
			name:                "invalid: init timestamp equals inclusion",
			initTimestamp:       100,
			inclusionTimestamp:  100,
			messageExpiryWindow: 100,
			timeout:             0,
			execTimestamp:       0,
			wantErr:             true,
			errContains:         "not before inclusion",
		},
		{
			name:                "invalid: init timestamp after inclusion",
			initTimestamp:       150,
			inclusionTimestamp:  100,
			messageExpiryWindow: 100,
			timeout:             0,
			execTimestamp:       0,
			wantErr:             true,
			errContains:         "not before inclusion",
		},
		{
			name:                "valid: timestamps near max uint64",
			initTimestamp:       ^uint64(0) - 10, // near max uint64
			inclusionTimestamp:  ^uint64(0),
			messageExpiryWindow: 100, // age is 10, well inside the window
			timeout:             0,
			execTimestamp:       0,
			wantErr:             false,
		},
		{
			name:                "invalid: message expired at inclusion",
			initTimestamp:       100,
			inclusionTimestamp:  250,
			messageExpiryWindow: 100, // expiresAt = 200 < 250
			timeout:             0,
			execTimestamp:       0,
			wantErr:             true,
			errContains:         "expired",
		},
		{
			name:                "invalid: already past the window at execution",
			initTimestamp:       100,
			inclusionTimestamp:  150,
			messageExpiryWindow: 100,
			timeout:             ^uint64(0),      // max uint64
			execTimestamp:       ^uint64(0) - 10, // age at execution already past the window
			wantErr:             true,
			errContains:         "expire before timeout",
		},
		{
			name:                "invalid: expires before timeout deadline",
			initTimestamp:       100,
			inclusionTimestamp:  150,
			messageExpiryWindow: 100, // expiresAt = 200
			timeout:             51,  // maxExecTs = 150 + 51 = 201
			execTimestamp:       150, // 200 < 201, invalid
			wantErr:             true,
			errContains:         "expire before timeout",
		},
		{
			name:                "valid: expires exactly at timeout deadline",
			initTimestamp:       100,
			inclusionTimestamp:  150,
			messageExpiryWindow: 100, // expiresAt = 200
			timeout:             50,  // maxExecTs = 150 + 50 = 200
			execTimestamp:       150, // 200 >= 200, valid (equal is ok)
			wantErr:             false,
		},
		{
			name:                "valid: timestamps near max uint64 with timeout",
			initTimestamp:       ^uint64(0) - 5,
			inclusionTimestamp:  ^uint64(0),
			messageExpiryWindow: 100,
			timeout:             10, // fits in the remaining lifetime
			execTimestamp:       ^uint64(0) - 5,
			wantErr:             false,
		},
		{
			name:                "invalid: one second past the expiry window",
			initTimestamp:       100,
			inclusionTimestamp:  201,
			messageExpiryWindow: 100,
			timeout:             0,
			execTimestamp:       0,
			wantErr:             true,
			errContains:         "expired",
		},
		{
			name:                "invalid: exec timestamp before initiating message",
			initTimestamp:       100,
			inclusionTimestamp:  150,
			messageExpiryWindow: 100,
			timeout:             50,
			execTimestamp:       99,
			wantErr:             true,
			errContains:         "before initiating message timestamp",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := validateMessageTiming(
				newMockChainIngester(),
				eth.ChainIDFromUInt64(testChainA),
				tt.initTimestamp,
				tt.inclusionTimestamp,
				tt.messageExpiryWindow,
				tt.timeout,
				tt.execTimestamp,
			)
			if tt.wantErr {
				require.Error(t, err)
				require.Contains(t, err.Error(), tt.errContains)
				require.ErrorIs(t, err, interop.ErrConflict)
			} else {
				require.NoError(t, err)
			}
		})
	}
}

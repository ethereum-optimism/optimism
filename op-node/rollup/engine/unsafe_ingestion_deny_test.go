package engine

import (
	"context"
	"errors"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-node/metrics"
	"github.com/ethereum-optimism/optimism/op-node/rollup"
	"github.com/ethereum-optimism/optimism/op-node/rollup/derive"
	"github.com/ethereum-optimism/optimism/op-node/rollup/sync"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
	"github.com/ethereum-optimism/optimism/op-service/testutils"
	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/common"
)

// Tests for invalidation-recovery gating in insertUnsafePayload: while any
// denied height is above the finalized head, all unsafe payloads are dropped
// and the chain advances via derivation only.

func newUnsafeIngestionEC(t *testing.T, cfg *rollup.Config, engine *testutils.MockEngine, sa rollup.SuperAuthority, emitter *testutils.MockEmitter, unsafeHead eth.L2BlockRef) *EngineController {
	t.Helper()
	ec := NewEngineController(
		context.Background(),
		engine,
		testlog.Logger(t, 0),
		metrics.NoopMetrics,
		cfg,
		&sync.Config{SyncMode: sync.CLSync},
		&testutils.MockL1Source{},
		emitter,
		sa,
	)
	ec.SetUnsafeHead(unsafeHead)
	ec.SetLocalSafeHead(unsafeHead)
	ec.SetFinalizedHead(unsafeHead)
	return ec
}

// expectGapFillSyncing sets up the stock gap-fill interaction: NewPayload then
// an FCU that kicks the EL into sync, both answering SYNCING.
func expectGapFillSyncing(engine *testutils.MockEngine, payload *eth.ExecutionPayloadEnvelope, ref eth.L2BlockRef, safeHash, finalizedHash common.Hash) {
	engine.ExpectNewPayload(payload.ExecutionPayload, nil, &eth.PayloadStatusV1{Status: eth.ExecutionSyncing}, nil)
	engine.ExpectForkchoiceUpdate(&eth.ForkchoiceState{
		HeadBlockHash:      ref.Hash,
		SafeBlockHash:      safeHash,
		FinalizedBlockHash: finalizedHash,
	}, nil, &eth.ForkchoiceUpdatedResult{
		PayloadStatus: eth.PayloadStatusV1{Status: eth.ExecutionSyncing},
	}, nil)
}

func gapPayload(refA0 eth.L2BlockRef, cfg *rollup.Config) (*eth.ExecutionPayloadEnvelope, eth.L2BlockRef) {
	ref5 := eth.L2BlockRef{
		Hash:       common.Hash{0x05},
		Number:     refA0.Number + 5,
		ParentHash: common.Hash{0x04},
		Time:       refA0.Time + 5*cfg.BlockTime,
	}
	payload5 := &eth.ExecutionPayloadEnvelope{ExecutionPayload: &eth.ExecutionPayload{
		ParentHash:  ref5.ParentHash,
		BlockNumber: eth.Uint64Quantity(ref5.Number),
		Timestamp:   eth.Uint64Quantity(ref5.Time),
		BlockHash:   ref5.Hash,
	}}
	return payload5, ref5
}

func TestInsertUnsafePayloadDroppedDuringRecovery(t *testing.T) {
	cfg, refA0, refA1, payloadA1 := buildSimpleCfgAndPayload(t)
	engine := &testutils.MockEngine{}
	emitter := &testutils.MockEmitter{}
	sa := newMockSuperAuthority()
	// A denied height above finalized (0) puts the controller in recovery.
	sa.denyBlock(2, common.Hash{0xba, 0xd0})

	ec := newUnsafeIngestionEC(t, cfg, engine, sa, emitter, refA0)

	// Every unsafe payload is dropped without engine interaction — even a
	// contiguous extension of the current head.
	require.NoError(t, ec.InsertUnsafePayload(context.Background(), payloadA1, refA1))
	require.Equal(t, refA0, ec.UnsafeL2Head(), "unsafe head must not advance during recovery")

	// A far-ahead gap payload (the EL-sync trigger) is dropped too.
	payload5, ref5 := gapPayload(refA0, cfg)
	require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload5, ref5))
	require.Equal(t, refA0, ec.UnsafeL2Head(), "unsafe head must not advance during recovery")

	engine.AssertExpectations(t)
	emitter.AssertExpectations(t)
}

func TestAddUnsafePayloadNotQueuedDuringRecovery(t *testing.T) {
	cfg, refA0, _, payloadA1 := buildSimpleCfgAndPayload(t)
	emitter := &testutils.MockEmitter{}
	sa := newMockSuperAuthority()
	sa.denyBlock(2, common.Hash{0xba, 0xd0})

	ec := newUnsafeIngestionEC(t, cfg, &testutils.MockEngine{}, sa, emitter, refA0)

	// A gated payload must not even enter the queue — a queued denied-branch
	// payload would be gap-filled into the engine once the window closes.
	ec.AddUnsafePayload(context.Background(), payloadA1)
	payload, _ := ec.PeekUnsafePayload()
	require.Nil(t, payload, "payload must not be queued during recovery")

	emitter.AssertExpectations(t)
}

// A payload queued before the invalidation must not survive the recovery
// window: an invalidation rewind leaves the queue holding denied-branch
// payloads far ahead of the new unsafe head, which
// DropInapplicableUnsafePayloads never removes. The driver's gap ticker peeks
// (never pops) such an entry, so without the drain in insertUnsafePayload it
// would be gap-filled into the engine on the first tick after the gate lifts.
func TestQueuedPayloadDrainedDuringRecovery(t *testing.T) {
	cfg, refA0, _, _ := buildSimpleCfgAndPayload(t)
	engine := &testutils.MockEngine{}
	emitter := &testutils.MockEmitter{}
	sa := newMockSuperAuthority()

	ec := newUnsafeIngestionEC(t, cfg, engine, sa, emitter, refA0)

	// Pre-invalidation: the payload is accepted into the queue as normal.
	payload5, ref5 := gapPayload(refA0, cfg)
	emitter.ExpectOnceType("ForkchoiceUpdateEvent")
	ec.AddUnsafePayload(context.Background(), payload5)
	require.Equal(t, payload5, ec.unsafePayloads.Peek(), "payload must be queued before the invalidation")

	// The invalidation lands, and the driver's gap ticker re-inserts the peeked
	// payload. It is dropped, and the queue is drained with it.
	sa.denyBlock(2, common.Hash{0xba, 0xd0})
	require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload5, ref5))
	require.Equal(t, refA0, ec.UnsafeL2Head(), "unsafe head must not advance during recovery")
	require.Zero(t, ec.unsafePayloads.Len(), "pre-invalidation payload must not survive the recovery window")

	// Finality passes the denied height and the gate lifts. Nothing is left in
	// the queue for the gap ticker to feed the engine.
	ec.SetFinalizedHead(eth.L2BlockRef{
		Hash:   common.Hash{0x02},
		Number: 2,
		Time:   refA0.Time + 2*cfg.BlockTime,
	})
	require.Zero(t, ec.unsafePayloads.Len(), "queue must still be empty once the gate lifts")

	engine.AssertExpectations(t)
	emitter.AssertExpectations(t)
}

// A deny-list read error fails open: wedging unsafe ingestion on a transient DB
// fault is worse than looping invalidation until it heals.
func TestUnsafeDenyGatingFailsOpenOnReadError(t *testing.T) {
	cfg, refA0, _, _ := buildSimpleCfgAndPayload(t)
	engine := &testutils.MockEngine{}
	emitter := &testutils.MockEmitter{}
	sa := newMockSuperAuthority()
	sa.denyBlock(2, common.Hash{0xba, 0xd0})
	sa.maxDeniedHeightErr = errors.New("denylist read failed")

	ec := newUnsafeIngestionEC(t, cfg, engine, sa, emitter, refA0)

	payload5, ref5 := gapPayload(refA0, cfg)
	expectGapFillSyncing(engine, payload5, ref5, refA0.Hash, refA0.Hash)

	err := ec.InsertUnsafePayload(context.Background(), payload5, ref5)
	require.ErrorIs(t, err, derive.ErrTemporary, "ingestion proceeds when the deny-list read fails")

	engine.AssertExpectations(t)
	emitter.AssertExpectations(t)
}

func TestInsertUnsafePayloadProceedsWithoutDenials(t *testing.T) {
	cfg, refA0, _, _ := buildSimpleCfgAndPayload(t)
	engine := &testutils.MockEngine{}
	emitter := &testutils.MockEmitter{}
	sa := newMockSuperAuthority()

	ec := newUnsafeIngestionEC(t, cfg, engine, sa, emitter, refA0)

	// With an empty deny list, the normal gap-fill path runs. SYNCING on the
	// FCU stays a temporary error in CLSync mode.
	payload5, ref5 := gapPayload(refA0, cfg)
	expectGapFillSyncing(engine, payload5, ref5, refA0.Hash, refA0.Hash)

	err := ec.InsertUnsafePayload(context.Background(), payload5, ref5)
	require.ErrorIs(t, err, derive.ErrTemporary)

	engine.AssertExpectations(t)
	emitter.AssertExpectations(t)
}

func TestInsertUnsafePayloadGatingClearsAfterFinality(t *testing.T) {
	cfg, refA0, _, _ := buildSimpleCfgAndPayload(t)
	engine := &testutils.MockEngine{}
	emitter := &testutils.MockEmitter{}
	sa := newMockSuperAuthority()
	// The only denied height is at or below finalized: the denied branch is
	// dead by construction, the recovery window is over, and unsafe sync must
	// behave stock again.
	sa.denyBlock(2, common.Hash{0xba, 0xd0})

	ec := newUnsafeIngestionEC(t, cfg, engine, sa, emitter, refA0)
	finalized := eth.L2BlockRef{
		Hash:   common.Hash{0x02},
		Number: 2,
		Time:   refA0.Time + 2*cfg.BlockTime,
	}
	ec.SetFinalizedHead(finalized)

	payload5, ref5 := gapPayload(refA0, cfg)
	expectGapFillSyncing(engine, payload5, ref5, refA0.Hash, finalized.Hash)

	err := ec.InsertUnsafePayload(context.Background(), payload5, ref5)
	require.ErrorIs(t, err, derive.ErrTemporary)

	engine.AssertExpectations(t)
	emitter.AssertExpectations(t)
}

func TestInsertUnsafePayloadNilAuthorityUnaffected(t *testing.T) {
	cfg, refA0, refA1, payloadA1 := buildSimpleCfgAndPayload(t)
	engine := &testutils.MockEngine{}
	emitter := &testutils.MockEmitter{}

	// Plain op-nodes (no SuperAuthority) keep stock behavior.
	ec := newUnsafeIngestionEC(t, cfg, engine, nil, emitter, refA0)

	engine.ExpectNewPayload(payloadA1.ExecutionPayload, nil, &eth.PayloadStatusV1{Status: eth.ExecutionValid}, nil)
	engine.ExpectForkchoiceUpdate(&eth.ForkchoiceState{
		HeadBlockHash:      refA1.Hash,
		SafeBlockHash:      refA0.Hash,
		FinalizedBlockHash: refA0.Hash,
	}, nil, &eth.ForkchoiceUpdatedResult{
		PayloadStatus: eth.PayloadStatusV1{Status: eth.ExecutionValid},
	}, nil)
	emitter.ExpectOnceType("UnsafeUpdateEvent")
	emitter.ExpectOnceType("ForkchoiceUpdateEvent")

	require.NoError(t, ec.InsertUnsafePayload(context.Background(), payloadA1, refA1))
	require.Equal(t, refA1, ec.UnsafeL2Head())

	engine.AssertExpectations(t)
	emitter.AssertExpectations(t)
}

func TestInitialELSyncCompletesDuringRecovery(t *testing.T) {
	t.Run("no_denial", func(t *testing.T) {
		cfg, _, refA1, _, refA3, payload := buildELSyncTipChain(t)
		engine := &testutils.MockEngine{}
		sa := newMockSuperAuthority()

		engine.ExpectL2BlockRefByLabel(eth.Finalized, refA1, nil)
		engine.ExpectNewPayload(payload.ExecutionPayload, nil, &eth.PayloadStatusV1{Status: eth.ExecutionValid}, nil)
		engine.ExpectForkchoiceUpdate(&eth.ForkchoiceState{
			HeadBlockHash:      refA3.Hash,
			SafeBlockHash:      refA3.Hash,
			FinalizedBlockHash: refA3.Hash,
		}, nil, &eth.ForkchoiceUpdatedResult{
			PayloadStatus: eth.PayloadStatusV1{Status: eth.ExecutionValid},
		}, nil)

		ec := NewEngineController(context.Background(), engine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
			&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true}, &testutils.MockL1Source{}, discardEmitter{}, sa)
		ec.SyncDeriver = noopSyncDeriver{}

		require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
		engine.AssertExpectations(t)
		require.False(t, ec.IsEngineInitialELSyncing())
		require.Equal(t, syncStatusFinishedEL, ec.syncStatus)
		require.Equal(t, refA3, ec.UnsafeL2Head())
	})

	t.Run("denial_above_finalized", func(t *testing.T) {
		cfg, _, refA1, refA2, refA3, payload := buildELSyncTipChain(t)
		engine := &testutils.MockEngine{}
		sa := newMockSuperAuthority()
		sa.denyBlock(refA2.Number, common.Hash{0xba, 0xd0})

		// Engine has a finalized block below maxDenied, and controller heads are
		// not loaded yet (fresh VN after rewind/restart). Initial EL sync must be
		// skipped so SyncStep can derive past the denial instead of deadlocking.
		engine.ExpectL2BlockRefByLabel(eth.Finalized, refA1, nil)

		ec := NewEngineController(context.Background(), engine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
			&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true}, &testutils.MockL1Source{}, discardEmitter{}, sa)

		require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
		engine.AssertExpectations(t)
		require.False(t, ec.IsEngineInitialELSyncing(), "initial EL sync must yield to CL derivation while gated")
		require.Equal(t, syncStatusFinishedEL, ec.syncStatus)
		require.Equal(t, eth.L2BlockRef{}, ec.UnsafeL2Head(), "gated payload must be dropped")

		// Subsequent unsafe payloads stay dropped until derivation advances finality past maxDenied.
		require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
		engine.AssertExpectations(t)

		// Once derivation advances finality to refA2, unsafe ingestion resumes.
		ec.SetLocalSafeHead(refA2)
		ec.SetFinalizedHead(refA2)
		engine.ExpectNewPayload(payload.ExecutionPayload, nil, &eth.PayloadStatusV1{Status: eth.ExecutionValid}, nil)
		engine.ExpectForkchoiceUpdate(&eth.ForkchoiceState{
			HeadBlockHash:      refA3.Hash,
			SafeBlockHash:      refA2.Hash,
			FinalizedBlockHash: refA2.Hash,
		}, nil, &eth.ForkchoiceUpdatedResult{
			PayloadStatus: eth.PayloadStatusV1{Status: eth.ExecutionValid},
		}, nil)

		require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
		engine.AssertExpectations(t)
		require.Equal(t, refA3, ec.UnsafeL2Head())
	})

	t.Run("denial_above_genesis_finalized", func(t *testing.T) {
		cfg, refA0, _, refA2, refA3, payload := buildELSyncTipChain(t)
		engine := &testutils.MockEngine{}
		sa := newMockSuperAuthority()
		sa.denyBlock(refA2.Number, common.Hash{0xba, 0xd0})

		engine.ExpectL2BlockRefByLabel(eth.Finalized, refA0, nil)

		ec := NewEngineController(context.Background(), engine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
			&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true}, &testutils.MockL1Source{}, discardEmitter{}, sa)

		require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
		engine.AssertExpectations(t)
		require.False(t, ec.IsEngineInitialELSyncing())
		require.Equal(t, syncStatusFinishedEL, ec.syncStatus)
		require.Equal(t, eth.L2BlockRef{}, ec.UnsafeL2Head())
	})

	t.Run("denial_with_no_finalized_block", func(t *testing.T) {
		cfg, _, _, refA2, refA3, payload := buildELSyncTipChain(t)
		engine := &testutils.MockEngine{}
		sa := newMockSuperAuthority()
		sa.denyBlock(refA2.Number, common.Hash{0xba, 0xd0})

		engine.ExpectL2BlockRefByLabel(eth.Finalized, eth.L2BlockRef{}, ethereum.NotFound)

		ec := NewEngineController(context.Background(), engine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
			&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true}, &testutils.MockL1Source{}, discardEmitter{}, sa)

		require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
		engine.AssertExpectations(t)
		require.False(t, ec.IsEngineInitialELSyncing())
		require.Equal(t, syncStatusFinishedEL, ec.syncStatus)
		require.Equal(t, eth.L2BlockRef{}, ec.UnsafeL2Head())
	})
}

func TestInitialELSyncStartsDespiteFinalizedDenial(t *testing.T) {
	cfg, _, refA1, refA2, refA3, payload := buildELSyncTipChain(t)
	engine := &testutils.MockEngine{}
	sa := newMockSuperAuthority()
	// Denial at height 1 is already finalized in the engine (refA2 at height 2),
	// even though the new EngineController hasn't loaded its own heads yet.
	sa.denyBlock(refA1.Number, common.Hash{0xba, 0xd0})

	engine.ExpectL2BlockRefByLabel(eth.Finalized, refA2, nil)
	engine.ExpectNewPayload(payload.ExecutionPayload, nil, &eth.PayloadStatusV1{Status: eth.ExecutionValid}, nil)
	engine.ExpectForkchoiceUpdate(&eth.ForkchoiceState{
		HeadBlockHash:      refA3.Hash,
		SafeBlockHash:      refA3.Hash,
		FinalizedBlockHash: refA3.Hash,
	}, nil, &eth.ForkchoiceUpdatedResult{
		PayloadStatus: eth.PayloadStatusV1{Status: eth.ExecutionValid},
	}, nil)

	ec := NewEngineController(context.Background(), engine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
		&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true}, &testutils.MockL1Source{}, discardEmitter{}, sa)
	ec.SyncDeriver = noopSyncDeriver{}

	require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
	engine.AssertExpectations(t)
	require.False(t, ec.IsEngineInitialELSyncing())
	require.Equal(t, syncStatusFinishedEL, ec.syncStatus)
	require.Equal(t, refA3, ec.UnsafeL2Head())
}

func TestInitialELSyncRespectsAuthorityFinalizedBehindEngine(t *testing.T) {
	cfg, _, refA1, refA2, refA3, payload := buildELSyncTipChain(t)
	engine := &testutils.MockEngine{}
	sa := newMockSuperAuthority()
	sa.denyBlock(refA2.Number, common.Hash{0xba, 0xd0})
	// Engine local finalized is at height 2, but SuperAuthority finalized is still at height 1.
	sa.finalizedL2HeadSource = rollup.VerifierHeadVerified
	sa.finalizedL2Head = refA1.ID()

	engine.ExpectL2BlockRefByLabel(eth.Finalized, refA2, nil)
	engine.ExpectL2BlockRefByHash(refA1.Hash, refA1, nil)

	ec := NewEngineController(context.Background(), engine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
		&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true}, &testutils.MockL1Source{}, discardEmitter{}, sa)

	require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
	engine.AssertExpectations(t)
	require.False(t, ec.IsEngineInitialELSyncing())
	require.Equal(t, syncStatusFinishedEL, ec.syncStatus)
	require.Equal(t, eth.L2BlockRef{}, ec.UnsafeL2Head())
}

func TestAddUnsafePayloadLoadsFinalizedHeadForDenialCheck(t *testing.T) {
	cfg, _, refA1, refA2, _, payload := buildELSyncTipChain(t)
	engine := &testutils.MockEngine{}
	emitter := &testutils.MockEmitter{}
	sa := newMockSuperAuthority()
	sa.denyBlock(refA1.Number, common.Hash{0xba, 0xd0})

	engine.ExpectL2BlockRefByLabel(eth.Finalized, refA2, nil)
	emitter.ExpectOnceType("ForkchoiceUpdateEvent")

	ec := NewEngineController(context.Background(), engine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
		&sync.Config{SyncMode: sync.CLSync}, &testutils.MockL1Source{}, emitter, sa)

	ec.AddUnsafePayload(context.Background(), payload)
	queued, _ := ec.PeekUnsafePayload()
	require.Equal(t, payload, queued, "payload must be queued when engine finalized head is past maxDenied")

	engine.AssertExpectations(t)
	emitter.AssertExpectations(t)
}

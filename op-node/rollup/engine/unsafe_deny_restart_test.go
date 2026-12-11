package engine

import (
	"context"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-node/metrics"
	"github.com/ethereum-optimism/optimism/op-node/node/safedb"
	"github.com/ethereum-optimism/optimism/op-node/rollup/sync"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
	"github.com/ethereum-optimism/optimism/op-service/testutils"
	"github.com/ethereum/go-ethereum/common"
)

// A node restarted in EL-sync mode derives nothing until an unsafe payload completes the initial
// sync. A denial above the finalized head must not block that payload forever: only derivation
// can finalize the replacement and end the recovery.
func TestInitialELSyncCompletesDuringRecovery(t *testing.T) {
	for _, tc := range []struct {
		name   string
		denied bool
	}{
		{name: "no denial"},
		{name: "denial above finalized", denied: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cfg, _, refA1, refA2, refA3, payload := buildELSyncTipChain(t)

			db, err := safedb.NewSafeDB(testlog.Logger(t, 0), t.TempDir())
			require.NoError(t, err)
			defer db.Close()
			require.NoError(t, db.SafeHeadUpdated(refA1, eth.BlockID{Hash: common.Hash{0xa1}, Number: 100}))

			// The execution layer has the whole chain, with refA1 finalized before the restart.
			valid := eth.PayloadStatusV1{Status: eth.ExecutionValid}
			mockEngine := &testutils.MockEngine{}
			mockEngine.ExpectL2BlockRefByLabel(eth.Finalized, refA1, nil)
			mockEngine.ExpectNewPayload(payload.ExecutionPayload, nil, &valid, nil)
			mockEngine.ExpectL2BlockRefByHash(refA1.Hash, refA1, nil)
			mockEngine.ExpectForkchoiceUpdate(&eth.ForkchoiceState{
				HeadBlockHash:      refA3.Hash,
				SafeBlockHash:      refA1.Hash,
				FinalizedBlockHash: refA1.Hash,
			}, nil, &eth.ForkchoiceUpdatedResult{PayloadStatus: valid}, nil)

			sa := newMockSuperAuthority()
			if tc.denied {
				sa.denyBlock(refA2.Number, common.Hash{0xba, 0xd0})
			}

			ec := NewEngineController(context.Background(), mockEngine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
				&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true},
				&testutils.MockL1Source{}, discardEmitter{}, sa)
			ec.SyncDeriver = &fakeSyncDeriver{db: db, tip: refA1.ID(), hasTip: true}
			// A synced node after a restart: safe and finalized at refA1.
			ec.SetLocalSafeHead(refA1)
			ec.SetFinalizedHead(refA1)

			require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))

			require.False(t, ec.IsEngineInitialELSyncing(), "derivation is still waiting for the initial EL sync")
		})
	}
}

// An old denial, below the execution layer's finalized block, on a controller that has not loaded
// its heads yet: it must not hold off the payload.
func TestInitialELSyncStartsDespiteFinalizedDenial(t *testing.T) {
	cfg, _, refA1, refA2, refA3, payload := buildELSyncTipChain(t)
	syncing := eth.PayloadStatusV1{Status: eth.ExecutionSyncing}
	mockEngine := &testutils.MockEngine{}
	mockEngine.ExpectL2BlockRefByLabel(eth.Finalized, refA2, nil)
	mockEngine.ExpectNewPayload(payload.ExecutionPayload, nil, &syncing, nil)
	mockEngine.ExpectForkchoiceUpdate(&eth.ForkchoiceState{HeadBlockHash: refA3.Hash}, nil,
		&eth.ForkchoiceUpdatedResult{PayloadStatus: syncing}, nil)
	sa := newMockSuperAuthority()
	sa.denyBlock(refA1.Number, common.Hash{0xba, 0xd0})
	ec := NewEngineController(context.Background(), mockEngine, testlog.Logger(t, 0), metrics.NoopMetrics, cfg,
		&sync.Config{SyncMode: sync.ELSync, SupportsPostFinalizationELSync: true},
		&testutils.MockL1Source{}, discardEmitter{}, sa)

	require.NoError(t, ec.InsertUnsafePayload(context.Background(), payload, refA3))
	require.Equal(t, refA3, ec.UnsafeL2Head(), "payload dropped because of a denial that is already final")
}

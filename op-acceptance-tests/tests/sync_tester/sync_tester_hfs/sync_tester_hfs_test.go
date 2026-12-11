package sync_tester_hfs

import (
	"testing"

	bss "github.com/ethereum-optimism/optimism/op-batcher/batcher"
	batcherFlags "github.com/ethereum-optimism/optimism/op-batcher/flags"
	"github.com/ethereum-optimism/optimism/op-core/forks"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/dsl"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-devstack/sysgo"
	"github.com/ethereum-optimism/optimism/op-node/rollup/derive"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/eth/safety"
)

// forkActivationDelta is the number of seconds between two successive fork activations.
const forkActivationDelta = 6

// newestFork is the newest fork these tests activate. They stop before Lagoon: activating it after
// genesis needs the interop world (a dependency set and the frozen pre-Lagoon predeploy state),
// which the sync tester preset does not build.
var newestFork = forks.Prev(forks.Lagoon)

// TestSyncTesterHardforksMissOnlyLagoon fails when a fork is added after Lagoon: see newestFork.
func TestSyncTesterHardforksMissOnlyLagoon(gt *testing.T) {
	t := devtest.ParallelT(gt)
	t.Require().Equal(forks.Lagoon, forks.Latest,
		"a fork was added after Lagoon, but the sync-from-genesis tests stop at %s: to cover the new fork, "+
			"the sync tester preset must first activate Lagoon after genesis "+
			"(a dependency set and nutsstate.PreForkState(forks.Lagoon), as in op-devstack/sysgo/multichain_supernode_runtime.go)",
		newestFork)
}

// TestSyncTesterHardforksSingularBatches derives every fork from Bedrock with singular batches and
// zlib, the only formats that derivation accepts before Delta and Fjord.
func TestSyncTesterHardforksSingularBatches(gt *testing.T) {
	t := devtest.ParallelT(gt)
	sys := newSyncTesterWithForksFrom(t, forks.Bedrock, func(cfg *bss.CLIConfig) {
		cfg.BatchType = derive.SingularBatchType
		cfg.CompressionAlgo = derive.Zlib
	})
	requireResyncFromGenesis(t, sys)
}

// TestSyncTesterHardforksSpanBatches derives every fork from Delta, where span batches start.
func TestSyncTesterHardforksSpanBatches(gt *testing.T) {
	t := devtest.ParallelT(gt)
	sys := newSyncTesterWithForksFrom(t, forks.Delta, func(cfg *bss.CLIConfig) {
		cfg.BatchType = derive.SpanBatchType
		cfg.CompressionAlgo = derive.Zlib
	})
	requireResyncFromGenesis(t, sys)
}

// TestSyncTesterHardforksBrotliBlobs derives every fork from Fjord, where brotli starts, with the
// batches posted in blobs.
func TestSyncTesterHardforksBrotliBlobs(gt *testing.T) {
	t := devtest.ParallelT(gt)
	sys := newSyncTesterWithForksFrom(t, forks.Fjord, func(cfg *bss.CLIConfig) {
		cfg.BatchType = derive.SpanBatchType
		cfg.CompressionAlgo = derive.Brotli
		cfg.DataAvailabilityType = batcherFlags.BlobsType
	})
	requireResyncFromGenesis(t, sys)
}

// newSyncTesterWithForksFrom starts a chain with genesisFork active at genesis. Each later fork up to
// newestFork activates forkActivationDelta × its index in forks.All seconds after genesis, so
// newestFork activates at the same time in every variant.
func newSyncTesterWithForksFrom(t devtest.T, genesisFork forks.Name, batcherOpt func(cfg *bss.CLIConfig)) *presets.SimpleWithSyncTester {
	return presets.NewSimpleWithSyncTester(t,
		presets.WithHardforkSequentialActivation(genesisFork, newestFork, forkActivationDelta),
		presets.WithGlobalL2CLOption(sysgo.L2CLOptionFn(func(_ devtest.T, _ sysgo.ComponentTarget, cfg *sysgo.L2CLConfig) {
			cfg.NoDiscovery = true
		})),
		presets.WithBatcherOption(func(_ sysgo.ComponentTarget, cfg *bss.CLIConfig) {
			batcherOpt(cfg)
		}),
	)
}

// requireResyncFromGenesis checks that a node can sync past the newest fork from its peer, and that
// after a reset to genesis it can reach the same blocks again by derivation from L1 alone.
func requireResyncFromGenesis(t devtest.T, sys *presets.SimpleWithSyncTester) {
	require := t.Require()
	logger := t.Logger()

	rollupCfg := sys.L2Chain.Escape().RollupConfig()
	newestForkTime := rollupCfg.ActivationTime(newestFork)
	require.NotNil(newestForkTime, "%s must be scheduled", newestFork)
	// The newest block at or before the activation time; the block after it is past the fork.
	atActivation, err := rollupCfg.TargetBlockNumber(*newestForkTime)
	require.NoError(err)
	target := atActivation + 1
	// ReachedFn polls every 2s, one L2 block time; the extra 10 attempts cover node startup.
	attempts := int(target) + 10

	// Unsafe advancement: NewPayload -> ForkchoiceUpdated(no attr)
	dsl.CheckAll(t,
		sys.L2CL.ReachedFn(safety.LocalUnsafe, target, attempts),
		sys.L2CL2.ReachedFn(safety.LocalUnsafe, target, attempts),
	)

	current := sys.L2CL2.HeadBlockRef(safety.LocalUnsafe)
	requirePastNewestFork(t, sys, current, *newestForkTime)
	logger.Info("Advancement using CLP2P done", "head", sys.L2EL.UnsafeHead())

	// Disconnect CLP2P to solely rely on derivation
	sys.L2CL2.DisconnectPeer(sys.L2CL)
	sys.L2CL.DisconnectPeer(sys.L2CL2)
	sys.L2CL2.Stop()
	// Resync starting from genesis
	sys.SyncTester.ResetAllSessions()
	sys.SyncTesterL2EL.UnsafeHead().NumEqualTo(0)

	// Wait until the safe head passes the newest fork
	sys.L2CL.Reached(safety.LocalSafe, current.Number, 20)

	// Check safe head advancement can solely rely on derivation past the newest fork
	// Safe advancement: ForkchoiceUpdated(with attr) -> GetPayload -> NewPayload -> ForkchoiceUpdated(no attr)
	sys.L2CL2.Start()
	sys.L2CL2.Reached(safety.LocalSafe, current.Number, 20)
	sys.SyncTesterL2EL.Reached(eth.Safe, current.Number, 10)

	current = sys.L2CL2.HeadBlockRef(safety.LocalSafe)
	requirePastNewestFork(t, sys, current, *newestForkTime)
	logger.Info("Advancement using derivation done", "head", sys.L2EL.UnsafeHead())
}

// requirePastNewestFork checks that head, from L2CL2 behind the sync tester, is past the newest fork
// and matches the sequencer's block.
func requirePastNewestFork(t devtest.T, sys *presets.SimpleWithSyncTester, head eth.L2BlockRef, newestForkTime uint64) {
	t.Require().Greater(head.Time, newestForkTime, "must pass %s", newestFork)
	t.Require().Equal(sys.L2EL.BlockRefByNumber(head.Number).Hash, head.Hash, "synced block must match the sequencer's")
}

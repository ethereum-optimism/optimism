package reorg

import (
	"errors"
	"math/rand"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum"
	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/dsl"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-node/rollup/sync"
	"github.com/ethereum-optimism/optimism/op-service/bigs"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/eth/safety"
)

// TestSupernodeRecoversFromInvalidMessage checks that a supernode keeps deriving a chain after it
// invalidates one of its blocks, whichever sync mode its virtual nodes start in.
//
// An invalidation replaces the virtual nodes of all chains. In EL-sync mode a new virtual node
// derives nothing until an unsafe block from a peer completes its initial sync, but unsafe blocks
// are dropped while a denied block is above the finalized head.
func TestSupernodeRecoversFromInvalidMessage(gt *testing.T) {
	for _, mode := range []sync.Mode{sync.CLSync, sync.ELSync} {
		gt.Run(mode.String(), func(gt *testing.T) {
			t := devtest.SerialT(gt)
			// A permissive filter lets the invalid executing message into the txpool and a block.
			sys := presets.NewTwoL2SupernodeLightSequencerInterop(t, 0,
				presets.WithSupernodeVerifierSyncMode(mode), presets.WithPermissiveInteropFilter())
			sys.Supernode.ManageVN(sys.L2ASupernodeCL)
			sys.Supernode.ManageVN(sys.L2BSupernodeCL)
			sys.L2ACL.ManagePeer(sys.L2ASupernodeCL)
			sys.L2BCL.ManagePeer(sys.L2BSupernodeCL)

			// Without a denied block, the supernode verifies blocks from a fresh start and after a restart.
			verifies := func() {
				dsl.CheckAll(t,
					sys.L2ASupernodeCL.AdvancedFn(safety.CrossSafe, 3, 60),
					sys.L2BSupernodeCL.AdvancedFn(safety.CrossSafe, 3, 60),
				)
			}
			verifies()
			sys.Supernode.Stop()
			sys.Supernode.Start()
			verifies()

			invalid := includeInvalidMessageOnChainB(t, sys)
			sys.Supernode.ResumeInterop()
			require.Eventually(t, func() bool {
				current, err := sys.L2BSupernodeEL.EthClient().BlockRefByNumber(t.Ctx(), invalid.Number)
				if err != nil {
					return errors.Is(eth.MaybeAsNotFoundErr(err), ethereum.NotFound)
				}
				return current.Hash != invalid.Hash
			}, 90*time.Second, time.Second, "the invalid block should be rewound")

			// The new virtual nodes listen on new ports, and nothing redials them on this devnet.
			sys.L2ACL.ConnectPeer(sys.L2ASupernodeCL)
			sys.L2BCL.ConnectPeer(sys.L2BSupernodeCL)
			sys.L2ACL.IsP2PConnected(sys.L2ASupernodeCL)
			sys.L2BCL.IsP2PConnected(sys.L2BSupernodeCL)

			// Chain A has no denied block. Its new virtual node shows that gossip is flowing again.
			sys.L2ASupernodeCL.Advanced(safety.LocalSafe, 3, 60)
			sys.L2BSupernodeCL.Reached(safety.LocalSafe, invalid.Number+1, 60)
			sys.Supernode.AwaitValidatedTimestamp(sys.L2B.TimestampForBlockNum(invalid.Number))
		})
	}
}

// includeInvalidMessageOnChainB pauses interop verification and waits until the supernode derives
// a chain B block with an invalid executing message. It returns that block.
func includeInvalidMessageOnChainB(t devtest.T, sys *presets.TwoL2SupernodeInterop) eth.BlockID {
	alice := sys.FunderA.NewFundedEOA(eth.OneEther)
	bob := sys.FunderB.NewFundedEOA(eth.OneEther)
	eventLoggerA := alice.DeployEventLogger()
	sys.L2B.CatchUpTo(sys.L2A)
	sys.L2A.CatchUpTo(sys.L2B)

	sys.Supernode.EnsureInteropPaused(10, sys.L2ASupernodeCL, sys.L2BSupernodeCL)
	initMsg := alice.SendRandomInitMessage(rand.New(rand.NewSource(12345)), eventLoggerA, 2, 10)
	sys.L2B.WaitForBlock()
	execMsg := bob.SendInvalidExecMessage(initMsg)
	invalid := eth.BlockID{Hash: execMsg.BlockHash(), Number: bigs.Uint64Strict(execMsg.BlockNumber())}
	t.Logger().Info("invalid executing message included on chain B", "block", invalid)
	sys.L2BSupernodeCL.Reached(safety.LocalSafe, invalid.Number, 60)
	return invalid
}

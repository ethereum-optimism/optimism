package zk

import (
	"math"
	"testing"

	gameTypes "github.com/ethereum-optimism/optimism/op-challenger/game/types"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/dsl"
	"github.com/ethereum-optimism/optimism/op-devstack/dsl/proofs"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-devstack/sysgo"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum/go-ethereum/common"
)

// newNonInteropZKSystem starts a non-interop chain that respects ZK_DISPUTE_GAME. installZK
// selects how the game reaches the chain.
func newNonInteropZKSystem(t devtest.T, installZK presets.Option) (*presets.Minimal, *proofs.DisputeGameFactory) {
	sys := presets.NewMinimal(t,
		presets.WithDeployerOptions(sysgo.WithJovianAtGenesis),
		installZK,
	)
	sys.StandardBridge().VerifyRespectedGameType(gameTypes.ZKDisputeGameType)
	t.Require().Len(sys.L2Networks(), 1)
	t.Require().Nil(sys.L2Chain.Escape().RollupConfig().LagoonTime, "interop must remain disabled")

	// Minimal runs no supernode; the proposer and challenger source super roots from the rollup node.
	factory := proofs.NewDisputeGameFactory(t, sys.L1Network, sys.L1EL.EthClient(),
		sys.L2Chain.DisputeGameFactoryProxyAddr(), sys.L2CL, sys.L2EL, dsl.NewOpNodeSuperRoots(sys.L2CL), nil, nil)
	return sys, factory
}

// TestNonInteropZKProposerCreatesValidProposal runs on a chain deployed with the game and on a
// chain that got it from an OPCM upgrade, which is how an existing chain gets it.
func TestNonInteropZKProposerCreatesValidProposal(gt *testing.T) {
	gt.Parallel()
	installs := []struct {
		name      string
		installZK presets.Option
	}{
		{name: "initial", installZK: presets.WithZKInitialGame()},
		{name: "upgrade", installZK: presets.Combine(
			presets.WithGameTypeAdded(gameTypes.ZKDisputeGameType),
			presets.WithRespectedGameTypeOverride(gameTypes.ZKDisputeGameType),
		)},
	}
	for _, install := range installs {
		gt.Run(install.name, func(gt *testing.T) {
			t := devtest.SerialT(gt)
			sys, factory := newNonInteropZKSystem(t, install.installZK)
			_, anchorSequence := sys.AnchorStateRegistry().AnchorRoot()

			game := factory.WaitForZKGameAtIndex(0)
			t.Require().Equal(uint32(math.MaxUint32), game.ParentIndex())
			t.Require().Greater(game.L2SequenceNumber(), anchorSequence)
			t.Require().Equal(proofs.ZKProposalUnchallenged, game.ProposalStatus())
			response := dsl.NewOpNodeSuperRoots(sys.L2CL).SuperRootAtTimestamp(game.L2SequenceNumber())
			t.Require().Equal([]eth.ChainID{sys.L2Chain.ChainID()}, response.ChainIDs)
			t.Require().NotNil(response.Data)
			t.Require().Equal(common.Hash(eth.SuperRoot(response.Data.Super)), game.RootClaimValue())
		})
	}
}

func TestNonInteropZKChallengerChallengesInvalidProposal(gt *testing.T) {
	t := devtest.ParallelT(gt)
	sys, factory := newNonInteropZKSystem(t, presets.WithZKInitialGame())
	factory.WaitForZKGameAtIndex(0)

	_, anchorSequence := sys.AnchorStateRegistry().AnchorRoot()
	timestamp, outputRoots := factory.WaitForSafeSuperRootAfter(anchorSequence)
	t.Require().Len(outputRoots, 1)
	outputRoots[0][0] ^= 0xff
	invalidProposer := sys.FunderL1.NewFundedEOA(eth.OneEther)
	game := factory.StartZKGame(invalidProposer,
		proofs.WithL2SequenceNumber(timestamp),
		proofs.WithSuperRootFrom(outputRoots...),
	)

	game.WaitForProposalStatus(proofs.ZKProposalChallenged)
	t.Require().Equal(zkChallengerAddress(t, sys.L2Chain.ChainID()), game.ClaimData().Challenger)
}

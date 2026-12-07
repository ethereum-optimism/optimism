package karst

import (
	"testing"

	opforks "github.com/ethereum-optimism/optimism/op-core/forks"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-devstack/sysgo"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/eth/safety"
)

// TestKonaNodeActivatesForkScheduledByOverride checks that kona-node applies its fork override
// flags. The kona-node verifier reads a rollup config that does not schedule Karst and learns
// Karst's activation time only from KONA_NODE_OVERRIDE_KARST, as an operator does ahead of a
// release that bundles the fork. Its safe chain must match the op-node sequencer's, whose rollup
// config schedules Karst, across the activation block. A verifier that ignored the override would
// derive the activation block under pre-Karst rules, which its Karst-enabled execution client
// rejects, and its safe head would stop before the activation block.
func TestKonaNodeActivatesForkScheduledByOverride(gt *testing.T) {
	t := devtest.ParallelT(gt)
	offset := karstUpgradeGasOffset
	runtime := sysgo.NewMixedSingleChainRuntime(t, sysgo.MixedSingleChainPresetConfig{
		NodeSpecs: []sysgo.MixedSingleChainNodeSpec{
			{ELKey: "sequencer-el", CLKey: "sequencer-cl", CLKind: sysgo.MixedL2CLOpNode, IsSequencer: true},
			{
				ELKey:             "kona-el",
				CLKey:             "kona-cl",
				CLKind:            sysgo.MixedL2CLKona,
				KonaForkOverrides: []opforks.Name{opforks.Karst},
			},
		},
		DeployerOptions: []sysgo.DeployerOption{sysgo.WithKarstAtOffset(&offset)},
	})
	sys := presets.NewMixedSingleChainFrontends(t, runtime)
	sequencer, kona := sys.Nodes[0], sys.Nodes[1]

	activation := sys.L2Network.AwaitActivation(t, opforks.Karst)

	// Matching the sequencer's block after the activation block matches the activation block too.
	target := eth.ToBlockID(sequencer.EL.WaitForBlockNumber(activation.Number + 1))
	kona.CL.ReachedRef(safety.LocalSafe, target, 60)
}

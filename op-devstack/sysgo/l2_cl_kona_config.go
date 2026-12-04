package sysgo

import (
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/ethereum-optimism/optimism/op-core/forks"
	coredepset "github.com/ethereum-optimism/optimism/op-core/interop/depset"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-node/rollup"
	nodeSync "github.com/ethereum-optimism/optimism/op-node/rollup/sync"
	"github.com/ethereum-optimism/optimism/op-service/eth"
)

type konaNodeStartConfig struct {
	// InOpReth runs kona inside the L2 EL, which must be op-reth.
	InOpReth      bool
	DependencySet coredepset.DependencySet
	L2CLConfig    *L2CLConfig
	// SequencerStopped boots a sequencer stopped, for the test or a conductor
	// to start through admin_startSequencer. Otherwise the sequencer boots
	// active, as an op-node sequencer does. See konaL2CLEnv.
	SequencerStopped bool
	// InteropAuthorityRPC is the RPC of the interop authority (lokahi) whose heads the node's
	// safe and finalized labels follow. Empty leaves both to the node itself.
	InteropAuthorityRPC string
	// ForkOverrides are mainline forks, from Canyon on, left out of the rollup
	// config file the node reads and scheduled through its override flags
	// instead, at the same activation time. See konaForkOverrides.
	ForkOverrides []forks.Name
}

func resolveKonaL2CLConfig(t devtest.T, key string, chainID eth.ChainID, isSequencer bool, followSource string, opts []L2CLOption) *L2CLConfig {
	cfg := DefaultL2CLConfig()
	cfg.IsSequencer = isSequencer
	cfg.FollowSource = followSource
	noDiscovery, err := strconv.ParseBool(getEnvVarOrDefault("KONA_NODE_P2P_NO_DISCOVERY", "true"))
	t.Require().NoError(err, "invalid KONA_NODE_P2P_NO_DISCOVERY")
	cfg.NoDiscovery = noDiscovery
	target := NewComponentTarget(key, chainID)
	for _, opt := range opts {
		if opt != nil {
			opt.Apply(t, target, cfg)
		}
	}

	// Kona handles Engine API SYNCING responses natively; it has no switch that
	// selects op-node's CL-sync versus EL-sync behavior. Accept the recognized
	// compatibility inputs without claiming to select either native mode.
	syncMode := cfg.VerifierSyncMode
	if isSequencer {
		syncMode = cfg.SequencerSyncMode
	}
	t.Require().Contains(nodeSync.Modes, syncMode, "unknown effective sync mode for kona-node")
	t.Require().False(cfg.SafeDBPath != "" && cfg.FollowSource != "", "kona-node cannot record safe heads while delegating derivation to a follow source")

	baseCfg := *DefaultL2CLConfig()
	baseCfg.IsSequencer = isSequencer
	unsupported := *cfg
	unsupported.SequencerSyncMode = baseCfg.SequencerSyncMode
	unsupported.VerifierSyncMode = baseCfg.VerifierSyncMode
	unsupported.SafeDBPath = ""
	unsupported.VerifierL1Confs = 0
	unsupported.NoDiscovery = baseCfg.NoDiscovery
	unsupported.FollowSource = ""
	if isSequencer {
		unsupported.ConductorRPC = ""
	}
	// Like op-node, the timeout has no effect when no conductor URL is configured.
	unsupported.ConductorRPCTimeout = 0
	t.Require().Equal(baseCfg, unsupported, "unsupported L2CL option for kona-node")

	if cfg.ConductorRPC != "" {
		t.Require().Positive(cfg.ConductorRPCTimeout, "conductor RPC timeout must be positive")
		t.Require().Zero(cfg.ConductorRPCTimeout%time.Second, "Kona conductor RPC timeout must use whole seconds")
	}
	return cfg
}

// konaL2CLEnv returns the kona-node environment for cfg. kona-node boots its
// sequencer stopped unless KONA_NODE_SEQUENCER_START is set, so it is set for a
// sequencer unless sequencerStopped is. It is never set with a conductor, which
// starts the sequencer itself and with which kona-node rejects the flag.
func konaL2CLEnv(cfg *L2CLConfig, sequencerStopped bool) []string {
	extraEnv := []string{
		fmt.Sprintf("KONA_NODE_P2P_NO_DISCOVERY=%t", cfg.NoDiscovery),
		fmt.Sprintf("KONA_NODE_VERIFIER_L1_CONFS=%d", cfg.VerifierL1Confs),
	}
	if cfg.SafeDBPath != "" {
		extraEnv = append(extraEnv, "KONA_NODE_SAFEDB_PATH="+cfg.SafeDBPath)
	}
	if cfg.FollowSource != "" {
		extraEnv = append(extraEnv, "KONA_NODE_L2_FOLLOW_SOURCE="+cfg.FollowSource)
	}
	if cfg.ConductorRPC != "" {
		extraEnv = append(extraEnv,
			"KONA_NODE_CONDUCTOR_RPC="+cfg.ConductorRPC,
			fmt.Sprintf("KONA_NODE_CONDUCTOR_RPC_TIMEOUT=%d", cfg.ConductorRPCTimeout/time.Second),
		)
	} else if cfg.IsSequencer && !sequencerStopped {
		extraEnv = append(extraEnv, "KONA_NODE_SEQUENCER_START=true")
	}
	return extraEnv
}

// konaForkOverrides returns a copy of cfg without the forks in overrides, and the
// KONA_NODE_OVERRIDE_<FORK> environment that schedules them again at their
// activation times in cfg. A node given both runs cfg's schedule, but learns of
// the overridden forks only through its override flags, as when an operator
// schedules a fork that their rollup config predates.
func konaForkOverrides(cfg *rollup.Config, overrides []forks.Name) (*rollup.Config, []string, error) {
	stripped := *cfg
	env := make([]string, 0, len(overrides))
	for _, fork := range overrides {
		// Only mainline forks from Canyon on have an override named KONA_NODE_OVERRIDE_<FORK>.
		if !slices.Contains(forks.From(forks.Canyon), fork) {
			return nil, nil, fmt.Errorf("fork %q is not a mainline fork kona-node can override", fork)
		}
		activation := cfg.ActivationTime(fork)
		if activation == nil {
			return nil, nil, fmt.Errorf("fork %s is not scheduled, so there is nothing to override", fork)
		}
		stripped.SetActivationTime(fork, nil)
		env = append(env, fmt.Sprintf("KONA_NODE_OVERRIDE_%s=%d", strings.ToUpper(string(fork)), *activation))
	}
	return &stripped, env, nil
}

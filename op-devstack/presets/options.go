package presets

import (
	"time"

	altda "github.com/ethereum-optimism/optimism/op-alt-da"
	gameTypes "github.com/ethereum-optimism/optimism/op-challenger/game/types"
	"github.com/ethereum-optimism/optimism/op-devstack/sysgo"
	nodeSync "github.com/ethereum-optimism/optimism/op-node/rollup/sync"
	"github.com/ethereum-optimism/optimism/op-service/eth"
)

type Option interface {
	applyConfig(cfg *sysgo.PresetConfig)
	applyPreset(target any)
	optionKinds() optionKinds
}

type option struct {
	applyFn       func(cfg *sysgo.PresetConfig)
	applyPresetFn func(target any)
	kinds         optionKinds
}

func (o option) applyConfig(cfg *sysgo.PresetConfig) {
	if o.applyFn == nil {
		return
	}
	o.applyFn(cfg)
}

func (o option) applyPreset(target any) {
	if o.applyPresetFn != nil {
		o.applyPresetFn(target)
	}
}

func (o option) optionKinds() optionKinds {
	return o.kinds
}

type CombinedOption []Option

func Combine(opts ...Option) CombinedOption {
	return CombinedOption(opts)
}

func (c CombinedOption) applyConfig(cfg *sysgo.PresetConfig) {
	for _, opt := range c {
		if opt == nil {
			continue
		}
		opt.applyConfig(cfg)
	}
}

func (c CombinedOption) applyPreset(target any) {
	for _, opt := range c {
		if opt == nil {
			continue
		}
		opt.applyPreset(target)
	}
}

func (c CombinedOption) optionKinds() optionKinds {
	var kinds optionKinds
	for _, opt := range c {
		if opt == nil {
			continue
		}
		kinds |= opt.optionKinds()
	}
	return kinds
}

func AfterBuild(fn func(target any)) Option {
	var kinds optionKinds
	if fn != nil {
		kinds = optionKindAfterBuild
	}
	return option{applyPresetFn: fn, kinds: kinds}
}

func collectPresetConfig(opts []Option) (sysgo.PresetConfig, CombinedOption) {
	cfg := sysgo.NewPresetConfig()
	combined := Combine(opts...)
	combined.applyConfig(&cfg)
	return cfg, combined
}

func WithDeployerOptions(opts ...sysgo.DeployerOption) Option {
	var kinds optionKinds
	for _, opt := range opts {
		if opt != nil {
			kinds = optionKindDeployer
			break
		}
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.DeployerOptions = append(cfg.DeployerOptions, opts...)
		},
	}
}

// WithLocalContractSourcesAt configures a preset to load local contracts-bedrock
// artifacts from the supplied directory instead of resolving them relative to
// the process working directory.
func WithLocalContractSourcesAt(path string) Option {
	var kinds optionKinds
	if path != "" {
		kinds = optionKindDeployer
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if path == "" {
				return
			}
			cfg.LocalContractArtifactsPath = path
		},
	}
}

func WithBatcherOption(opt sysgo.BatcherOption) Option {
	var kinds optionKinds
	if opt != nil {
		kinds = optionKindBatcher
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if opt == nil {
				return
			}
			cfg.BatcherOptions = append(cfg.BatcherOptions, opt)
		},
	}
}

func WithGlobalL2CLOption(opt sysgo.L2CLOption) Option {
	var kinds optionKinds
	if opt != nil {
		kinds = optionKindGlobalL2CL
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if opt == nil {
				return
			}
			cfg.GlobalL2CLOptions = append(cfg.GlobalL2CLOptions, opt)
		},
	}
}

// WithSupernodeVerifierSyncMode overrides the supernode VN's sync mode.
func WithSupernodeVerifierSyncMode(mode nodeSync.Mode) Option {
	return option{
		kinds: optionKindSupernodeVerifierSyncMode,
		applyFn: func(cfg *sysgo.PresetConfig) {
			m := mode
			cfg.SupernodeVerifierSyncMode = &m
		},
	}
}

// WithInteropActivationDelay sets the Interop activation offset past genesis.
func WithInteropActivationDelay(delaySeconds uint64) Option {
	return option{
		kinds: optionKindInteropActivationDelay,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.InteropActivationDelaySeconds = delaySeconds
		},
	}
}

func WithGlobalSyncTesterELOption(opt sysgo.SyncTesterELOption) Option {
	var kinds optionKinds
	if opt != nil {
		kinds = optionKindGlobalSyncTesterEL
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if opt == nil {
				return
			}
			cfg.GlobalSyncTesterELOptions = append(cfg.GlobalSyncTesterELOptions, opt)
		},
	}
}

func WithL1Geth(execPath string) Option {
	return option{
		kinds: optionKindL1EL,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.L1ELKind = "geth"
			cfg.L1GethExecPath = execPath
		},
	}
}

func WithProposerOption(opt sysgo.ProposerOption) Option {
	var kinds optionKinds
	if opt != nil {
		kinds = optionKindProposer
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if opt == nil {
				return
			}
			cfg.ProposerOptions = append(cfg.ProposerOptions, opt)
		},
	}
}

func WithZKProposerOption(opt sysgo.ZKProposerOption) Option {
	var kinds optionKinds
	if opt != nil {
		kinds = optionKindZKProposer
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if opt == nil {
				return
			}
			cfg.ZKProposerOptions = append(cfg.ZKProposerOptions, opt)
		},
	}
}

// WithOpRethOption applies an op-reth option to every EL in the preset that can sequence. Nodes
// that only verify stay on stock op-reth, so a binary override here yields a sequencing-builds /
// stock-verifies split rather than a uniform swap.
func WithOpRethOption(opt sysgo.OpRethOption) Option {
	var kinds optionKinds
	if opt != nil {
		kinds = optionKindOpReth
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if opt == nil {
				return
			}
			cfg.OpRethOptions = append(cfg.OpRethOptions, opt)
		},
	}
}

func WithGameTypeAdded(gameType gameTypes.GameType) Option {
	return option{
		kinds: optionKindAddedGameType,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.AddedGameTypes = append(cfg.AddedGameTypes, gameType)
		},
	}
}

func WithRespectedGameTypeOverride(gameType gameTypes.GameType) Option {
	return option{
		kinds: optionKindRespectedGameType,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.RespectedGameTypes = append(cfg.RespectedGameTypes, gameType)
		},
	}
}

// WithZKInitialGame deploys the chain with ZK_DISPUTE_GAME as its respected game, where
// WithGameTypeAdded installs a game with an OPCM upgrade after the deployment. op-deployer runs
// the StandardValidator on such a deployment, so a deployer option that sets a non-standard
// value, such as a short proof maturity delay, fails the setup.
func WithZKInitialGame() Option {
	return option{
		kinds: optionKindZKInitialGame,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.ZKInitialGame = true
		},
	}
}

func WithTimeTravelEnabled() Option {
	return option{
		kinds: optionKindTimeTravel,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.EnableTimeTravel = true
		},
	}
}

func WithMaxSequencingWindow(max uint64) Option {
	return option{
		kinds: optionKindMaxSequencingWindow,
		applyFn: func(cfg *sysgo.PresetConfig) {
			v := max
			cfg.MaxSequencingWindow = &v
		},
	}
}

// WithInteropFilterPassthrough runs the in-process op-interop-filter in passthrough mode, so
// op-reth admits every interop transaction, invalid executing messages included. For tests that
// send invalid executing messages through the txpool to get them included. Only supported on
// multi-chain supernode interop presets, which otherwise run a filter that checks messages.
func WithInteropFilterPassthrough() Option {
	return withInteropFilterMode(sysgo.InteropFilterPassthrough)
}

// WithoutInteropFilter runs no op-interop-filter. op-reth then admits interop transactions
// unchecked before Lagoon and rejects them once it is active. For tests that send interop
// transactions before Lagoon, which op-reth with a filter rejects. Only supported on multi-chain
// supernode interop presets.
func WithoutInteropFilter() Option {
	return withInteropFilterMode(sysgo.InteropFilterDisabled)
}

func withInteropFilterMode(mode sysgo.InteropFilterMode) Option {
	return option{
		kinds: optionKindInteropFilter,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.InteropFilterMode = mode
		},
	}
}

func WithRequireInteropNotAtGenesis() Option {
	return option{
		kinds: optionKindRequireInteropNotAtGen,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.RequireInteropNotAtGen = true
		},
	}
}

// WithMessageExpiryWindow configures the message expiry window (in seconds)
// used by the dependency set. This controls how long cross-chain messages
// remain valid before they expire.
func WithMessageExpiryWindow(window uint64) Option {
	return option{
		kinds: optionKindMessageExpiryWindow,
		applyFn: func(cfg *sysgo.PresetConfig) {
			v := window
			cfg.MessageExpiryWindow = &v
		},
	}
}

// WithL2ToL2MessageExpiryPeriod sets the L2ToL2CrossDomainMessenger's expiry period, in seconds,
// in every L2 genesis, so a test can watch an undelivered message expire. Production networks use
// 8 days. It requires interop at genesis and a dependency-set message expiry window
// (WithMessageExpiryWindow) shorter than the period, which keeps an expired message unrelayable.
func WithL2ToL2MessageExpiryPeriod(seconds uint64) Option {
	return option{
		kinds: optionKindL2ToL2MessageExpiryPeriod,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.L2ToL2MessageExpiryPeriod = seconds
		},
	}
}

// WithAltDA runs the L2 chain on alt-DA with keccak commitments: the batcher writes inputs to a DA
// server that keeps them in store, and the sequencer node reads them back. Only
// NewMinimalNoFaultProofs supports it, since no other node is wired to the DA server and the
// fault-proof stack cannot read alt-DA inputs.
func WithAltDA(store altda.KVStore) Option {
	return option{
		kinds: optionKindAltDA,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.AltDAStore = store
		},
	}
}

// WithL1BlockTime configures the L1 block time (in seconds) via the deployer.
func WithL1BlockTime(seconds uint64) Option {
	return WithDeployerOptions(sysgo.WithL1BlockTime(seconds))
}

// WithL2BlockTimes configures per-chain L2 block times via the deployer.
// The blockTimes map keys are L2 chain IDs and values are the desired block
// time in seconds for that chain.
func WithL2BlockTimes(blockTimes map[eth.ChainID]uint64) Option {
	return WithDeployerOptions(sysgo.WithL2BlockTimes(blockTimes))
}

// WithUniformL2BlockTimes configures the same L2 block time (in seconds) on
// every configured L2 chain via the deployer.
func WithUniformL2BlockTimes(seconds uint64) Option {
	return WithDeployerOptions(sysgo.WithUniformL2BlockTimes(seconds))
}

// WithInteropLogBackfillDepth configures the supernode to pre-ingest
// initiating-message logs backward from the tip by the given duration at
// startup. Zero disables backfill (the default).
func WithInteropLogBackfillDepth(d time.Duration) Option {
	var kinds optionKinds
	if d > 0 {
		kinds = optionKindInteropLogBackfill
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.InteropLogBackfillDepth = d
		},
	}
}

// WithoutHonestProposer skips starting the honest proposer (op-proposer, or op-zk-proposer for the ZK preset).
func WithoutHonestProposer() Option {
	return option{
		kinds: optionKindSkipHonestProposer,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.SkipHonestProposer = true
		},
	}
}

// WithoutHonestChallenger skips starting the honest challenger. Used by tests
// that must prove the proposer alone drives resolution and bond claiming.
func WithoutHonestChallenger() Option {
	return option{
		kinds: optionKindSkipHonestChallenger,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.SkipHonestChallenger = true
		},
	}
}

// WithFollowSourceCLKind starts the two-verifiers preset's sequencer and deriving verifier
// L2CLB on kind, while the follow-source verifier L2CLC keeps the kind DEVSTACK_L2CL_KIND
// selects. A test uses it to check that one CL follows the other.
func WithFollowSourceCLKind(kind sysgo.MixedL2CLKind) Option {
	return option{
		kinds: optionKindFollowSourceCLKind,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.FollowSourceCLKind = kind
		},
	}
}

// WithConductorFastHealthChecks runs conductor health checks every second so
// health-based failover reacts to sequencer failures within test timescales.
// The default conductor preset effectively disables health monitoring (hourly
// checks) to keep manual leadership operations deterministic.
func WithConductorFastHealthChecks() Option {
	return option{
		kinds: optionKindConductorFastHealthChecks,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.ConductorFastHealthChecks = true
		},
	}
}

// WithInteropAtGenesis activates the Lagoon hardfork at genesis on the L2 chain and provisions
// a DependencySet for op-node startup without a supervisor. Required by presets that exercise
// interop-gated consensus features (e.g. SDM PostExec).
func WithInteropAtGenesis() Option {
	return option{
		kinds: optionKindInteropAtGenesis,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.InteropAtGenesis = true
		},
	}
}

// WithSupernodeVNSequencerForBootstrap enables sequencing on the supernode VN of
// the light-sequencer supernode interop preset and starts the light follow-mode
// ELSync sequencers stopped, so the VN can bootstrap the chain the light sequencers
// EL-sync from. Pair with the system's BootstrapLightSequencersViaVNHandoff method,
// which drives the bootstrap and hands sequencing off to the light sequencers (#21164).
func WithSupernodeVNSequencerForBootstrap() Option {
	return option{
		kinds: optionKindSupernodeVNSequencerForBootstrap,
		applyFn: func(cfg *sysgo.PresetConfig) {
			cfg.SupernodeVNSequencerForBootstrap = true
		},
	}
}

// WithPreGenesisSuperGame seeds one invalid super dispute game before the
// rollup start block so tests can exercise supernode/challenger behaviour
// when a game's L1 head predates rollup genesis. The claimed outputs follow
// the preset chain order (`l2a`, `l2b` for two-chain presets).
func WithPreGenesisSuperGame(claimedOutputs ...eth.Bytes32) Option {
	var kinds optionKinds
	if len(claimedOutputs) > 0 {
		kinds = optionKindPreGenesisSuperGame
	}
	return option{
		kinds: kinds,
		applyFn: func(cfg *sysgo.PresetConfig) {
			if len(claimedOutputs) == 0 {
				return
			}
			cfg.PreGenesisSuperGame = &sysgo.PreGenesisSuperGameConfig{
				ClaimedOutputs: append([]eth.Bytes32(nil), claimedOutputs...),
			}
		},
	}
}

package pipeline

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"math"
	"math/big"
	"strings"
	"testing"

	"github.com/ethereum-optimism/optimism/op-chain-ops/addresses"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/artifacts"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/opcm"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/standard"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/state"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/testutil"
	"github.com/ethereum-optimism/optimism/op-service/ptr"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
	"github.com/ethereum-optimism/optimism/op-service/testutils/devnet"
	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/ethclient"
	"github.com/ethereum/go-ethereum/rpc"
	"github.com/lmittmann/w3"
	"github.com/stretchr/testify/require"
)

func Test_makeDCI_OpcmAddress(t *testing.T) {
	opcmV2Addr := common.HexToAddress("0x2222222222222222222222222222222222222222")
	chainID := common.HexToHash("0x0000000000000000000000000000000000000000000000000000000000000300")
	salt := common.HexToHash("0x1234567890123456789012345678901234567890123456789012345678901234")
	superchainConfig := common.HexToAddress("0x3333333333333333333333333333333333333333")
	bridgeHook := common.HexToAddress("0x4444444444444444444444444444444444444444")

	baseIntent := &state.Intent{
		GlobalDeployOverrides: make(map[string]any),
	}

	baseChainIntent := &state.ChainIntent{
		ID: chainID,
		Roles: state.ChainRoles{
			L1ProxyAdminOwner: common.HexToAddress("0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
			SystemConfigOwner: common.HexToAddress("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
			Batcher:           common.HexToAddress("0xCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"),
			UnsafeBlockSigner: common.HexToAddress("0xDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD"),
			Proposer:          common.HexToAddress("0xEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE"),
			Challenger:        common.HexToAddress("0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF"),
		},
		GasLimit:   60_000_000,
		BridgeHook: &bridgeHook,
	}

	tests := []struct {
		name           string
		intent         *state.Intent
		thisIntent     *state.ChainIntent
		chainID        common.Hash
		st             *state.State
		expectedOpcm   common.Address
		shouldThrowErr bool
		expectedErrMsg string
	}{
		{
			name:       "uses_opcm_v2",
			intent:     baseIntent,
			thisIntent: baseChainIntent,
			chainID:    chainID,
			st: &state.State{
				Create2Salt: salt,
				SuperchainDeployment: &addresses.SuperchainContracts{
					SuperchainConfigProxy: superchainConfig,
				},
				ImplementationsDeployment: &addresses.ImplementationsContracts{
					OpcmV2Impl: opcmV2Addr,
				},
			},
			expectedOpcm:   opcmV2Addr,
			shouldThrowErr: false,
			expectedErrMsg: "",
		},
		{
			name:       "opcm_v2_impl_zero_reverts",
			intent:     baseIntent,
			thisIntent: baseChainIntent,
			chainID:    chainID,
			st: &state.State{
				Create2Salt: salt,
				SuperchainDeployment: &addresses.SuperchainContracts{
					SuperchainConfigProxy: superchainConfig,
				},
				ImplementationsDeployment: &addresses.ImplementationsContracts{
					OpcmV2Impl: common.Address{}, // zero address
				},
			},
			expectedOpcm:   common.Address{},
			shouldThrowErr: true,
			expectedErrMsg: "OPCM implementation is not deployed",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, gotErr := makeDCI(tt.intent, tt.thisIntent, tt.chainID, tt.st)
			if gotErr != nil {
				if !tt.shouldThrowErr {
					t.Errorf("makeDCI() failed: %v", gotErr)
				}
				if tt.expectedErrMsg != "" && !strings.Contains(gotErr.Error(), tt.expectedErrMsg) {
					t.Errorf("makeDCI() error = %v, want error containing %q", gotErr, tt.expectedErrMsg)
				}
				return
			}
			if tt.shouldThrowErr {
				t.Fatal("makeDCI() succeeded unexpectedly")
			}
			if got.Opcm != tt.expectedOpcm {
				t.Errorf("makeDCI() Opcm = %v, want %v", got.Opcm, tt.expectedOpcm)
			}
			// The standard deploy selects SUPER_PERMISSIONED, which installs no CANNON_KONA fallback.
			require.Equal(t, common.Hash{}, got.CannonAbsolutePrestate)
			require.Equal(t, opcm.DefaultStartingAnchorRoot.Root, got.StartingAnchorRoot.Root)
			require.Equal(t, common.Big0, got.StartingAnchorRoot.L2SequenceNumber)
			require.Equal(t, bridgeHook, got.BridgeHook)
		})
	}
}

func Test_makeDCI_OwnsStartingAnchorSequenceNumber(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	intent := &state.Intent{GlobalDeployOverrides: make(map[string]any)}
	chainIntent := &state.ChainIntent{ID: chainID}
	st := &state.State{
		SuperchainDeployment: &addresses.SuperchainContracts{},
		ImplementationsDeployment: &addresses.ImplementationsContracts{
			OpcmV2Impl: common.HexToAddress("0x01"),
		},
	}

	first, err := makeDCI(intent, chainIntent, chainID, st)
	require.NoError(t, err)
	second, err := makeDCI(intent, chainIntent, chainID, st)
	require.NoError(t, err)

	require.Zero(t, first.StartingAnchorRoot.L2SequenceNumber.Sign())
	require.Zero(t, second.StartingAnchorRoot.L2SequenceNumber.Sign())
	require.NotSame(t, first.StartingAnchorRoot.L2SequenceNumber, second.StartingAnchorRoot.L2SequenceNumber)

	first.StartingAnchorRoot.L2SequenceNumber.SetUint64(1)
	require.Zero(t, second.StartingAnchorRoot.L2SequenceNumber.Sign())
}

func Test_makeDCI_RejectsPermissionlessGameType(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	intent := &state.Intent{GlobalDeployOverrides: make(map[string]any)}
	st := &state.State{
		Create2Salt: common.HexToHash("0x01"),
		SuperchainDeployment: &addresses.SuperchainContracts{
			SuperchainConfigProxy: common.HexToAddress("0x3333333333333333333333333333333333333333"),
		},
		ImplementationsDeployment: &addresses.ImplementationsContracts{
			OpcmV2Impl: common.HexToAddress("0x2222222222222222222222222222222222222222"),
		},
	}

	tests := []struct {
		name     string
		gameType opcm.GameType
	}{
		{name: "CANNON_KONA", gameType: opcm.GameTypeCannonKona},
		{name: "SUPER_CANNON_KONA", gameType: opcm.GameTypeSuperCannonKona},
		{name: "ZK_DISPUTE_GAME", gameType: opcm.GameTypeZKDisputeGame},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			chainIntent := &state.ChainIntent{
				ID:              chainID,
				DeployOverrides: map[string]any{"respectedGameType": tt.gameType},
			}

			_, err := makeDCI(intent, chainIntent, chainID, st)
			require.ErrorContains(t, err, "permissionless")
		})
	}
}

func TestExecuteOPChainDeploymentRejectsInvalidInputBeforeExecution(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	otherChainID := common.HexToHash("0x0301")

	tests := []struct {
		name       string
		l2ChainID  *big.Int
		impls      *addresses.ImplementationsContracts
		wantErrMsg string
	}{
		{
			name:       "nil",
			l2ChainID:  nil,
			wantErrMsg: "nil L2 chain ID",
		},
		{
			name:       "mismatch",
			l2ChainID:  otherChainID.Big(),
			wantErrMsg: "does not match requested chain ID",
		},
		{
			name:       "unknown implementations",
			l2ChainID:  chainID.Big(),
			wantErrMsg: "the implementations of OPCM",
		},
		{
			name:       "only the OPCM recorded",
			l2ChainID:  chainID.Big(),
			impls:      &addresses.ImplementationsContracts{},
			wantErrMsg: "the implementations of OPCM",
		},
		{
			name:       "implementations of another OPCM",
			l2ChainID:  chainID.Big(),
			impls:      &addresses.ImplementationsContracts{OpcmV2Impl: common.Address{0x01}, MipsImpl: common.Address{0x02}},
			wantErrMsg: "the implementations of OPCM",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			var dci opcm.DeployOPChainInput
			dci.L2ChainId = tt.l2ChainID

			expectedState := &state.State{
				Chains: []*state.ChainState{{
					ID:       chainID,
					Deployed: ptr.New(false),
				}},
			}
			st := &state.State{
				Chains: []*state.ChainState{{
					ID:       chainID,
					Deployed: ptr.New(false),
				}},
			}

			result, err := ExecuteOPChainDeployment(&Env{}, st, chainID, dci, tt.impls)
			require.ErrorContains(t, err, tt.wantErrMsg)
			require.Equal(t, OPChainDeploymentResult{}, result)
			require.Equal(t, expectedState, st)
		})
	}
}

func Test_makeDCI_RejectsInvalidInitialGameTypeBeforePermissionlessHandling(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	intent := &state.Intent{GlobalDeployOverrides: make(map[string]any)}

	tests := []struct {
		name     string
		gameType uint32
		wantErr  string
	}{
		{
			name:     "CANNON",
			gameType: uint32(opcm.GameTypeCannon),
			wantErr:  "unsupported initial dispute game type 0",
		},
		{
			name:     "unknown",
			gameType: math.MaxUint32,
			wantErr:  fmt.Sprintf("unsupported initial dispute game type %d", uint32(math.MaxUint32)),
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			chainIntent := &state.ChainIntent{
				ID:              chainID,
				DeployOverrides: map[string]any{"respectedGameType": tt.gameType},
			}

			_, err := makeDCI(intent, chainIntent, chainID, &state.State{})
			require.ErrorContains(t, err, tt.wantErr)
			require.NotContains(t, err.Error(), "apply only supports permissioned deploys")
		})
	}
}

func TestRecordOPChainDeploymentRejectsUninitializedResult(t *testing.T) {
	var result OPChainDeploymentResult
	err := RecordOPChainDeployment(&state.State{}, result)
	require.ErrorContains(t, err, "uninitialized OP chain deployment result")
}

func TestRecordOPChainDeploymentRecordsOnlyBoundChain(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	otherChainID := common.HexToHash("0x0301")

	var contracts addresses.OpChainContracts
	contracts.SystemConfigProxy = common.HexToAddress("0x1111111111111111111111111111111111111111")

	result := OPChainDeploymentResult{
		chainID:     chainID,
		contracts:   contracts,
		initialized: true,
	}
	st := &state.State{
		Chains: []*state.ChainState{
			{
				ID:       chainID,
				Deployed: ptr.New(false),
				Prestate: common.HexToHash("0x33"),
			},
			{
				ID:       otherChainID,
				Deployed: ptr.New(false),
			},
		},
		ImplementationsDeployment: &addresses.ImplementationsContracts{SystemConfigImpl: common.Address{0x22}},
	}

	require.NoError(t, RecordOPChainDeployment(st, result))
	boundChain, err := st.Chain(chainID)
	require.NoError(t, err)
	require.Equal(t, contracts, boundChain.OpChainContracts)
	require.True(t, *boundChain.Deployed)
	require.Equal(t, common.HexToHash("0x33"), boundChain.Prestate)

	otherChain, err := st.Chain(otherChainID)
	require.NoError(t, err)
	require.False(t, *otherChain.Deployed)
	var emptyContracts addresses.OpChainContracts
	require.Equal(t, emptyContracts, otherChain.OpChainContracts)
	require.Equal(t, &addresses.ImplementationsContracts{SystemConfigImpl: common.Address{0x22}}, st.ImplementationsDeployment)

	afterFirstRecord, err := json.Marshal(st)
	require.NoError(t, err)
	require.NoError(t, RecordOPChainDeployment(st, result))
	afterSecondRecord, err := json.Marshal(st)
	require.NoError(t, err)
	require.Equal(t, afterFirstRecord, afterSecondRecord)
}

func TestChainContractsForRecordedStatePreservesPreparedAddresses(t *testing.T) {
	prepared := addresses.OpChainContracts{
		OpChainCoreContracts: addresses.OpChainCoreContracts{
			SystemConfigProxy: common.Address{0x01},
		},
		OpChainFaultProofsContracts: addresses.OpChainFaultProofsContracts{
			FaultDisputeGameImpl:        common.Address{0x02},
			PermissionedDisputeGameImpl: common.Address{0x03},
		},
	}
	impls := &addresses.ImplementationsContracts{
		FaultDisputeGameImpl:        common.Address{0x04},
		PermissionedDisputeGameImpl: common.Address{0x05},
	}

	recorded := chainContractsForRecordedState(impls, prepared)
	require.Equal(t, prepared.SystemConfigProxy, recorded.SystemConfigProxy)
	require.Equal(t, impls.FaultDisputeGameImpl, recorded.FaultDisputeGameImpl)
	require.Equal(t, impls.PermissionedDisputeGameImpl, recorded.PermissionedDisputeGameImpl)
	require.Equal(t, common.Address{0x02}, prepared.FaultDisputeGameImpl)
	require.Equal(t, common.Address{0x03}, prepared.PermissionedDisputeGameImpl)
}

func TestBuildContinuationDCI_PermissionlessInputs(t *testing.T) {
	chainID := common.HexToHash("0x0300")

	tests := []struct {
		name             string
		gameType         opcm.GameType
		expectedFallback common.Hash
	}{
		{
			name:             "CANNON_KONA",
			gameType:         opcm.GameTypeCannonKona,
			expectedFallback: opcm.PermissionedCannonFallbackPrestatePlaceholder,
		},
		{
			name:             "SUPER_CANNON_KONA",
			gameType:         opcm.GameTypeSuperCannonKona,
			expectedFallback: common.Hash{},
		},
		{
			name:             "ZK_DISPUTE_GAME",
			gameType:         opcm.GameTypeZKDisputeGame,
			expectedFallback: common.Hash{},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			intent, chain, st := continuationDCITestInputs(chainID, tt.gameType)
			bridgeHook := common.HexToAddress("0x6666666666666666666666666666666666666666")
			chain.BridgeHook = &bridgeHook

			got, err := BuildContinuationDCI(chainID, st)
			require.NoError(t, err)
			require.Equal(t, bridgeHook, got.BridgeHook)
			require.Equal(t, uint32(tt.gameType), got.DisputeGameType)
			require.Equal(t, st.Chains[0].Prestate, got.DisputeAbsolutePrestate)
			require.Equal(t, st.Chains[0].StartingAnchorRoot.Root, got.StartingAnchorRoot.Root)
			require.Equal(t, big.NewInt(42), got.StartingAnchorRoot.L2SequenceNumber)
			require.Equal(t, tt.expectedFallback, got.CannonAbsolutePrestate)
			require.Equal(t, st.PreparedDeployment.OPCM, got.Opcm)
			require.NotEqual(t, *intent.OPCMAddress, got.Opcm)
			require.Equal(t, *intent.SuperchainConfigProxy, got.SuperchainConfig)
			require.Equal(t, chain.Roles.L1ProxyAdminOwner, got.OpChainProxyAdminOwner)
			require.Equal(t, chain.Roles.SystemConfigOwner, got.SystemConfigOwner)
			require.Equal(t, chainID.Big(), got.L2ChainId)
			require.Equal(t, st.Create2Salt.String(), got.SaltMixer)
			require.Nil(t, st.ImplementationsDeployment)
			require.Nil(t, st.SuperchainDeployment)
		})
	}
}

func TestBuildContinuationDCI_ZKGameParams(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	_, _, st := continuationDCITestInputs(chainID, opcm.GameTypeZKDisputeGame)

	got, err := BuildContinuationDCI(chainID, st)
	require.NoError(t, err)
	require.Equal(t, standard.ZKGameMaxChallengeDuration, got.ZkMaxChallengeDuration)
	require.Equal(t, standard.ZKGameMaxProveDuration, got.ZkMaxProveDuration)
	require.Equal(t, big.NewInt(1e18), got.ZkChallengerBond)
}

func TestBuildContinuationDCI_PermissionedInputs(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	intent, chain, st := continuationDCITestInputs(chainID, opcm.GameTypePermissionedCannon)
	proofPrestate := common.HexToHash("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
	chain.DeployOverrides[state.FaultGameAbsolutePrestateOverrideKey] = proofPrestate

	st.Chains[0].Prestate = common.Hash{}
	st.Chains[0].StartingAnchorRoot = nil

	got, err := BuildContinuationDCI(chainID, st)
	require.NoError(t, err)
	second, err := BuildContinuationDCI(chainID, st)
	require.NoError(t, err)
	require.Equal(t, uint32(opcm.GameTypePermissionedCannon), got.DisputeGameType)
	require.Equal(t, proofPrestate, got.DisputeAbsolutePrestate)
	require.Equal(t, proofPrestate, got.CannonAbsolutePrestate)
	require.Equal(t, opcm.DefaultStartingAnchorRoot.Root, got.StartingAnchorRoot.Root)
	require.Zero(t, got.StartingAnchorRoot.L2SequenceNumber.Sign())
	require.Zero(t, second.StartingAnchorRoot.L2SequenceNumber.Sign())
	require.NotSame(t, got.StartingAnchorRoot.L2SequenceNumber, second.StartingAnchorRoot.L2SequenceNumber)
	got.StartingAnchorRoot.L2SequenceNumber.SetUint64(1)
	require.Zero(t, second.StartingAnchorRoot.L2SequenceNumber.Sign())
	require.Equal(t, st.PreparedDeployment.OPCM, got.Opcm)
	require.NotEqual(t, *intent.OPCMAddress, got.Opcm)
	require.Equal(t, *intent.SuperchainConfigProxy, got.SuperchainConfig)
	require.Nil(t, st.ImplementationsDeployment)
	require.Nil(t, st.SuperchainDeployment)
}

func TestBuildContinuationDCI_RejectsInvalidCommittedPermissionedAnchor(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	for _, gameType := range []opcm.GameType{opcm.GameTypePermissionedCannon, opcm.GameTypeSuperPermissioned} {
		t.Run(fmt.Sprint(gameType), func(t *testing.T) {
			_, _, st := continuationDCITestInputs(chainID, gameType)
			st.Chains[0].StartingAnchorRoot.Root = common.Hash{}
			_, err := BuildContinuationDCI(chainID, st)
			require.ErrorContains(t, err, "no valid starting anchor")
		})
	}
}

func TestBuildContinuationDCI_FailClosedGates(t *testing.T) {
	chainID := common.HexToHash("0x0300")
	otherChainID := common.HexToHash("0x0301")

	tests := []struct {
		name       string
		mutate     func(*state.Intent, *state.ChainIntent, *state.State)
		wantErrors []string
	}{
		{
			name: "gate 1 requires prepared state",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.PreparedDeployment = nil
			},
			wantErrors: []string{"op-deployer prepare"},
		},
		{
			name: "gate 2 requires CREATE2 salt",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Create2Salt = common.Hash{}
			},
			wantErrors: []string{"CREATE2 salt", "op-deployer prepare"},
		},
		{
			name: "gate 3 requires sender pin",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.PreparedDeployment.Deployer = common.Address{}
			},
			wantErrors: []string{"predicted sender", "op-deployer prepare"},
		},
		{
			name: "gate 4 requires OPCM pin",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.PreparedDeployment.OPCM = common.Address{}
			},
			wantErrors: []string{"predicted OPCM", "op-deployer prepare"},
		},
		{
			name: "gate 5 requires superchain config",
			mutate: func(intent *state.Intent, _ *state.ChainIntent, _ *state.State) {
				intent.SuperchainConfigProxy = nil
			},
			wantErrors: []string{"intent.superchainConfigProxy must be set"},
		},
		{
			name: "gate 5 rejects zero superchain config",
			mutate: func(intent *state.Intent, _ *state.ChainIntent, _ *state.State) {
				intent.SuperchainConfigProxy = ptr.New(common.Address{})
			},
			wantErrors: []string{"intent.superchainConfigProxy must be set"},
		},
		{
			name: "gate 6 binds chain state",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].ID = otherChainID
			},
			wantErrors: []string{"state prepared for chain", "chain not found", "op-deployer prepare"},
		},
		{
			name: "gate 6 binds prepared chain",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.PreparedDeployment.Chains[0].ID = otherChainID
			},
			wantErrors: []string{"prepared chain not found"},
		},
		{
			name: "gate 7 requires prepared game type",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].InitialGameType = nil
			},
			wantErrors: []string{"no initial game type recorded by prepare", "op-deployer prepare"},
		},
		{
			name: "gate 7 rejects game type drift",
			mutate: func(_ *state.Intent, chain *state.ChainIntent, _ *state.State) {
				chain.DeployOverrides["respectedGameType"] = opcm.GameTypeSuperCannonKona
			},
			wantErrors: []string{"initial game type changed after prepare", "op-deployer prepare"},
		},
		{
			name: "gate 7 rejects unsupported prepared game type",
			mutate: func(_ *state.Intent, chain *state.ChainIntent, st *state.State) {
				const unknownGameType = uint32(999)
				chain.DeployOverrides["respectedGameType"] = unknownGameType
				st.Chains[0].InitialGameType = ptr.New(unknownGameType)
			},
			wantErrors: []string{"unsupported initial dispute game type 999", "op-deployer prepare"},
		},
		{
			name: "gate 9 requires committed prestate",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].Prestate = common.Hash{}
			},
			wantErrors: []string{"no prestate committed", "op-deployer prestate"},
		},
		{
			name: "gate 10 rejects reserved prestate",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].Prestate = opcm.PermissionedCannonFallbackPrestatePlaceholder
			},
			wantErrors: []string{"reserved permissioned prestate placeholder", "op-deployer prestate"},
		},
		{
			name: "gate 12 requires starting anchor proposal",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].StartingAnchorRoot = nil
			},
			wantErrors: []string{"starting anchor proposal", "proposal-producing stage"},
		},
		{
			name: "gate 12 rejects zero starting anchor root",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].StartingAnchorRoot.Root = common.Hash{}
			},
			wantErrors: []string{"starting anchor proposal", "proposal-producing stage"},
		},
		{
			name: "gate 12 rejects permissioned anchor placeholder",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].StartingAnchorRoot.Root = opcm.DefaultStartingAnchorRoot.Root
			},
			wantErrors: []string{"permissioned starting anchor placeholder", "proposal-producing stage"},
		},
		{
			name: "gate 12 rejects maximum anchor sequence",
			mutate: func(_ *state.Intent, _ *state.ChainIntent, st *state.State) {
				st.Chains[0].StartingAnchorRoot.L2SequenceNumber = math.MaxUint64
			},
			wantErrors: []string{"starting anchor sequence number that is too large", "proposal-producing stage"},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			intent, chain, st := continuationDCITestInputs(chainID, opcm.GameTypeCannonKona)
			tt.mutate(intent, chain, st)

			_, err := BuildContinuationDCI(chainID, st)
			require.Error(t, err)
			for _, want := range tt.wantErrors {
				require.ErrorContains(t, err, want)
			}
		})
	}
}

func TestBuildContinuationDCI_UsesLateBoundPrestate(t *testing.T) {
	chainID := common.HexToHash("0x0300")

	tests := []struct {
		name      string
		configure func(*state.Intent, *state.ChainIntent, common.Hash)
	}{
		{
			name: "no override uses committed value instead of the default",
		},
		{
			name: "agreeing chain override",
			configure: func(_ *state.Intent, chain *state.ChainIntent, prestate common.Hash) {
				chain.DeployOverrides[state.FaultGameAbsolutePrestateOverrideKey] = prestate
			},
		},
		{
			name: "agreeing global override",
			configure: func(intent *state.Intent, _ *state.ChainIntent, prestate common.Hash) {
				intent.GlobalDeployOverrides[state.FaultGameAbsolutePrestateOverrideKey] = prestate
			},
		},
		{
			name: "differing chain override",
			configure: func(_ *state.Intent, chain *state.ChainIntent, _ common.Hash) {
				chain.DeployOverrides[state.FaultGameAbsolutePrestateOverrideKey] = common.HexToHash("0x99")
			},
		},
		{
			name: "differing global override",
			configure: func(intent *state.Intent, _ *state.ChainIntent, _ common.Hash) {
				intent.GlobalDeployOverrides[state.FaultGameAbsolutePrestateOverrideKey] = common.HexToHash("0x99")
			},
		},
		{
			name: "chain override shadows differing global override",
			configure: func(intent *state.Intent, chain *state.ChainIntent, prestate common.Hash) {
				intent.GlobalDeployOverrides[state.FaultGameAbsolutePrestateOverrideKey] = common.HexToHash("0x99")
				chain.DeployOverrides[state.FaultGameAbsolutePrestateOverrideKey] = prestate
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			intent, chain, st := continuationDCITestInputs(chainID, opcm.GameTypeCannonKona)
			prestate := st.Chains[0].Prestate
			require.NotEqual(t, standard.DisputeAbsolutePrestate, prestate)
			if tt.configure != nil {
				tt.configure(intent, chain, prestate)
			}

			got, err := BuildContinuationDCI(chainID, st)
			require.NoError(t, err)
			require.Equal(t, prestate, got.DisputeAbsolutePrestate)
		})
	}
}

func TestBuildContinuationDCI_LosslessAnchorSequenceTransport(t *testing.T) {
	chainID := common.HexToHash("0x0300")

	t.Run("uint64 max minus one is transported exactly", func(t *testing.T) {
		_, _, st := continuationDCITestInputs(chainID, opcm.GameTypeCannonKona)
		st.Chains[0].StartingAnchorRoot.L2SequenceNumber = math.MaxUint64 - 1

		got, err := BuildContinuationDCI(chainID, st)
		require.NoError(t, err)
		require.Equal(
			t,
			new(big.Int).SetUint64(math.MaxUint64-1),
			got.StartingAnchorRoot.L2SequenceNumber,
		)
	})

	t.Run("uint64 max is rejected by the generic transport bound", func(t *testing.T) {
		_, _, st := continuationDCITestInputs(chainID, opcm.GameTypeCannonKona)
		st.Chains[0].StartingAnchorRoot.L2SequenceNumber = math.MaxUint64

		_, err := BuildContinuationDCI(chainID, st)
		require.ErrorContains(t, err, "starting anchor sequence number that is too large")
	})
}

func continuationDCITestInputs(
	chainID common.Hash,
	gameType opcm.GameType,
) (*state.Intent, *state.ChainIntent, *state.State) {
	opcmAddr := common.HexToAddress("0x2222222222222222222222222222222222222222")
	superchainConfig := common.HexToAddress("0x3333333333333333333333333333333333333333")
	predictSender := common.HexToAddress("0x4444444444444444444444444444444444444444")
	intentOPCMAddr := common.HexToAddress("0x5555555555555555555555555555555555555555")
	chain := &state.ChainIntent{
		ID: chainID,
		Roles: state.ChainRoles{
			L1ProxyAdminOwner: common.HexToAddress("0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
			SystemConfigOwner: common.HexToAddress("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
			Batcher:           common.HexToAddress("0xCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC"),
			UnsafeBlockSigner: common.HexToAddress("0xDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD"),
			Proposer:          common.HexToAddress("0xEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE"),
			Challenger:        common.HexToAddress("0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF"),
		},
		GasLimit: 60_000_000,
		DeployOverrides: map[string]any{
			"respectedGameType": gameType,
		},
	}
	if gameType == opcm.GameTypeZKDisputeGame {
		chain.DeployOverrides["zkGameChallengerBond"] = "0xde0b6b3a7640000"
	}
	intent := &state.Intent{
		SuperchainConfigProxy: &superchainConfig,
		OPCMAddress:           &intentOPCMAddr,
		GlobalDeployOverrides: make(map[string]any),
		Chains:                []*state.ChainIntent{chain},
	}
	st := &state.State{
		PreparedDeployment: &state.PreparedDeployment{
			Intent:   intent,
			Deployer: predictSender,
			OPCM:     opcmAddr,
			Chains:   []*state.PreparedChainState{{ID: chainID}},
		},
		Create2Salt:               common.HexToHash("0x1234567890123456789012345678901234567890123456789012345678901234"),
		ImplementationsDeployment: nil,
		SuperchainDeployment:      nil,
		Chains: []*state.ChainState{{
			ID:              chainID,
			Prestate:        common.HexToHash("0x1111111111111111111111111111111111111111111111111111111111111111"),
			InitialGameType: ptr.New(uint32(gameType)),
			StartingAnchorRoot: &state.StartingAnchorProposal{
				Root:             common.HexToHash("0x3333333333333333333333333333333333333333333333333333333333333333"),
				L2SequenceNumber: 42,
			},
		}},
	}
	return intent, chain, st
}

func TestResolvePreparedGameType(t *testing.T) {
	chainID := common.HexToHash("0x01")

	t.Run("requires recorded type", func(t *testing.T) {
		_, err := ResolvePreparedGameType(
			&state.ChainIntent{ID: chainID},
			&state.ChainState{ID: chainID},
			uint32(opcm.GameTypePermissionedCannon),
		)
		require.ErrorContains(t, err, "no initial game type recorded by prepare")
		require.ErrorContains(t, err, "rerun op-deployer prepare")
	})

	for _, gameType := range []opcm.GameType{
		opcm.GameTypePermissionedCannon,
		opcm.GameTypeSuperPermissioned,
		opcm.GameTypeCannonKona,
		opcm.GameTypeSuperCannonKona,
	} {
		t.Run(initialGameTypeName(uint32(gameType)), func(t *testing.T) {
			chain := &state.ChainIntent{ID: chainID}
			chainState := &state.ChainState{
				ID:              chainID,
				InitialGameType: ptr.New(uint32(gameType)),
			}

			got, err := ResolvePreparedGameType(chain, chainState, uint32(gameType))
			require.NoError(t, err)
			require.Equal(t, uint32(gameType), got)
		})
	}

	t.Run("rejects drift with names and numbers", func(t *testing.T) {
		chain := &state.ChainIntent{ID: chainID}
		chainState := &state.ChainState{
			ID:              chainID,
			InitialGameType: ptr.New(uint32(opcm.GameTypePermissionedCannon)),
		}

		_, err := ResolvePreparedGameType(chain, chainState, uint32(opcm.GameTypeCannonKona))
		require.ErrorContains(t, err, "prepared PERMISSIONED_CANNON (1)")
		require.ErrorContains(t, err, "intent CANNON_KONA (8)")
		require.ErrorContains(t, err, "rerun op-deployer prepare")
	})
}

func TestResolveChainProofParams(t *testing.T) {
	t.Run("uses defaults", func(t *testing.T) {
		got, err := ResolveChainProofParams(&state.Intent{}, &state.ChainIntent{})
		require.NoError(t, err)
		require.Equal(t, state.ChainProofParams{
			DisputeGameType:                 standard.DisputeGameType,
			DisputeAbsolutePrestate:         standard.DisputeAbsolutePrestate,
			DisputeMaxGameDepth:             standard.DisputeMaxGameDepth,
			DisputeSplitDepth:               standard.DisputeSplitDepth,
			DisputeClockExtension:           standard.DisputeClockExtension,
			DisputeMaxClockDuration:         standard.DisputeMaxClockDuration,
			ProofMaturityDelaySeconds:       standard.ProofMaturityDelaySeconds,
			DisputeGameFinalityDelaySeconds: standard.DisputeGameFinalityDelaySeconds,
			WithdrawalDelaySeconds:          standard.WithdrawalDelaySeconds,
		}, got)
	})

	t.Run("per-chain delays override global", func(t *testing.T) {
		intent := &state.Intent{GlobalDeployOverrides: map[string]any{
			"proofMaturityDelaySeconds":       uint64(2 * 86400),
			"disputeGameFinalityDelaySeconds": uint64(86400),
			"faultGameWithdrawalDelay":        uint64(86400),
		}}
		chain := &state.ChainIntent{DeployOverrides: map[string]any{
			"proofMaturityDelaySeconds": uint64(3 * 86400),
			"faultGameWithdrawalDelay":  uint64(2 * 86400),
		}}

		got, err := ResolveChainProofParams(intent, chain)
		require.NoError(t, err)
		require.Equal(t, uint64(3*86400), got.ProofMaturityDelaySeconds)
		require.Equal(t, uint64(86400), got.DisputeGameFinalityDelaySeconds)
		require.Equal(t, uint64(2*86400), got.WithdrawalDelaySeconds)
	})

	t.Run("chain overrides global", func(t *testing.T) {
		globalPrestate := common.HexToHash("0x11")
		intent := &state.Intent{GlobalDeployOverrides: map[string]any{
			"respectedGameType":                        opcm.GameTypeCannonKona,
			state.FaultGameAbsolutePrestateOverrideKey: globalPrestate,
			"faultGameMaxDepth":                        uint64(101),
		}}
		chain := &state.ChainIntent{DeployOverrides: map[string]any{
			"respectedGameType": opcm.GameTypeSuperCannonKona,
			"faultGameMaxDepth": uint64(202),
		}}

		got, err := ResolveChainProofParams(intent, chain)
		require.NoError(t, err)
		require.Equal(t, uint32(opcm.GameTypeSuperCannonKona), got.DisputeGameType)
		require.Equal(t, globalPrestate, got.DisputeAbsolutePrestate)
		require.Equal(t, uint64(202), got.DisputeMaxGameDepth)
	})

	t.Run("rejects malformed absolute prestate", func(t *testing.T) {
		intent := &state.Intent{GlobalDeployOverrides: map[string]any{
			state.FaultGameAbsolutePrestateOverrideKey: "not-a-hash",
		}}

		_, err := ResolveChainProofParams(intent, &state.ChainIntent{})
		require.Error(t, err)
	})
}

func TestResolveInitialDeployRequirements(t *testing.T) {
	tests := []struct {
		name     string
		gameType uint32
		want     InitialDeployRequirements
		wantErr  string
	}{
		{
			name:     "CANNON",
			gameType: uint32(opcm.GameTypeCannon),
			wantErr:  "unsupported initial dispute game type 0",
		},
		{
			name:     "PERMISSIONED_CANNON",
			gameType: uint32(opcm.GameTypePermissionedCannon),
			want:     InitialDeployRequirements{},
		},
		{
			name:     "SUPER_PERMISSIONED",
			gameType: uint32(opcm.GameTypeSuperPermissioned),
			want:     InitialDeployRequirements{},
		},
		{
			name:     "CANNON_KONA",
			gameType: uint32(opcm.GameTypeCannonKona),
			want: InitialDeployRequirements{
				Permissionless:   true,
				RequiresPrestate: true,
			},
		},
		{
			name:     "SUPER_CANNON_KONA",
			gameType: uint32(opcm.GameTypeSuperCannonKona),
			want: InitialDeployRequirements{
				Permissionless:   true,
				RequiresPrestate: true,
			},
		},
		{
			name:     "ZK_DISPUTE_GAME",
			gameType: uint32(opcm.GameTypeZKDisputeGame),
			want: InitialDeployRequirements{
				Permissionless:   true,
				RequiresPrestate: true,
			},
		},
		{
			name:     "unknown",
			gameType: math.MaxUint32,
			wantErr:  fmt.Sprintf("unsupported initial dispute game type %d", uint32(math.MaxUint32)),
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, err := ResolveInitialDeployRequirements(tt.gameType)
			if tt.wantErr != "" {
				require.ErrorContains(t, err, tt.wantErr)
				require.Zero(t, got)
				return
			}
			require.NoError(t, err)
			require.Equal(t, tt.want, got)
			if got.Permissionless {
				require.True(t, got.RequiresPrestate)
			}
		})
	}
}

func TestValidateInitialGameTypeForOPCM(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")

	// Mirrors DeployOPChain.s.sol: GameTypes.isSuperGame(gameType) == isSuperRoot.
	tests := []struct {
		gameType opcm.GameType
		superOK  bool
	}{
		{opcm.GameTypePermissionedCannon, false},
		{opcm.GameTypeCannonKona, false},
		{opcm.GameTypeSuperPermissioned, true},
		{opcm.GameTypeSuperCannonKona, true},
		{opcm.GameTypeZKDisputeGame, true},
	}
	for _, tt := range tests {
		t.Run(initialGameTypeName(uint32(tt.gameType)), func(t *testing.T) {
			require.NoError(t, ValidateInitialGameTypeForOPCM(uint32(tt.gameType), tt.superOK, opcmAddr))

			err := ValidateInitialGameTypeForOPCM(uint32(tt.gameType), !tt.superOK, opcmAddr)
			require.ErrorContains(t, err, initialGameTypeName(uint32(tt.gameType)))
			require.ErrorContains(t, err, "is not deployable by the OPCM")
			require.ErrorContains(t, err, opcmAddr.Hex())
			if tt.superOK {
				require.ErrorContains(t, err, "SUPER_ROOT_GAMES_MIGRATION disabled")
				require.ErrorContains(t, err, "CANNON_KONA (8) or PERMISSIONED_CANNON (1)")
			} else {
				require.ErrorContains(t, err, "SUPER_ROOT_GAMES_MIGRATION enabled")
				require.ErrorContains(t, err, "SUPER_CANNON_KONA (9) or ZK_DISPUTE_GAME (10) or SUPER_PERMISSIONED (5)")
			}
		})
	}

	t.Run("unsupported selector", func(t *testing.T) {
		for _, superRoot := range []bool{false, true} {
			err := ValidateInitialGameTypeForOPCM(uint32(opcm.GameTypeCannon), superRoot, opcmAddr)
			require.ErrorContains(t, err, "unsupported initial dispute game type 0")
		}
	})
}

func TestValidateInitialGameTypeSet(t *testing.T) {
	tests := []struct {
		name      string
		gameTypes []uint32
		wantErr   string
	}{
		{name: "empty"},
		{
			name:      "all CANNON_KONA",
			gameTypes: []uint32{uint32(opcm.GameTypeCannonKona), uint32(opcm.GameTypeCannonKona)},
		},
		{
			name:      "all SUPER_CANNON_KONA",
			gameTypes: []uint32{uint32(opcm.GameTypeSuperCannonKona), uint32(opcm.GameTypeSuperCannonKona)},
		},
		{
			name:      "all PERMISSIONED_CANNON",
			gameTypes: []uint32{uint32(opcm.GameTypePermissionedCannon), uint32(opcm.GameTypePermissionedCannon)},
		},
		{
			// These two need opposite settings of the OPCM's SUPER_ROOT_GAMES_MIGRATION bit.
			name: "mixed",
			gameTypes: []uint32{
				uint32(opcm.GameTypeCannonKona),
				uint32(opcm.GameTypeSuperCannonKona),
			},
			wantErr: "an intent can have only one permissionless initial game type (CANNON_KONA, SUPER_CANNON_KONA or ZK_DISPUTE_GAME)",
		},
		{
			name: "CANNON_KONA alongside ZK_DISPUTE_GAME",
			gameTypes: []uint32{
				uint32(opcm.GameTypeCannonKona),
				uint32(opcm.GameTypeZKDisputeGame),
			},
			wantErr: "an intent can have only one permissionless initial game type (CANNON_KONA, SUPER_CANNON_KONA or ZK_DISPUTE_GAME)",
		},
		{
			// Both use SuperV1 anchors, but a Kona prestate is not a ZK verification key.
			name: "SUPER_CANNON_KONA alongside ZK_DISPUTE_GAME",
			gameTypes: []uint32{
				uint32(opcm.GameTypeSuperCannonKona),
				uint32(opcm.GameTypeZKDisputeGame),
			},
			wantErr: "an intent can have only one permissionless initial game type (CANNON_KONA, SUPER_CANNON_KONA or ZK_DISPUTE_GAME)",
		},
		{
			name: "SUPER_PERMISSIONED alongside ZK_DISPUTE_GAME",
			gameTypes: []uint32{
				uint32(opcm.GameTypeSuperPermissioned),
				uint32(opcm.GameTypeZKDisputeGame),
				uint32(opcm.GameTypeZKDisputeGame),
			},
		},
		{
			// Allowed: the OPCM bit promotes the permissioned chain to SUPER_PERMISSIONED.
			name: "PERMISSIONED_CANNON alongside SUPER_CANNON_KONA",
			gameTypes: []uint32{
				uint32(opcm.GameTypePermissionedCannon),
				uint32(opcm.GameTypeSuperCannonKona),
			},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			err := ValidateInitialGameTypeSet(tt.gameTypes)
			if tt.wantErr != "" {
				require.EqualError(t, err, tt.wantErr)
				return
			}
			require.NoError(t, err)
		})
	}
}

func TestIsSuperGameType(t *testing.T) {
	tests := []struct {
		name     string
		gameType opcm.GameType
		expected bool
	}{
		{name: "SUPER_CANNON_KONA", gameType: opcm.GameTypeSuperCannonKona, expected: true},
		{name: "CANNON_KONA", gameType: opcm.GameTypeCannonKona, expected: false},
		{name: "PERMISSIONED_CANNON", gameType: opcm.GameTypePermissionedCannon, expected: false},
		{name: "SUPER_PERMISSIONED", gameType: opcm.GameTypeSuperPermissioned, expected: true},
		{name: "ZK_DISPUTE_GAME", gameType: opcm.GameTypeZKDisputeGame, expected: true},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			require.Equal(t, tt.expected, IsSuperGameType(uint32(tt.gameType)))
		})
	}
}

func TestBuildDeployOPChainInputCannonAbsolutePrestate(t *testing.T) {
	selectedPrestate := common.HexToHash("0x1234")
	tests := []struct {
		name     string
		gameType opcm.GameType
		want     common.Hash
	}{
		{
			name:     "PERMISSIONED_CANNON mirrors selected prestate",
			gameType: opcm.GameTypePermissionedCannon,
			want:     selectedPrestate,
		},
		{
			name:     "CANNON_KONA uses canonical fallback",
			gameType: opcm.GameTypeCannonKona,
			want:     opcm.PermissionedCannonFallbackPrestatePlaceholder,
		},
		{
			name:     "SUPER_CANNON_KONA leaves unread field zero",
			gameType: opcm.GameTypeSuperCannonKona,
			want:     common.Hash{},
		},
		{
			name:     "SUPER_PERMISSIONED leaves unread field zero",
			gameType: opcm.GameTypeSuperPermissioned,
			want:     common.Hash{},
		},
		{
			name:     "ZK_DISPUTE_GAME leaves unread field zero",
			gameType: opcm.GameTypeZKDisputeGame,
			want:     common.Hash{},
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			proofParams := state.ChainProofParams{
				DisputeGameType:         uint32(tt.gameType),
				DisputeAbsolutePrestate: selectedPrestate,
			}
			got := BuildDeployOPChainInput(
				proofParams,
				state.ChainRoles{},
				common.Address{},
				common.Address{},
				common.Hash{},
				"",
				0,
				opcm.Proposal{},
				&state.ChainIntent{},
				new(big.Int),
			)

			require.Equal(t, uint32(tt.gameType), got.DisputeGameType)
			require.Equal(t, selectedPrestate, got.DisputeAbsolutePrestate)
			require.Equal(t, tt.want, got.CannonAbsolutePrestate)
			if tt.gameType == opcm.GameTypeCannonKona {
				require.NotEqual(t, got.DisputeAbsolutePrestate, got.CannonAbsolutePrestate)
			}
		})
	}
}

func TestShouldDeployOPChain(t *testing.T) {
	chainID := common.HexToHash("0x0a")
	other := common.HexToHash("0x0b")

	t.Run("absent chain is deployed", func(t *testing.T) {
		require.True(t, shouldDeployOPChain(&state.State{}, chainID))
	})

	t.Run("deployed chain is skipped", func(t *testing.T) {
		st := &state.State{Chains: []*state.ChainState{{ID: chainID, Deployed: ptr.New(true)}}}
		require.False(t, shouldDeployOPChain(st, chainID))
	})

	t.Run("predicted-only chain is still deployed", func(t *testing.T) {
		// prepare writes the chain with Deployed=false; apply/continue must still
		// broadcast it.
		st := &state.State{Chains: []*state.ChainState{{ID: chainID, Deployed: ptr.New(false)}}}
		require.True(t, shouldDeployOPChain(st, chainID))
	})

	t.Run("legacy chain without deployed flag is skipped", func(t *testing.T) {
		// States written by older pipelines have no Deployed field, so it decodes
		// to nil. Those chains were already deployed.
		st := &state.State{Chains: []*state.ChainState{{ID: chainID, Deployed: nil}}}
		require.False(t, shouldDeployOPChain(st, chainID))
	})

	t.Run("only matches the requested chain id", func(t *testing.T) {
		st := &state.State{Chains: []*state.ChainState{{ID: other, Deployed: ptr.New(true)}}}
		require.True(t, shouldDeployOPChain(st, chainID))
	})
}

func TestDeployOPChain_WithForge(t *testing.T) {
	ctx := context.Background()
	tmpDir := t.TempDir()

	embeddedArtifactsFS, err := artifacts.ExtractEmbedded(tmpDir)
	require.NoError(t, err)

	forgeClient := testutil.NewForgeClient(t, fmt.Sprintf("%v", embeddedArtifactsFS))

	lgr := testlog.Logger(t, slog.LevelInfo)
	anvil, err := devnet.NewAnvil(lgr)
	require.NoError(t, err)
	require.NoError(t, anvil.Start())
	t.Cleanup(func() {
		require.NoError(t, anvil.Stop())
	})

	l1RPCUrl := anvil.RPCUrl()
	privateKey := "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80"

	l1RPC, err := rpc.Dial(l1RPCUrl)
	require.NoError(t, err)
	l1Client := ethclient.NewClient(l1RPC)

	chainID := common.HexToHash("0x0000000000000000000000000000000000000000000000000000000000000300")
	salt := common.HexToHash("0x1234567890123456789012345678901234567890123456789012345678901234")

	// Create test input
	intent := &state.Intent{
		GlobalDeployOverrides: make(map[string]any),
		Chains: []*state.ChainIntent{
			{
				ID: chainID,
				Roles: state.ChainRoles{
					L1ProxyAdminOwner: common.Address{'A'},
					SystemConfigOwner: common.Address{'B'},
					Batcher:           common.Address{'C'},
					UnsafeBlockSigner: common.Address{'D'},
					Proposer:          common.Address{'E'},
					Challenger:        common.Address{'F'},
				},
				GasLimit: 60_000_000,
			},
		},
		SuperchainRoles: &addresses.SuperchainRoles{
			SuperchainProxyAdminOwner: common.Address{'S'},
			SuperchainGuardian:        common.Address{'G'},
			Challenger:                common.HexToAddress("0xEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE"),
		},
	}

	st := &state.State{
		Version:     1,
		Create2Salt: salt,
	}

	pEnv := &Env{
		Logger:      lgr,
		L1Client:    l1Client,
		Forge:       &opcm.ForgeEnv{Client: forgeClient, Context: ctx, L1RPCUrl: l1RPCUrl, PrivateKey: privateKey},
		Context:     ctx,
		StateWriter: NoopStateWriter(),
	}

	err = DeploySuperchain(pEnv, intent, st)
	require.NoError(t, err)

	// DeployImplementations requires a raw SP1 verifier contract on the L1 that Forge broadcasts to.
	deployerKey, err := crypto.HexToECDSA(privateKey)
	require.NoError(t, err)
	_, afacts := testutil.LocalArtifacts(t)
	intent.GlobalDeployOverrides["sp1Verifier"] = testutil.DeployMockSP1Verifier(t, l1Client, deployerKey, afacts)

	err = DeployImplementations(pEnv, intent, st)
	require.NoError(t, err)

	err = DeployOPChain(pEnv, intent, st, chainID)
	require.NoError(t, err)

	require.Len(t, st.Chains, 1)
	require.Equal(t, chainID, st.Chains[0].ID)

	chainState := st.Chains[0]
	require.NotEqual(t, common.Address{}, chainState.OpChainContracts.OpChainProxyAdminImpl)
	require.NotEqual(t, common.Address{}, chainState.OpChainContracts.AddressManagerImpl)
	require.NotEqual(t, common.Address{}, chainState.OpChainContracts.L1Erc721BridgeProxy)
	require.NotEqual(t, common.Address{}, chainState.OpChainContracts.SystemConfigProxy)
	require.NotEqual(t, common.Address{}, chainState.OpChainContracts.OptimismMintableErc20FactoryProxy)
	require.NotEqual(t, common.Address{}, chainState.OpChainContracts.L1StandardBridgeProxy)
	require.NotEqual(t, common.Address{}, chainState.OpChainContracts.L1CrossDomainMessengerProxy)

	startingAnchorRoot := opcm.Proposal{
		Root:             common.HexToHash("0x02f4397b2de6fce03b3f9982378c2b4c4deff9c92c662dcc6f9643267aeb5e47"),
		L2SequenceNumber: big.NewInt(1234),
	}
	secondChainID := common.BigToHash(new(big.Int).Add(chainID.Big(), big.NewInt(1)))
	secondDCI := opcm.DeployOPChainInput{
		OpChainProxyAdminOwner:          common.Address{'A'},
		SystemConfigOwner:               common.Address{'B'},
		Batcher:                         common.Address{'C'},
		UnsafeBlockSigner:               common.Address{'D'},
		Proposer:                        common.Address{'E'},
		Challenger:                      common.Address{'F'},
		BasefeeScalar:                   standard.BasefeeScalar,
		BlobBaseFeeScalar:               standard.BlobBaseFeeScalar,
		L2ChainId:                       secondChainID.Big(),
		Opcm:                            st.ImplementationsDeployment.OpcmV2Impl,
		SaltMixer:                       "starting-anchor-root-regression",
		GasLimit:                        60_000_000,
		DisputeGameType:                 standard.DisputeGameType,
		DisputeAbsolutePrestate:         standard.DisputeAbsolutePrestate,
		StartingAnchorRoot:              startingAnchorRoot,
		CannonAbsolutePrestate:          standard.DisputeAbsolutePrestate,
		DisputeMaxGameDepth:             new(big.Int).SetUint64(standard.DisputeMaxGameDepth),
		DisputeSplitDepth:               new(big.Int).SetUint64(standard.DisputeSplitDepth),
		DisputeClockExtension:           standard.DisputeClockExtension,
		DisputeMaxClockDuration:         standard.DisputeMaxClockDuration,
		AllowCustomDisputeParameters:    false,
		ZkMaxChallengeDuration:          0,
		ZkMaxProveDuration:              0,
		ZkChallengerBond:                new(big.Int),
		OperatorFeeScalar:               0,
		OperatorFeeConstant:             0,
		SuperchainConfig:                st.SuperchainDeployment.SuperchainConfigProxy,
		UseCustomGasToken:               false,
		ProofMaturityDelaySeconds:       new(big.Int).SetUint64(standard.ProofMaturityDelaySeconds),
		DisputeGameFinalityDelaySeconds: new(big.Int).SetUint64(standard.DisputeGameFinalityDelaySeconds),
		WithdrawalDelaySeconds:          new(big.Int).SetUint64(standard.WithdrawalDelaySeconds),
		BridgeHook:                      common.Address{},
	}
	beforeExecution, err := json.Marshal(st)
	require.NoError(t, err)

	deploymentResult, err := ExecuteOPChainDeployment(pEnv, st, secondChainID, secondDCI, st.ImplementationsDeployment)
	require.NoError(t, err)
	afterExecution, err := json.Marshal(st)
	require.NoError(t, err)
	require.Equal(t, beforeExecution, afterExecution)

	getStartingAnchorRoot := w3.MustNewFunc("getStartingAnchorRoot()", "(bytes32 root, uint256 l2SequenceNumber)")
	callData, err := getStartingAnchorRoot.EncodeArgs()
	require.NoError(t, err)
	result, err := l1Client.CallContract(ctx, ethereum.CallMsg{
		To:   &deploymentResult.contracts.AnchorStateRegistryProxy,
		Data: callData,
	}, nil)
	require.NoError(t, err)
	var actualAnchorRoot opcm.Proposal
	require.NoError(t, getStartingAnchorRoot.DecodeReturns(result, &actualAnchorRoot))
	require.Equal(t, startingAnchorRoot.Root, actualAnchorRoot.Root)
	require.Equal(t, startingAnchorRoot.L2SequenceNumber, actualAnchorRoot.L2SequenceNumber)

	require.NoError(t, RecordOPChainDeployment(st, deploymentResult))
	secondChain, err := st.Chain(secondChainID)
	require.NoError(t, err)
	require.True(t, *secondChain.Deployed)
}

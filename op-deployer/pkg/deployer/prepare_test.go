package deployer

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"log/slog"
	"math"
	"math/big"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"testing"

	"github.com/ethereum-optimism/optimism/op-chain-ops/addresses"
	"github.com/ethereum-optimism/optimism/op-chain-ops/foundry"
	"github.com/ethereum-optimism/optimism/op-chain-ops/genesis"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/artifacts"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/integration_test/shared"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/opcm"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/pipeline"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/standard"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/standard/registry"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/state"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/testutil"
	"github.com/ethereum-optimism/optimism/op-node/rollup"
	"github.com/ethereum-optimism/optimism/op-service/bigs"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/ptr"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
	"github.com/ethereum-optimism/optimism/op-service/testutils/devnet"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/ethclient"
	"github.com/ethereum/go-ethereum/rpc"
	"github.com/holiman/uint256"
	"github.com/stretchr/testify/require"
	"github.com/urfave/cli/v2"
)

const (
	testL1RPCUrl = "http://localhost:8545"
	testPrivKey  = "0000000000000000000000000000000000000000000000000000000000000001"
)

// newPrepareCtx builds a CLI context with the prepare flags applied and the
// given private key + a test L1 RPC URL set.
func newPrepareCtx(t *testing.T, privKey string) *cli.Context {
	t.Helper()

	app := cli.NewApp()
	flagSet := flag.NewFlagSet("test-prepare", flag.ContinueOnError)
	for _, f := range PrepareFlags {
		require.NoError(t, f.Apply(flagSet))
	}
	require.NoError(t, flagSet.Set(PrivateKeyFlagName, privKey))
	require.NoError(t, flagSet.Set(L1RPCURLFlagName, testL1RPCUrl))

	return cli.NewContext(app, flagSet, nil)
}

func TestNewPrepareConfig_FlagsPassed(t *testing.T) {
	cfg := newPrepareConfig(newPrepareCtx(t, testPrivKey), log.NewLogger(log.DiscardHandler()))
	require.Equal(t, testPrivKey, cfg.PrivateKey)
	require.Equal(t, testL1RPCUrl, cfg.L1RPCUrl)
	require.Zero(t, cfg.GenesisTimeOffset,
		"genesis time offset must default to the anchor timestamp when the flag is not passed")
}

func TestNewPrepareConfig_GenesisTimeOffsetOverride(t *testing.T) {
	cliCtx := newPrepareCtx(t, testPrivKey)
	require.NoError(t, cliCtx.Set(GenesisTimeOffsetFlagName, "7200"))
	cfg := newPrepareConfig(cliCtx, log.NewLogger(log.DiscardHandler()))
	require.EqualValues(t, 7200, cfg.GenesisTimeOffset)
}

func TestMakePredictionInput(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	salt := common.HexToHash("0xcccc000000000000000000000000000000000000000000000000000000000003")
	chainID := common.HexToHash("0x000000000000000000000000000000000000000000000000000000000000000a")

	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
	}
	st := &state.State{Create2Salt: salt}
	chain := &state.ChainIntent{ID: chainID} // GasLimit unset -> defaulted

	dci, err := makePredictionInput(intent, st, chain)
	require.NoError(t, err)

	// Committed values are passed through verbatim so the prediction matches the
	// eventual broadcast.
	require.Equal(t, opcmAddr, dci.Opcm)
	require.Equal(t, superchainConfig, dci.SuperchainConfig)
	require.Equal(t, salt.String(), dci.SaltMixer)
	require.Equal(t, chainID.Big(), dci.L2ChainId)
	require.Equal(t, standard.GasLimit, dci.GasLimit)

	// Roles are non-zero placeholders (they don't affect the predicted addresses,
	// but DeployOPChain.checkInput requires them set).
	for _, role := range []common.Address{
		dci.OpChainProxyAdminOwner, dci.SystemConfigOwner, dci.Batcher,
		dci.UnsafeBlockSigner, dci.Proposer, dci.Challenger,
	} {
		require.Equal(t, standard.PlaceholderAddress, role)
		require.NotEqual(t, common.Address{}, role)
	}

	// Permissioned predictions mirror the eventual broadcast values.
	require.Equal(t, standard.DisputeGameType, dci.DisputeGameType)
	require.Equal(t, opcm.DefaultStartingAnchorRoot.Root, dci.StartingAnchorRoot.Root)
	require.Equal(t, common.Big0, dci.StartingAnchorRoot.L2SequenceNumber)
	// The standard deploy selects SUPER_PERMISSIONED, which installs no CANNON_KONA fallback.
	require.Equal(t, common.Hash{}, dci.CannonAbsolutePrestate)
}

func TestMakePredictionInput_OwnsStartingAnchorSequenceNumber(t *testing.T) {
	opcmAddr := common.HexToAddress("0x01")
	superchainConfig := common.HexToAddress("0x02")
	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
	}
	st := &state.State{}
	chain := &state.ChainIntent{}

	first, err := makePredictionInput(intent, st, chain)
	require.NoError(t, err)
	second, err := makePredictionInput(intent, st, chain)
	require.NoError(t, err)

	require.Zero(t, first.StartingAnchorRoot.L2SequenceNumber.Sign())
	require.Zero(t, second.StartingAnchorRoot.L2SequenceNumber.Sign())
	require.NotSame(t, first.StartingAnchorRoot.L2SequenceNumber, second.StartingAnchorRoot.L2SequenceNumber)

	first.StartingAnchorRoot.L2SequenceNumber.SetUint64(1)
	require.Zero(t, second.StartingAnchorRoot.L2SequenceNumber.Sign())
}

func TestMakePredictionInput_GameTypeInputs(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	st := &state.State{Create2Salt: common.HexToHash("0x03")}
	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
	}

	tests := []struct {
		name                 string
		gameType             opcm.GameType
		usesPredictionAnchor bool
	}{
		{
			name:                 "CANNON_KONA",
			gameType:             opcm.GameTypeCannonKona,
			usesPredictionAnchor: true,
		},
		{
			name:                 "SUPER_CANNON_KONA",
			gameType:             opcm.GameTypeSuperCannonKona,
			usesPredictionAnchor: true,
		},
		{
			name:     "PERMISSIONED_CANNON",
			gameType: opcm.GameTypePermissionedCannon,
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			chain := &state.ChainIntent{
				ID:              common.HexToHash("0x0a"),
				DeployOverrides: map[string]any{"respectedGameType": tt.gameType},
			}

			dci, err := makePredictionInput(intent, st, chain)
			require.NoError(t, err)
			require.Equal(t, uint32(tt.gameType), dci.DisputeGameType)
			require.Equal(t, common.Big0, dci.StartingAnchorRoot.L2SequenceNumber)

			if tt.usesPredictionAnchor {
				require.Equal(t, predictionStartingAnchorRoot, dci.StartingAnchorRoot.Root)
			} else {
				require.Equal(t, opcm.DefaultStartingAnchorRoot.Root, dci.StartingAnchorRoot.Root)
			}

			switch tt.gameType {
			case opcm.GameTypeCannonKona:
				require.Equal(t, opcm.PermissionedCannonFallbackPrestatePlaceholder, dci.CannonAbsolutePrestate)
				require.NotEqual(t, dci.DisputeAbsolutePrestate, dci.CannonAbsolutePrestate)
			case opcm.GameTypeSuperCannonKona:
				require.Zero(t, dci.CannonAbsolutePrestate)
			default:
				require.Equal(t, dci.DisputeAbsolutePrestate, dci.CannonAbsolutePrestate)
			}
		})
	}
}

func TestMakePredictionInput_ZKGameParams(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	st := &state.State{Create2Salt: common.HexToHash("0x03")}
	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
	}
	zkChain := func(overrides map[string]any) *state.ChainIntent {
		overrides["respectedGameType"] = opcm.GameTypeZKDisputeGame
		return &state.ChainIntent{ID: common.HexToHash("0x0a"), DeployOverrides: overrides}
	}

	t.Run("bond with standard durations", func(t *testing.T) {
		dci, err := makePredictionInput(intent, st, zkChain(map[string]any{
			"zkGameChallengerBond": "0xde0b6b3a7640000",
		}))
		require.NoError(t, err)
		require.Equal(t, uint32(opcm.GameTypeZKDisputeGame), dci.DisputeGameType)
		require.Equal(t, predictionStartingAnchorRoot, dci.StartingAnchorRoot.Root)
		require.Zero(t, dci.CannonAbsolutePrestate)
		require.Equal(t, standard.ZKGameMaxChallengeDuration, dci.ZkMaxChallengeDuration)
		require.Equal(t, standard.ZKGameMaxProveDuration, dci.ZkMaxProveDuration)
		require.Equal(t, big.NewInt(1e18), dci.ZkChallengerBond)
	})

	t.Run("missing bond", func(t *testing.T) {
		_, err := makePredictionInput(intent, st, zkChain(map[string]any{}))
		require.ErrorContains(t, err, "zkGameChallengerBond")
	})

	t.Run("malformed bond", func(t *testing.T) {
		_, err := makePredictionInput(intent, st, zkChain(map[string]any{
			"zkGameChallengerBond": "1000000000000000000",
		}))
		require.ErrorContains(t, err, "invalid zkGameChallengerBond deploy override")
	})

	t.Run("bond from the global overrides", func(t *testing.T) {
		globalIntent := &state.Intent{
			OPCMAddress:           &opcmAddr,
			SuperchainConfigProxy: &superchainConfig,
			GlobalDeployOverrides: map[string]any{"zkGameChallengerBond": "0xde0b6b3a7640000"},
		}
		dci, err := makePredictionInput(globalIntent, st, zkChain(map[string]any{}))
		require.NoError(t, err)
		require.Equal(t, big.NewInt(1e18), dci.ZkChallengerBond)
	})

	t.Run("other game types ignore the ZK params", func(t *testing.T) {
		dci, err := makePredictionInput(intent, st, &state.ChainIntent{
			ID: common.HexToHash("0x0a"),
			DeployOverrides: map[string]any{
				"respectedGameType":    opcm.GameTypeSuperCannonKona,
				"zkGameChallengerBond": "unused",
			},
		})
		require.NoError(t, err)
		require.Zero(t, dci.ZkChallengerBond.Sign())
	})
}

func TestMakePredictionInput_RejectsInvalidInitialGameType(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
	}
	st := &state.State{Create2Salt: common.HexToHash("0x03")}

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
			chain := &state.ChainIntent{
				ID:              common.HexToHash("0x0a"),
				DeployOverrides: map[string]any{"respectedGameType": tt.gameType},
			}

			_, err := makePredictionInput(intent, st, chain)
			require.ErrorContains(t, err, tt.wantErr)
		})
	}
}

func TestMakePredictionInput_MissingRequiredAddresses(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	st := &state.State{Create2Salt: common.HexToHash("0x03")}
	chain := &state.ChainIntent{ID: common.HexToHash("0x0a")}

	_, err := makePredictionInput(&state.Intent{SuperchainConfigProxy: &superchainConfig}, st, chain)
	require.ErrorContains(t, err, "opcmAddress must be set")

	_, err = makePredictionInput(&state.Intent{OPCMAddress: &opcmAddr}, st, chain)
	require.ErrorContains(t, err, "superchainConfigProxy must be set")
}

func TestValidateL1ChainID(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			ID     any    `json:"id"`
			Method string `json:"method"`
		}
		require.NoError(t, json.NewDecoder(r.Body).Decode(&req))
		require.Equal(t, "eth_chainId", req.Method)
		w.Header().Set("Content-Type", "application/json")
		require.NoError(t, json.NewEncoder(w).Encode(map[string]any{
			"jsonrpc": "2.0",
			"id":      req.ID,
			"result":  "0x384", // 900
		}))
	}))
	defer srv.Close()

	l1RPC, err := rpc.Dial(srv.URL)
	require.NoError(t, err)
	defer l1RPC.Close()

	ctx := context.Background()
	require.NoError(t, validateL1ChainID(ctx, l1RPC, &state.Intent{L1ChainID: 900}))

	err = validateL1ChainID(ctx, l1RPC, &state.Intent{L1ChainID: 901})
	require.ErrorContains(t, err, "l1 chain ID mismatch: got 900, expected 901")
}

func TestCheckOPCMHasCode(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")

	newClient := func(t *testing.T, code string) *ethclient.Client {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			var req struct {
				ID     any    `json:"id"`
				Method string `json:"method"`
			}
			require.NoError(t, json.NewDecoder(r.Body).Decode(&req))
			require.Equal(t, "eth_getCode", req.Method)
			w.Header().Set("Content-Type", "application/json")
			require.NoError(t, json.NewEncoder(w).Encode(map[string]any{
				"jsonrpc": "2.0",
				"id":      req.ID,
				"result":  code,
			}))
		}))
		t.Cleanup(srv.Close)

		l1RPC, err := rpc.Dial(srv.URL)
		require.NoError(t, err)
		t.Cleanup(l1RPC.Close)
		return ethclient.NewClient(l1RPC)
	}

	ctx := context.Background()
	require.NoError(t, checkOPCMHasCode(ctx, newClient(t, "0x60806040"), opcmAddr))

	err := checkOPCMHasCode(ctx, newClient(t, "0x"), opcmAddr)
	require.ErrorContains(t, err, "no contract code at intent.opcmAddress")
	require.ErrorContains(t, err, opcmAddr.Hex())
}

func TestValidateInitialGameTypes(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")

	newIntent := func(gameTypes ...uint32) (*state.Intent, *state.State) {
		intent := &state.Intent{}
		st := &state.State{}
		for i, gameType := range gameTypes {
			id := common.BigToHash(big.NewInt(int64(i + 1)))
			intent.Chains = append(intent.Chains, &state.ChainIntent{
				ID:              id,
				DeployOverrides: map[string]any{"respectedGameType": gameType},
			})
			st.Chains = append(st.Chains, &state.ChainState{ID: id, Deployed: ptr.New(false)})
		}
		return intent, st
	}

	t.Run("accepts the family the OPCM installs", func(t *testing.T) {
		intent, st := newIntent(uint32(opcm.GameTypeSuperCannonKona), uint32(opcm.GameTypeSuperPermissioned))
		require.NoError(t, validateInitialGameTypes(intent, st, true, opcmAddr))

		intent, st = newIntent(uint32(opcm.GameTypeCannonKona), uint32(opcm.GameTypePermissionedCannon))
		require.NoError(t, validateInitialGameTypes(intent, st, false, opcmAddr))
	})

	t.Run("rejects the other family, naming the chain and the alternatives", func(t *testing.T) {
		intent, st := newIntent(uint32(opcm.GameTypeCannonKona))
		err := validateInitialGameTypes(intent, st, true, opcmAddr)
		require.ErrorContains(t, err, intent.Chains[0].ID.Hex())
		require.ErrorContains(t, err, "CANNON_KONA (8) is not deployable by the OPCM")
		require.ErrorContains(t, err, opcmAddr.Hex())
		require.ErrorContains(t, err, "SUPER_CANNON_KONA (9) or ZK_DISPUTE_GAME (10) or SUPER_PERMISSIONED (5)")
	})

	t.Run("skips chains already deployed", func(t *testing.T) {
		intent, st := newIntent(uint32(opcm.GameTypeCannonKona))
		st.Chains[0].Deployed = ptr.New(true)
		require.NoError(t, validateInitialGameTypes(intent, st, true, opcmAddr))
	})

	t.Run("validates a chain with no state entry yet", func(t *testing.T) {
		intent, _ := newIntent(uint32(opcm.GameTypeCannonKona))
		require.ErrorContains(
			t,
			validateInitialGameTypes(intent, &state.State{}, true, opcmAddr),
			"is not deployable by the OPCM",
		)
	})
}

func TestResolveSuperchainConfigProxy(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")

	ctx := context.Background()
	var l1RPC *rpc.Client

	// Unset -> rejected, naming the OPCM the intent pinned.
	intent := &state.Intent{OPCMAddress: &opcmAddr}
	err := resolveSuperchainConfigProxy(ctx, l1RPC, intent, opcmAddr)
	require.ErrorContains(t, err, "intent.superchainConfigProxy must be set")
	require.ErrorContains(t, err, opcmAddr.Hex())
	require.Nil(t, intent.SuperchainConfigProxy)

	// Already set -> left untouched.
	pinned := common.HexToAddress("0xdddd000000000000000000000000000000000004")
	intent = &state.Intent{OPCMAddress: &opcmAddr, SuperchainConfigProxy: &pinned}
	require.NoError(t, resolveSuperchainConfigProxy(ctx, l1RPC, intent, opcmAddr))
	require.Equal(t, pinned, *intent.SuperchainConfigProxy)
}

func TestPrepareConfigCheck(t *testing.T) {
	valid := PrepareConfig{
		Workdir:    "/tmp",
		Logger:     log.NewLogger(log.DiscardHandler()),
		PrivateKey: testPrivKey,
		L1RPCUrl:   testL1RPCUrl,
	}
	require.NoError(t, valid.Check())

	missingKey := valid
	missingKey.PrivateKey = ""
	require.ErrorContains(t, missingKey.Check(), "private key must be specified")

	invalidKey := valid
	invalidKey.PrivateKey = "not-a-valid-key"
	require.ErrorContains(t, invalidKey.Check(), "failed to parse private key")

	missingL1RPC := valid
	missingL1RPC.L1RPCUrl = ""
	require.ErrorContains(t, missingL1RPC.Check(), "l1 RPC URL must be specified")
}

func TestCheckReservedOverrides(t *testing.T) {
	chainID := common.HexToHash("0x0a")
	newIntent := func() *state.Intent {
		return &state.Intent{Chains: []*state.ChainIntent{{ID: chainID}}}
	}

	t.Run("an intent without reserved keys passes", func(t *testing.T) {
		intent := newIntent()
		intent.GlobalDeployOverrides = map[string]any{"l2GenesisFjordTimeOffset": "0x1"}
		intent.Chains[0].DeployOverrides = map[string]any{"respectedGameType": 0}
		require.NoError(t, checkReservedOverrides(intent, &state.State{}))
	})

	t.Run("a reserved key in the global overrides is rejected", func(t *testing.T) {
		intent := newIntent()
		intent.GlobalDeployOverrides = map[string]any{"l1StartingBlockTag": "0x1234"}
		err := checkReservedOverrides(intent, &state.State{})
		require.ErrorContains(t, err, `globalDeployOverrides key "l1StartingBlockTag" is reserved`)
		require.ErrorContains(t, err, "l1StartBlockHash")
		require.ErrorContains(t, err, GenesisTimeOffsetFlagName)
	})

	t.Run("a reserved key in a chain's overrides is rejected", func(t *testing.T) {
		intent := newIntent()
		intent.Chains[0].DeployOverrides = map[string]any{"l2GenesisBlockTimestamp": hexutil.Uint64(1)}
		err := checkReservedOverrides(intent, &state.State{})
		require.ErrorContains(t, err, chainID.Hex())
		require.ErrorContains(t, err, `deployOverrides key "l2GenesisBlockTimestamp" is reserved`)
	})

	t.Run("reserved keys matchs are case insensitive", func(t *testing.T) {
		intent := newIntent()
		intent.Chains[0].DeployOverrides = map[string]any{"L2GenesisBlockTimestamp": hexutil.Uint64(1)}
		err := checkReservedOverrides(intent, &state.State{})
		require.ErrorContains(t, err, `"L2GenesisBlockTimestamp" is reserved`)
	})

	t.Run("an already deployed chain's overrides are ignored", func(t *testing.T) {
		intent := newIntent()
		intent.Chains[0].DeployOverrides = map[string]any{"l2GenesisBlockTimestamp": hexutil.Uint64(1)}
		st := &state.State{}
		st.SetChainContracts(chainID, addresses.OpChainContracts{}, true)
		require.NoError(t, checkReservedOverrides(intent, st))
	})
}

// TestPredictionDryRun_Permissionless exercises the prediction dry-run end to end for the
// permissionless super-root game type: it deploys a super-root OPCM onto anvil, then runs the
// DeployOPChain script against a fork with the prediction input.
func TestPredictionDryRun_Permissionless(t *testing.T) {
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
	l1ChainID, err := l1Client.ChainID(ctx)
	require.NoError(t, err)
	require.NotEqualValues(t, 1337, bigs.Uint64Strict(l1ChainID))
	deployerKey, err := crypto.HexToECDSA(privateKey)
	require.NoError(t, err)
	_, afacts := testutil.LocalArtifacts(t)
	sp1Verifier := testutil.DeployMockSP1Verifier(t, l1Client, deployerKey, afacts)

	superchainIntent := &state.Intent{
		SuperchainRoles: &addresses.SuperchainRoles{
			SuperchainProxyAdminOwner: common.Address{'S'},
			SuperchainGuardian:        common.Address{'G'},
			Challenger:                common.HexToAddress("0xEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE"),
		},
	}
	superchainState := &state.State{Version: 1}

	pEnv := &pipeline.Env{
		Logger:      lgr,
		Forge:       &opcm.ForgeEnv{Client: forgeClient, Context: ctx, L1RPCUrl: l1RPCUrl, PrivateKey: privateKey},
		Context:     ctx,
		StateWriter: pipeline.NoopStateWriter(),
	}

	require.NoError(t, pipeline.DeploySuperchain(pEnv, superchainIntent, superchainState))

	// Prepare reads the superchain deployment with eth_calls, and finds what DeploySuperchain recorded.
	superDeployment, superRoles, err := pipeline.PopulateSuperchainState(
		ctx,
		l1Client,
		superchainState.SuperchainDeployment.SuperchainConfigProxy,
	)
	require.NoError(t, err)
	require.Equal(t, *superchainState.SuperchainDeployment, *superDeployment)
	require.Equal(t, superchainIntent.SuperchainRoles.SuperchainProxyAdminOwner, superRoles.SuperchainProxyAdminOwner)
	require.Equal(t, superchainIntent.SuperchainRoles.SuperchainGuardian, superRoles.SuperchainGuardian)

	tests := []struct {
		name             string
		gameType         opcm.GameType
		devFeatureBitmap common.Hash
		chainID          common.Hash
		salt             common.Hash
	}{
		{
			name:     "SUPER_CANNON_KONA",
			gameType: opcm.GameTypeSuperCannonKona,
			chainID:  common.HexToHash("0x0301"),
			salt:     common.HexToHash("0x1234567890123456789012345678901234567890123456789012345678901235"),
		},
		{
			name:     "L2_CHAIN_ID_1337",
			gameType: opcm.GameTypeSuperCannonKona,
			// 1337 was the chain ID that genesis runs saw. The prediction runs on an L1 fork, so it
			// sees the L1 chain ID, and 1337 is a valid L2 chain ID.
			chainID: common.HexToHash("0x0539"),
			salt:    common.HexToHash("0x1234567890123456789012345678901234567890123456789012345678901236"),
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			deployIntent := &state.Intent{
				GlobalDeployOverrides: map[string]any{
					"devFeatureBitmap": tt.devFeatureBitmap,
					"sp1Verifier":      sp1Verifier,
				},
			}
			deployState := &state.State{
				Version:              1,
				Create2Salt:          tt.salt,
				SuperchainDeployment: superchainState.SuperchainDeployment,
				SuperchainRoles:      superchainState.SuperchainRoles,
			}
			require.NoError(t, pipeline.DeployImplementations(pEnv, deployIntent, deployState))

			opcmAddr := deployState.ImplementationsDeployment.OpcmV2Impl
			superchainConfigProxy := deployState.SuperchainDeployment.SuperchainConfigProxy
			require.NotEqual(t, common.Address{}, opcmAddr)
			require.NotEqual(t, common.Address{}, superchainConfigProxy)

			chain := &state.ChainIntent{
				ID:              tt.chainID,
				DeployOverrides: map[string]any{"respectedGameType": tt.gameType},
			}
			predictIntent := &state.Intent{
				OPCMAddress:           &opcmAddr,
				SuperchainConfigProxy: &superchainConfigProxy,
				Chains:                []*state.ChainIntent{chain},
			}
			predictState := &state.State{Version: 1, Create2Salt: tt.salt}

			runPrediction := func(mutate func(*opcm.DeployOPChainInput)) opcm.DeployOPChainOutput {
				fork, err := startPredictionFork(ctx, l1Client, l1RPCUrl, common.Address{'D'}, forgeClient, "")
				require.NoError(t, err)
				defer func() { require.NoError(t, fork.stop()) }()

				dci, err := makePredictionInput(predictIntent, predictState, chain)
				require.NoError(t, err)
				if mutate != nil {
					mutate(&dci)
				}

				out, err := opcm.DeployOPChain(fork.forge, dci)
				require.NoError(t, err)
				return out
			}

			out := runPrediction(nil)
			require.NotEqual(t, common.Address{}, out.SystemConfigProxy)
			require.NotEqual(t, common.Address{}, out.OptimismPortalProxy)
			require.NotEqual(t, common.Address{}, out.DisputeGameFactoryProxy)
			require.NotEqual(t, common.Address{}, out.AnchorStateRegistryProxy)
			// The permissionless game must be registered alongside the permissioned fallback.
			require.NotEqual(t, common.Address{}, out.FaultDisputeGame)
			require.NotEqual(t, common.Address{}, out.PermissionedDisputeGame)

			// A different placeholder anchor root must produce identical predicted addresses.
			outDifferentRoot := runPrediction(func(dci *opcm.DeployOPChainInput) {
				dci.StartingAnchorRoot.Root = common.Hash{0xaa}
			})
			require.Equal(t, out, outDifferentRoot)
		})
	}
}

func TestPredictChains_ClearsOnlyRepredictedPreparedInputs(t *testing.T) {
	deployedID := common.HexToHash("0x0a")
	freshID := common.HexToHash("0x0b")
	deployedPrestate := common.HexToHash("0xfeed")
	freshPrestate := common.HexToHash("0xbeef")
	deployedStartingAnchorRoot := &state.StartingAnchorProposal{
		Root:             common.HexToHash("0x1111"),
		L2SequenceNumber: 1,
	}
	freshStartingAnchorRoot := &state.StartingAnchorProposal{
		Root:             common.HexToHash("0x2222"),
		L2SequenceNumber: 2,
	}

	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")

	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
		GlobalDeployOverrides: make(map[string]any),
		Chains: []*state.ChainIntent{
			{ID: deployedID},
			{
				ID: freshID,
				DeployOverrides: map[string]any{
					"respectedGameType": opcm.GameTypeCannonKona,
				},
			},
		},
	}

	var deployedContracts addresses.OpChainContracts
	deployedContracts.SystemConfigProxy = common.HexToAddress("0xdead")
	st := &state.State{Create2Salt: common.HexToHash("0x03")}
	st.SetChainContracts(deployedID, deployedContracts, true)
	st.SetChainContracts(freshID, addresses.OpChainContracts{}, false)
	deployed, err := st.Chain(deployedID)
	require.NoError(t, err)
	deployedGenesisBlockHash := common.HexToHash("0x3333")
	freshGenesisBlockHash := common.HexToHash("0x4444")
	deployedAllocs := &state.GzipData[foundry.ForgeAllocs]{Data: &foundry.ForgeAllocs{}}
	freshAllocs := &state.GzipData[foundry.ForgeAllocs]{Data: &foundry.ForgeAllocs{}}

	deployed.Prestate = deployedPrestate
	deployed.StartingAnchorRoot = deployedStartingAnchorRoot
	deployedInitialGameType := uint32(opcm.GameTypeSuperPermissioned)
	deployed.InitialGameType = &deployedInitialGameType
	deployed.Allocs = deployedAllocs
	deployed.GenesisBlockHash = &deployedGenesisBlockHash
	fresh, err := st.Chain(freshID)
	require.NoError(t, err)
	fresh.Prestate = freshPrestate
	fresh.StartingAnchorRoot = freshStartingAnchorRoot
	freshInitialGameType := uint32(opcm.GameTypePermissionedCannon)
	fresh.InitialGameType = &freshInitialGameType
	fresh.Allocs = freshAllocs
	fresh.GenesisBlockHash = &freshGenesisBlockHash

	var ran []common.Hash
	run := func(in opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		ran = append(ran, common.BigToHash(in.L2ChainId))
		return opcm.DeployOPChainOutput{
			OpChainProxyAdmin:                  common.Address{0x01},
			AddressManager:                     common.Address{0x02},
			L1ERC721BridgeProxy:                common.Address{0x03},
			OptimismMintableERC20FactoryProxy:  common.Address{0x04},
			L1StandardBridgeProxy:              common.Address{0x05},
			L1CrossDomainMessengerProxy:        common.Address{0x06},
			OptimismPortalProxy:                common.Address{0x07},
			EthLockboxProxy:                    common.Address{0x08},
			DisputeGameFactoryProxy:            common.Address{0x09},
			AnchorStateRegistryProxy:           common.Address{0x0a},
			FaultDisputeGame:                   common.Address{0x0b},
			PermissionedDisputeGame:            common.Address{0x0c},
			DelayedWETHPermissionedGameProxy:   common.Address{0x0d},
			DelayedWETHPermissionlessGameProxy: common.Address{0x0e},
			SystemConfigProxy:                  common.HexToAddress("0xbeef"),
		}, nil
	}

	anchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
	selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
		return anchor, nil
	}
	const genesisTimeOffset = 600

	// Without an override the anchor is the safe block itself.
	require.NoError(t, predictChains(testlog.Logger(t, slog.LevelInfo), intent, st, run, selectAnchor, anchor, genesisTimeOffset))

	require.Equal(t, []common.Hash{freshID}, ran)

	require.NotNil(t, deployed.Deployed)
	require.True(t, *deployed.Deployed)
	require.Equal(t, deployedContracts.SystemConfigProxy, deployed.SystemConfigProxy)
	require.Equal(t, deployedPrestate, deployed.Prestate)
	require.Equal(t, deployedStartingAnchorRoot, deployed.StartingAnchorRoot)
	require.Equal(t, uint32(opcm.GameTypeSuperPermissioned), *deployed.InitialGameType)
	require.Same(t, deployedAllocs, deployed.Allocs, "a deployed chain's allocs must remain untouched")
	require.Equal(t, &deployedGenesisBlockHash, deployed.GenesisBlockHash)

	require.NotNil(t, fresh.Deployed)
	require.False(t, *fresh.Deployed)
	require.Equal(t, common.HexToAddress("0xbeef"), fresh.SystemConfigProxy)
	require.Zero(t, fresh.Prestate)
	require.Nil(t, fresh.StartingAnchorRoot)
	require.Nil(t, fresh.Allocs, "a re-predicted chain's allocs must be rebuilt")
	require.Nil(t, fresh.GenesisBlockHash)
	require.Equal(t, uint32(opcm.GameTypeCannonKona), *fresh.InitialGameType)
	require.Equal(t, anchor, fresh.StartBlock, "fresh chain must have its anchor block pinned")
	require.NotNil(t, fresh.GenesisTime, "fresh chain must have its genesis time committed")
	require.EqualValues(t, uint64(anchor.Time)+genesisTimeOffset, *fresh.GenesisTime)

	// The already-deployed chain is skipped, so its anchor is never resolved or pinned.
	require.Nil(t, deployed.StartBlock)
	require.Nil(t, deployed.GenesisTime)
}

func TestPrepareChainsBuildsInteropDepSetBeforePrediction(t *testing.T) {
	firstID := common.HexToHash("0x0a")
	secondID := common.HexToHash("0x0b")
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
		GlobalDeployOverrides: make(map[string]any),
		Chains: []*state.ChainIntent{
			{ID: firstID},
			{ID: secondID},
		},
	}
	st := &state.State{Create2Salt: common.HexToHash("0x03")}

	var predictions int
	run := func(opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		predictions++
		require.NotNil(t, st.InteropDepSet)
		require.Len(t, st.InteropDepSet.Chains(), 2)
		return emptyDeployOPChainOutput(), nil
	}
	anchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
	selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
		return anchor, nil
	}

	require.NoError(t, prepareChains(testlog.Logger(t, slog.LevelInfo), intent, st, run, selectAnchor, anchor, 600))
	require.Equal(t, 2, predictions)
}

func TestPrepareChainsRejectsMixedInitialGameTypesBeforePrediction(t *testing.T) {
	firstID := common.HexToHash("0x0a")
	secondID := common.HexToHash("0x0b")
	intent := &state.Intent{
		Chains: []*state.ChainIntent{
			{
				ID:              firstID,
				DeployOverrides: map[string]any{"respectedGameType": opcm.GameTypeCannonKona},
			},
			{
				ID:              secondID,
				DeployOverrides: map[string]any{"respectedGameType": opcm.GameTypeSuperCannonKona},
			},
		},
	}
	st := &state.State{}
	var predictions int
	run := func(opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		predictions++
		return emptyDeployOPChainOutput(), nil
	}

	err := prepareChains(testlog.Logger(t, slog.LevelInfo), intent, st, run, nil, nil, 0)
	require.EqualError(t, err, "an intent can have only one permissionless initial game type (CANNON_KONA, SUPER_CANNON_KONA or ZK_DISPUTE_GAME)")
	require.Nil(t, st.InteropDepSet)
	require.Zero(t, predictions)
}

func TestPrepareChainsRejectsDuplicateChainIDsBeforeDepSet(t *testing.T) {
	chainID := common.HexToHash("0x0a")
	intent := &state.Intent{
		Chains: []*state.ChainIntent{
			{ID: chainID},
			{ID: chainID},
		},
	}
	st := &state.State{}
	var predictions int
	run := func(opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		predictions++
		return emptyDeployOPChainOutput(), nil
	}

	err := prepareChains(testlog.Logger(t, slog.LevelInfo), intent, st, run, nil, nil, 0)
	require.EqualError(t, err, "duplicate chain IDs ["+chainID.Hex()+"]")
	require.Nil(t, st.InteropDepSet)
	require.Zero(t, predictions)
}

func TestPrepareChainsPredictionFailureOnlyClearsSuccessfullyPredictedPrestatesInMemory(t *testing.T) {
	firstID := common.HexToHash("0x0a")
	secondID := common.HexToHash("0x0b")
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	intent := &state.Intent{
		OPCMAddress:           &opcmAddr,
		SuperchainConfigProxy: &superchainConfig,
		GlobalDeployOverrides: make(map[string]any),
		Chains: []*state.ChainIntent{
			{ID: firstID},
			{ID: secondID},
		},
	}
	st := &state.State{Create2Salt: common.HexToHash("0x03")}
	var firstContracts addresses.OpChainContracts
	firstContracts.SystemConfigProxy = common.HexToAddress("0x1111")
	st.SetChainContracts(firstID, firstContracts, false)
	var secondContracts addresses.OpChainContracts
	secondContracts.SystemConfigProxy = common.HexToAddress("0x2222")
	st.SetChainContracts(secondID, secondContracts, false)
	for i, chainID := range []common.Hash{firstID, secondID} {
		chain, err := st.Chain(chainID)
		require.NoError(t, err)
		chain.Prestate = common.HexToHash("0x11")
		gameType := uint32(opcm.GameTypeCannonKona) + uint32(i)
		chain.InitialGameType = &gameType
	}

	var predictions int
	run := func(in opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		predictions++
		if predictions == 2 {
			return opcm.DeployOPChainOutput{}, fmt.Errorf("prediction sentinel")
		}
		out := emptyDeployOPChainOutput()
		out.SystemConfigProxy = common.HexToAddress("0x3333")
		return out, nil
	}
	anchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
	selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
		return anchor, nil
	}
	const genesisTimeOffset = 600

	err := prepareChains(testlog.Logger(t, slog.LevelInfo), intent, st, run, selectAnchor, anchor, genesisTimeOffset)
	require.ErrorContains(t, err, "prediction sentinel")

	first, err := st.Chain(firstID)
	require.NoError(t, err)
	require.Equal(t, anchor, first.StartBlock)
	require.NotNil(t, first.GenesisTime)
	require.EqualValues(t, uint64(anchor.Time)+genesisTimeOffset, *first.GenesisTime)
	require.Equal(t, common.HexToAddress("0x3333"), first.SystemConfigProxy)
	require.Zero(t, first.Prestate)
	require.Equal(t, standard.DisputeGameType, *first.InitialGameType)
	second, err := st.Chain(secondID)
	require.NoError(t, err)
	require.Equal(t, anchor, second.StartBlock)
	require.NotNil(t, second.GenesisTime)
	require.EqualValues(t, uint64(anchor.Time)+genesisTimeOffset, *second.GenesisTime)
	require.Equal(t, secondContracts.SystemConfigProxy, second.SystemConfigProxy)
	require.Equal(t, common.HexToHash("0x11"), second.Prestate)
	require.Equal(t, uint32(opcm.GameTypeSuperCannonKona), *second.InitialGameType)
}

func TestPredictChainsPrestateReminders(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")

	tests := []struct {
		name            string
		gameType        opcm.GameType
		reminderMessage string
	}{
		{
			name:            "CANNON_KONA",
			gameType:        opcm.GameTypeCannonKona,
			reminderMessage: "selected prestate must be committed",
		},
		{
			name:            "SUPER_CANNON_KONA",
			gameType:        opcm.GameTypeSuperCannonKona,
			reminderMessage: "selected prestate must be committed",
		},
		{
			name:     "PERMISSIONED_CANNON",
			gameType: opcm.GameTypePermissionedCannon,
		},
	}

	for i, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			chainID := common.HexToHash(fmt.Sprintf("0x%x", i+1))
			intent := &state.Intent{
				OPCMAddress:           &opcmAddr,
				SuperchainConfigProxy: &superchainConfig,
				GlobalDeployOverrides: make(map[string]any),
				Chains: []*state.ChainIntent{{
					ID: chainID,
					DeployOverrides: map[string]any{
						"respectedGameType": tt.gameType,
					},
				}},
			}
			st := &state.State{Create2Salt: common.HexToHash("0x03")}
			st.SetChainContracts(chainID, addresses.OpChainContracts{}, false)
			chain, err := st.Chain(chainID)
			require.NoError(t, err)
			chain.Prestate = common.HexToHash("0x11")
			lgr, logs := testlog.CaptureLogger(t, slog.LevelInfo)

			run := func(in opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
				require.Equal(t, uint32(tt.gameType), in.DisputeGameType)
				return emptyDeployOPChainOutput(), nil
			}
			anchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
			selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
				return anchor, nil
			}

			require.NoError(t, predictChains(lgr, intent, st, run, selectAnchor, anchor, 600))
			require.Zero(t, chain.Prestate)
			require.NotNil(t, chain.InitialGameType)
			require.Equal(t, uint32(tt.gameType), *chain.InitialGameType)

			chainFilter := testlog.NewAttributesFilter("chain", chainID.Hex())
			if tt.reminderMessage == "" {
				require.Nil(t, logs.FindLog(
					testlog.NewMessageContainsFilter("run op-deployer prestate before continue"),
					chainFilter,
				))
				return
			}
			logs.RequireMessageContainedOnce(t, tt.reminderMessage, chainFilter)
		})
	}
}

func TestPredictChainsRejectsInvalidInitialGameTypeBeforePrediction(t *testing.T) {
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")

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
			chainID := common.HexToHash("0x01")
			intent := &state.Intent{
				OPCMAddress:           &opcmAddr,
				SuperchainConfigProxy: &superchainConfig,
				Chains: []*state.ChainIntent{{
					ID:              chainID,
					DeployOverrides: map[string]any{"respectedGameType": tt.gameType},
				}},
			}
			st := &state.State{Create2Salt: common.HexToHash("0x03")}
			var predictionCalls int
			run := func(opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
				predictionCalls++
				return emptyDeployOPChainOutput(), nil
			}
			anchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
			selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
				return anchor, nil
			}

			err := predictChains(testlog.Logger(t, slog.LevelInfo), intent, st, run, selectAnchor, anchor, 600)
			require.ErrorContains(t, err, tt.wantErr)
			require.Zero(t, predictionCalls)
		})
	}
}

func emptyDeployOPChainOutput() opcm.DeployOPChainOutput {
	return opcm.DeployOPChainOutput{
		OpChainProxyAdmin:                  common.Address{},
		AddressManager:                     common.Address{},
		L1ERC721BridgeProxy:                common.Address{},
		SystemConfigProxy:                  common.Address{},
		OptimismMintableERC20FactoryProxy:  common.Address{},
		L1StandardBridgeProxy:              common.Address{},
		L1CrossDomainMessengerProxy:        common.Address{},
		OptimismPortalProxy:                common.Address{},
		EthLockboxProxy:                    common.Address{},
		DisputeGameFactoryProxy:            common.Address{},
		AnchorStateRegistryProxy:           common.Address{},
		FaultDisputeGame:                   common.Address{},
		PermissionedDisputeGame:            common.Address{},
		DelayedWETHPermissionedGameProxy:   common.Address{},
		DelayedWETHPermissionlessGameProxy: common.Address{},
	}
}

func TestPredictChains_ReusesPinnedAnchor(t *testing.T) {
	chainID := common.HexToHash("0x0b")
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")

	newIntent := func() *state.Intent {
		return &state.Intent{
			OPCMAddress:           &opcmAddr,
			SuperchainConfigProxy: &superchainConfig,
			GlobalDeployOverrides: make(map[string]any),
			Chains:                []*state.ChainIntent{{ID: chainID}},
		}
	}

	// Simulate a successful dry-run
	run := func(in opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		var out opcm.DeployOPChainOutput
		out.SystemConfigProxy = common.HexToAddress("0xbeef")
		return out, nil
	}
	pinnedAnchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
	pinnedGenesisTime := hexutil.Uint64(5600)
	// The current safe head on re-runs: newer than the pinned anchor, but still
	// below the committed genesis time so the pin is not yet stale.
	currentSafe := &state.L1BlockRefJSON{Hash: common.HexToHash("0x5afe"), Number: 105, Time: 5100}
	newPinnedState := func() *state.State {
		st := &state.State{Create2Salt: common.HexToHash("0x03")}
		st.PinChainAnchor(chainID, pinnedAnchor, pinnedGenesisTime)
		return st
	}
	lgr := testlog.Logger(t, slog.LevelInfo)

	t.Run("a re-run reuses the pinned commitment after revalidating it", func(t *testing.T) {
		st := newPinnedState()

		// The re-run sees a newer safe block and a different offset.
		// Revalidation must query the already pinned hash in the state.
		var revalidated []*common.Hash
		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			revalidated = append(revalidated, overrideHash)
			if overrideHash != nil {
				return pinnedAnchor, nil
			}
			return currentSafe, nil
		}

		require.NoError(t, predictChains(lgr, newIntent(), st, run, selectAnchor, currentSafe, 9999))

		require.Len(t, revalidated, 1)
		require.NotNil(t, revalidated[0])
		require.Equal(t, pinnedAnchor.Hash, *revalidated[0], "revalidation must target the pinned hash")

		got, err := st.Chain(chainID)
		require.NoError(t, err)
		require.Equal(t, pinnedAnchor, got.StartBlock, "pinned anchor must be reused")
		require.Equal(t, pinnedGenesisTime, *got.GenesisTime, "pinned genesis time must not be recomputed")
		require.Equal(t, common.HexToAddress("0xbeef"), got.SystemConfigProxy, "prediction still runs on a re-run")
	})

	t.Run("an override matching the pinned anchor is accepted", func(t *testing.T) {
		st := newPinnedState()
		intent := newIntent()
		override := pinnedAnchor.Hash
		intent.Chains[0].L1StartBlockHash = &override

		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			return pinnedAnchor, nil
		}
		require.NoError(t, predictChains(lgr, intent, st, run, selectAnchor, currentSafe, 0))
	})

	t.Run("an override conflicting with the pinned anchor errors", func(t *testing.T) {
		st := newPinnedState()
		intent := newIntent()
		override := common.HexToHash("0xother")
		intent.Chains[0].L1StartBlockHash = &override

		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			t.Fatal("selectAnchor must not be called on an override conflict")
			return nil, nil
		}
		err := predictChains(lgr, intent, st, run, selectAnchor, currentSafe, 0)
		require.ErrorContains(t, err, "conflicts with the anchor block pinned by a previous run")
	})

	t.Run("a pinned anchor that fails revalidation errors", func(t *testing.T) {
		st := newPinnedState()
		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			return nil, errors.New("not canonical")
		}
		err := predictChains(lgr, newIntent(), st, run, selectAnchor, currentSafe, 0)
		require.ErrorContains(t, err, "no longer valid")
	})

	t.Run("a state with only a start block is re-pinned like a fresh chain", func(t *testing.T) {
		st := &state.State{Create2Salt: common.HexToHash("0x03")}
		st.SetChainContracts(chainID, addresses.OpChainContracts{}, false)
		chainState, err := st.Chain(chainID)
		require.NoError(t, err)
		chainState.StartBlock = pinnedAnchor // no genesis time

		freshAnchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xffff"), Number: 200, Time: 9000}
		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			require.Nil(t, overrideHash, "a half-pinned chain must be selected fresh, not revalidated")
			return freshAnchor, nil
		}

		require.NoError(t, predictChains(lgr, newIntent(), st, run, selectAnchor, freshAnchor, 600))

		got, err := st.Chain(chainID)
		require.NoError(t, err)
		require.Equal(t, freshAnchor, got.StartBlock, "half-pinned anchor must be replaced")
		require.EqualValues(t, 9600, *got.GenesisTime)
	})
}

func TestPredictChains_ElapsedGenesisTime(t *testing.T) {
	chainID := common.HexToHash("0x0b")
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")

	newIntent := func() *state.Intent {
		return &state.Intent{
			OPCMAddress:           &opcmAddr,
			SuperchainConfigProxy: &superchainConfig,
			GlobalDeployOverrides: make(map[string]any),
			Chains:                []*state.ChainIntent{{ID: chainID}},
		}
	}
	run := func(in opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		return opcm.DeployOPChainOutput{
			OpChainProxyAdmin:                  common.Address{},
			AddressManager:                     common.Address{},
			L1ERC721BridgeProxy:                common.Address{},
			SystemConfigProxy:                  common.Address{},
			OptimismMintableERC20FactoryProxy:  common.Address{},
			L1StandardBridgeProxy:              common.Address{},
			L1CrossDomainMessengerProxy:        common.Address{},
			OptimismPortalProxy:                common.Address{},
			EthLockboxProxy:                    common.Address{},
			DisputeGameFactoryProxy:            common.Address{},
			AnchorStateRegistryProxy:           common.Address{},
			FaultDisputeGame:                   common.Address{},
			PermissionedDisputeGame:            common.Address{},
			DelayedWETHPermissionedGameProxy:   common.Address{},
			DelayedWETHPermissionlessGameProxy: common.Address{},
		}, nil
	}
	pinnedAnchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
	pinnedGenesisTime := hexutil.Uint64(5600)

	t.Run("reused elapsed pin", func(t *testing.T) {
		st := &state.State{Create2Salt: common.HexToHash("0x03")}
		st.PinChainAnchor(chainID, pinnedAnchor, pinnedGenesisTime)

		// The re-run happens long after the pin. The safe head has passed the committed
		// genesis time by more than the threshold, but catch-up blocks make the deployment valid.
		lateSafe := &state.L1BlockRefJSON{
			Hash:   common.HexToHash("0x5afe"),
			Number: 500,
			Time:   pinnedGenesisTime + hexutil.Uint64(elapsedGenesisWarnThreshold) + 1,
		}
		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			return pinnedAnchor, nil
		}
		lgr, logs := testlog.CaptureLogger(t, slog.LevelInfo)

		require.NoError(t, predictChains(lgr, newIntent(), st, run, selectAnchor, lateSafe, 600))
		logs.RequireMessageContainedOnce(
			t,
			"committed genesis time has elapsed",
			testlog.NewLevelFilter(slog.LevelWarn),
			testlog.NewAttributesFilter("chain", chainID.Hex()),
		)
	})

	t.Run("safe head at warn threshold", func(t *testing.T) {
		st := &state.State{Create2Salt: common.HexToHash("0x03")}
		st.PinChainAnchor(chainID, pinnedAnchor, pinnedGenesisTime)

		boundarySafe := &state.L1BlockRefJSON{
			Hash:   common.HexToHash("0x5afe"),
			Number: 500,
			Time:   pinnedGenesisTime + hexutil.Uint64(elapsedGenesisWarnThreshold),
		}
		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			return pinnedAnchor, nil
		}
		lgr, logs := testlog.CaptureLogger(t, slog.LevelInfo)

		require.NoError(t, predictChains(lgr, newIntent(), st, run, selectAnchor, boundarySafe, 600))
		logs.RequireMessageContainedNTimes(t, "committed genesis time has elapsed", 0)
	})

	t.Run("fresh pin from old anchor override", func(t *testing.T) {
		st := &state.State{Create2Salt: common.HexToHash("0x03")}
		intent := newIntent()
		oldAnchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0x01d"), Number: 10, Time: 1000}
		intent.Chains[0].L1StartBlockHash = &oldAnchor.Hash

		safe := &state.L1BlockRefJSON{Hash: common.HexToHash("0x5afe"), Number: 500, Time: 9000}
		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			return oldAnchor, nil
		}
		lgr, logs := testlog.CaptureLogger(t, slog.LevelInfo)

		// The override anchor is valid even though anchor time + offset is already in the past.
		require.NoError(t, predictChains(lgr, intent, st, run, selectAnchor, safe, 600))
		logs.RequireMessageContainedOnce(
			t,
			"committed genesis time has elapsed",
			testlog.NewLevelFilter(slog.LevelWarn),
			testlog.NewAttributesFilter("elapsedSeconds", "7400"),
		)
	})

	t.Run("zero offset pins genesis to safe anchor", func(t *testing.T) {
		st := &state.State{Create2Salt: common.HexToHash("0x03")}
		safe := &state.L1BlockRefJSON{Hash: common.HexToHash("0x5afe"), Number: 500, Time: 9000}
		selectAnchor := func(overrideHash *common.Hash) (*state.L1BlockRefJSON, error) {
			return safe, nil
		}
		lgr, logs := testlog.CaptureLogger(t, slog.LevelInfo)

		require.NoError(t, predictChains(lgr, newIntent(), st, run, selectAnchor, safe, 0))
		chain, err := st.Chain(chainID)
		require.NoError(t, err)
		require.Equal(t, safe, chain.StartBlock)
		require.EqualValues(t, safe.Time, *chain.GenesisTime)
		// The default run pins genesis at the safe head, which must not warn.
		logs.RequireMessageContainedNTimes(t, "committed genesis time has elapsed", 0)
	})
}

// TestPrepare_RejectsAppliedWorkdir checks that prepare refuses a workdir that already holds an
// applied deployment.
func TestPrepare_RejectsAppliedWorkdir(t *testing.T) {
	_, _, dk := shared.DefaultPrivkey(t)
	l1ChainID := big.NewInt(900)
	loc, _ := testutil.LocalArtifacts(t)

	intent, st := shared.NewIntent(t, l1ChainID, dk, uint256.NewInt(1), loc, loc, standard.GasLimit)

	st.AppliedIntent = intent
	st.SetChainContracts(intent.Chains[0].ID, addresses.OpChainContracts{}, true)
	intent.Chains = append(intent.Chains, shared.NewChainIntent(t, dk, l1ChainID, uint256.NewInt(2), standard.GasLimit))

	workdir := t.TempDir()
	require.NoError(t, intent.WriteToFile(filepath.Join(workdir, "intent.toml")))
	require.NoError(t, st.WriteToFile(filepath.Join(workdir, "state.json")))

	err := Prepare(context.Background(), PrepareConfig{
		Workdir:    workdir,
		Logger:     testlog.Logger(t, slog.LevelWarn),
		PrivateKey: testPrivKey,
		L1RPCUrl:   testL1RPCUrl,
	})
	require.ErrorContains(t, err, "cannot be prepared")
}

// TestGenerateGenesisForChains_UsesPredictedAddressesAndPinnedGenesisTime verifies that L2
// genesis is built from the L1 addresses and genesis time predictChains commits.
func TestGenerateGenesisForChains_UsesPredictedAddressesAndPinnedGenesisTime(t *testing.T) {
	lgr := testlog.Logger(t, slog.LevelWarn)
	_, pk, dk := shared.DefaultPrivkey(t)
	deployer := crypto.PubkeyToAddress(pk.PublicKey)

	l1ChainID := big.NewInt(900)
	l2ChainID := uint256.NewInt(1)
	loc, afacts := testutil.LocalArtifacts(t)

	intent, st := shared.NewIntent(t, l1ChainID, dk, l2ChainID, loc, loc, standard.GasLimit)
	chain := intent.Chains[0]
	if chain.DeployOverrides == nil {
		chain.DeployOverrides = make(map[string]any)
	}
	chain.DeployOverrides["respectedGameType"] = opcm.GameTypePermissionedCannon

	// Stub predicted addresses.
	predicted := addresses.OpChainContracts{
		OpChainCoreContracts: addresses.OpChainCoreContracts{
			L1CrossDomainMessengerProxy: common.HexToAddress("0x1111111111111111111111111111111111111111"),
			L1StandardBridgeProxy:       common.HexToAddress("0x2222222222222222222222222222222222222222"),
			L1Erc721BridgeProxy:         common.HexToAddress("0x3333333333333333333333333333333333333333"),
		},
	}
	st.SetChainContracts(chain.ID, predicted, false)
	require.False(t, st.IsChainDeployed(chain.ID), "addresses from a dry run must not be marked deployed")

	genesisTime := hexutil.Uint64(1_700_000_000)
	st.PinChainAnchor(chain.ID, &state.L1BlockRefJSON{
		Hash:   common.HexToHash("0xaaaa"),
		Number: 100,
		Time:   hexutil.Uint64(uint64(genesisTime) - 100),
	}, genesisTime)

	l2Forge, err := opcm.NewForgeClient(afacts, "", opcm.L2ForgeScripts)
	require.NoError(t, err)
	genesisEnv := &pipeline.Env{Logger: lgr, Deployer: deployer, L2Forge: l2Forge}
	require.NoError(t, generateGenesisForChains(genesisEnv, intent, st))

	chainState, err := st.Chain(chain.ID)
	require.NoError(t, err)
	require.NotNil(t, chainState.Allocs, "generateGenesisForChains must populate allocs")

	config, err := state.CombineDeployConfig(intent, chain, st, chainState, registry.DefaultHardforkSchedule())
	require.NoError(t, err)
	l2Genesis, err := genesis.BuildL2Genesis(&config, chainState.Allocs.Data, chainState.StartBlock.ToBlockRef())
	require.NoError(t, err)
	require.Equal(t, uint64(genesisTime), l2Genesis.Timestamp,
		"genesis header must carry the genesis time pinned at anchor selection")

	allocsBefore := chainState.Allocs.Data
	require.NoError(t, generateGenesisForChains(genesisEnv, intent, st))
	chainStateAfter, err := st.Chain(chain.ID)
	require.NoError(t, err)
	require.Same(t, allocsBefore, chainStateAfter.Allocs.Data, "re-running must not regenerate allocs")

	// The genesis output root must be computable from this same state, before any L1
	// transaction is sent, and match an independent recomputation.
	require.NoError(t, computeGenesisOutputRootsForChains(genesisEnv, intent, st))
	require.NotNil(t, chainState.GenesisBlockHash)
	require.NotNil(t, chainState.StartingAnchorRoot)
	require.Zero(t, uint64(chainState.StartingAnchorRoot.L2SequenceNumber))

	l2GenesisBlock := l2Genesis.ToBlock()
	require.Equal(t, l2GenesisBlock.Hash(), *chainState.GenesisBlockHash)
	require.NotNil(t, l2GenesisBlock.Header().WithdrawalsHash)
	wantOutputRoot, err := rollup.ComputeL2OutputRootV0(eth.HeaderBlockInfo(l2GenesisBlock.Header()), *l2GenesisBlock.Header().WithdrawalsHash)
	require.NoError(t, err)
	require.Equal(t, common.Hash(wantOutputRoot), chainState.StartingAnchorRoot.Root)

	// Re-running the output-root computation is deterministic. The anchor is recomputed.
	anchorBefore := *chainState.StartingAnchorRoot
	require.NoError(t, computeGenesisOutputRootsForChains(genesisEnv, intent, st))
	require.Equal(t, anchorBefore, *chainStateAfter.StartingAnchorRoot)
}

// A prepare re-run must rebuild the L2 genesis from the current intent.
func TestPrepare_RepredictionRebuildsL2Genesis(t *testing.T) {
	lgr := testlog.Logger(t, slog.LevelWarn)
	_, pk, dk := shared.DefaultPrivkey(t)
	deployer := crypto.PubkeyToAddress(pk.PublicKey)

	l1ChainID := big.NewInt(900)
	l2ChainID := uint256.NewInt(1)
	loc, afacts := testutil.LocalArtifacts(t)

	intent, st := shared.NewIntent(t, l1ChainID, dk, l2ChainID, loc, loc, standard.GasLimit)
	require.False(t, intent.FundDevAccounts, "the edit below must change the generated allocs")
	opcmAddr := common.HexToAddress("0xaaaa000000000000000000000000000000000001")
	superchainConfig := common.HexToAddress("0xbbbb000000000000000000000000000000000002")
	intent.OPCMAddress = &opcmAddr
	intent.SuperchainConfigProxy = &superchainConfig
	st.Create2Salt = common.HexToHash("0x03")
	chain := intent.Chains[0]

	// Stable across both runs. The first five are the addresses the L2 genesis embeds.
	predicted := opcm.DeployOPChainOutput{
		L1CrossDomainMessengerProxy:        common.HexToAddress("0x1111111111111111111111111111111111111111"),
		L1StandardBridgeProxy:              common.HexToAddress("0x2222222222222222222222222222222222222222"),
		L1ERC721BridgeProxy:                common.HexToAddress("0x3333333333333333333333333333333333333333"),
		SystemConfigProxy:                  common.HexToAddress("0x4444444444444444444444444444444444444444"),
		OptimismPortalProxy:                common.HexToAddress("0x5555555555555555555555555555555555555555"),
		OpChainProxyAdmin:                  common.Address{0x01},
		AddressManager:                     common.Address{0x02},
		OptimismMintableERC20FactoryProxy:  common.Address{0x03},
		EthLockboxProxy:                    common.Address{0x04},
		DisputeGameFactoryProxy:            common.Address{0x05},
		AnchorStateRegistryProxy:           common.Address{0x06},
		FaultDisputeGame:                   common.Address{0x07},
		PermissionedDisputeGame:            common.Address{0x08},
		DelayedWETHPermissionedGameProxy:   common.Address{0x09},
		DelayedWETHPermissionlessGameProxy: common.Address{0x0a},
	}

	runs := 0
	run := func(opcm.DeployOPChainInput) (opcm.DeployOPChainOutput, error) {
		runs++
		return predicted, nil
	}
	anchor := &state.L1BlockRefJSON{Hash: common.HexToHash("0xa11c"), Number: 100, Time: 5000}
	selectAnchor := func(*common.Hash) (*state.L1BlockRefJSON, error) {
		return anchor, nil
	}
	const genesisTimeOffset = 600

	l2Forge, err := opcm.NewForgeClient(afacts, "", opcm.L2ForgeScripts)
	require.NoError(t, err)
	genesisEnv := &pipeline.Env{Logger: lgr, Deployer: deployer, L2Forge: l2Forge}
	prepareOnce := func() *state.ChainState {
		require.NoError(t, prepareChains(lgr, intent, st, run, selectAnchor, anchor, genesisTimeOffset))
		require.NoError(t, generateGenesisForChains(genesisEnv, intent, st))
		require.NoError(t, computeGenesisOutputRootsForChains(genesisEnv, intent, st))
		chainState, err := st.Chain(chain.ID)
		require.NoError(t, err)
		return chainState
	}

	chainState := prepareOnce()
	require.NotNil(t, chainState.Allocs)
	allocsBefore := chainState.Allocs.Data
	accountsBefore := len(allocsBefore.Accounts)
	genesisHashBefore := *chainState.GenesisBlockHash

	// Edit an L2 input and re-run.
	intent.FundDevAccounts = true
	chainState = prepareOnce()

	require.Equal(t, 2, runs, "both runs must re-predict the undeployed chain")
	require.NotNil(t, chainState.Allocs)
	require.NotSame(t, allocsBefore, chainState.Allocs.Data, "the re-run must rebuild allocs, not reuse them")
	require.Greater(t, len(chainState.Allocs.Data.Accounts), accountsBefore,
		"funded dev accounts must be present in the rebuilt allocs")
	require.NotEqual(t, genesisHashBefore, *chainState.GenesisBlockHash,
		"the committed genesis block hash must follow the rebuilt allocs")

	// The pinned anchor commitment survives the rebuild.
	require.Equal(t, anchor, chainState.StartBlock)
	require.NotNil(t, chainState.GenesisTime)
	require.EqualValues(t, uint64(anchor.Time)+genesisTimeOffset, *chainState.GenesisTime)
}

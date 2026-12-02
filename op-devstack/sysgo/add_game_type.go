package sysgo

import (
	"math/big"
	"slices"

	"github.com/ethereum-optimism/optimism/op-chain-ops/devkeys"
	gameTypes "github.com/ethereum-optimism/optimism/op-challenger/game/types"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/opcm"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	sharedchallenger "github.com/ethereum-optimism/optimism/op-devstack/shared/challenger"
	"github.com/ethereum-optimism/optimism/op-e2e/e2eutils/intentbuilder"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/retry"
	"github.com/ethereum-optimism/optimism/op-service/txintent/bindings"
	"github.com/ethereum-optimism/optimism/op-service/txintent/contractio"
	"github.com/ethereum-optimism/optimism/op-service/txplan"
	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/accounts/abi/bind"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	gethTypes "github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/ethclient"
	"github.com/ethereum/go-ethereum/rpc"
)

func setRespectedGameTypeForRuntime(
	t devtest.T,
	keys devkeys.Keys,
	gameType gameTypes.GameType,
	l1ChainID eth.ChainID,
	l1ELRPC string,
	l2Net *L2Network,
) {
	require := t.Require()
	require.NotNil(l2Net, "l2 network must exist")
	require.NotNil(l2Net.rollupCfg, "l2 rollup config must exist")

	portalAddr := l2Net.rollupCfg.DepositContractAddress

	rpcClient, err := rpc.DialContext(t.Ctx(), l1ELRPC)
	require.NoError(err)
	defer rpcClient.Close()
	client := ethclient.NewClient(rpcClient)

	guardianKey, err := keys.Secret(devkeys.SuperchainOperatorKeys(l1ChainID.ToBig())(devkeys.SuperchainConfigGuardianKey))
	require.NoError(err, "failed to get guardian key")

	transactOpts, err := bind.NewKeyedTransactorWithChainID(guardianKey, l1ChainID.ToBig())
	require.NoError(err, "must have transact opts")
	transactOpts.Context = t.Ctx()

	portalBindings := bindings.NewBindings[bindings.OptimismPortal2](bindings.WithTo(portalAddr), bindings.WithTest(t))
	f := portalBindings.AnchorStateRegistry()
	calldata, err := f.EncodeInput()
	require.NoError(err, "failed to encode anchorStateRegistry() calldata")
	result, err := client.CallContract(t.Ctx(), ethereum.CallMsg{
		To:   &portalAddr,
		Data: calldata,
	}, nil)
	require.NoError(err, "failed to read anchor state registry address from portal")
	asrAddr, err := f.DecodeOutput(result)
	require.NoError(err, "failed to decode anchor state registry address from portal")

	txOpts := txplan.Combine(
		txplan.WithChainID(client),
		txplan.WithPrivateKey(guardianKey),
		txplan.WithPendingNonce(client),
		txplan.WithAgainstLatestBlockEthClient(client),
		txplan.WithEstimator(client, true),
		txplan.WithRetrySubmission(client, 5, retry.Exponential()),
		txplan.WithRetryInclusion(txplan.FromGethReceipts(client), 5, retry.Exponential()))

	asrBindings := bindings.NewBindings[bindings.AnchorStateRegistry](bindings.WithTo(asrAddr), bindings.WithTest(t))
	rcpt, err := contractio.Write(asrBindings.SetRespectedGameType(uint32(gameType)), t.Ctx(), txOpts)
	require.NoError(err, "failed to set respected game type")
	require.Equal(rcpt.Status, gethTypes.ReceiptStatusSuccessful, "set respected game type tx did not execute correctly")
}

// addGameTypesForRuntime uses OPCMv2.upgrade to configure dispute game types.
// Game types in enabledGameTypes are enabled; the rest are disabled.
func addGameTypesForRuntime(
	t devtest.T,
	keys devkeys.Keys,
	enabledGameTypes []gameTypes.GameType,
	l1ChainID eth.ChainID,
	l1EL L1ELNode,
	l2Net *L2Network,
) {
	require := t.Require()
	require.NotNil(l2Net, "l2 network must exist")
	require.NotNil(l2Net.deployment, "l2 deployment must exist")
	require.NotEqual(common.Address{}, l2Net.opcmImpl, "missing OPCM implementation address")

	rpcClient, err := rpc.DialContext(t.Ctx(), l1EL.UserRPC())
	require.NoError(err)
	defer rpcClient.Close()
	client := ethclient.NewClient(rpcClient)

	l1PAOKey := l1ProxyAdminOwnerKey(t, keys, l1ChainID)

	extraInstructions := []opcm.ExtraInstruction{
		{
			Key:  "overrides.cfg.startingRespectedGameType",
			Data: encodeStartingRespectedGameType(t, superPermissionedGameType),
		},
	}

	configs := disputeGameConfigsForRuntime(t, keys, l2Net.ChainID(), enabledGameTypes)

	executeOPCMUpgrade(t, client, l1PAOKey, l2Net.opcmImpl, opcm.UpgradeInputV2{
		SystemConfig:       l2Net.deployment.SystemConfigProxyAddr(),
		DisputeGameConfigs: configs,
		ExtraInstructions:  extraInstructions,
	})
}

// disputeGameConfigsForRuntime returns the 6 dispute game configs OPCMv2 requires, in order. Game types in
// enabledGameTypes are enabled; the rest are disabled.
func disputeGameConfigsForRuntime(t devtest.T, keys devkeys.Keys, l2ChainID eth.ChainID, enabledGameTypes []gameTypes.GameType) []opcm.DisputeGameConfig {
	require := t.Require()

	// Operator roles are scoped to the OP chain, even though the game contracts use them on L1.
	chainOps := devkeys.ChainOperatorKeys(l2ChainID.ToBig())
	proposer, err := keys.Address(chainOps(devkeys.ProposerRole))
	require.NoError(err, "failed to get proposer address")
	challenger, err := keys.Address(chainOps(devkeys.ChallengerRole))
	require.NoError(err, "failed to get challenger address")

	enabled := make(map[gameTypes.GameType]bool)
	for _, gt := range enabledGameTypes {
		enabled[gt] = true
	}
	initBond := new(big.Int).Set(defaultInitBond)

	cannonKonaPrestate := PrestateForGameType(t, gameTypes.CannonKonaGameType)
	superCannonKonaPrestate := PrestateForGameType(t, gameTypes.SuperCannonKonaGameType)
	dummyCannonPrestate := common.HexToHash(sharedchallenger.DummyPermissionedPrestate)
	var zkDisputeGameConfig *opcm.ZKDisputeGameConfig
	if enabled[gameTypes.ZKDisputeGameType] {
		zkDisputeGameConfig = ZKDisputeGameConfigForRuntime()
	}

	// OPCMv2 requires all 6 game configs in order. Keep the legacy Cannon Kona
	// slot available for pre-Isthmus hard-fork tests while using super-root games
	// for post-migration configurations.
	configs := []opcm.DisputeGameConfig{
		{Enabled: false, InitBond: new(big.Int), GameType: opcm.GameTypeCannon},
		{
			Enabled:  enabled[gameTypes.PermissionedGameType],
			InitBond: initBond,
			GameType: opcm.GameTypePermissionedCannon,
			PermissionedDisputeGameConfig: &opcm.PermissionedDisputeGameConfig{
				AbsolutePrestate: dummyCannonPrestate,
				Proposer:         proposer,
				Challenger:       challenger,
			},
		},
		{
			Enabled:  enabled[gameTypes.CannonKonaGameType],
			InitBond: initBond,
			GameType: opcm.GameTypeCannonKona,
			FaultDisputeGameConfig: &opcm.FaultDisputeGameConfig{
				AbsolutePrestate: cannonKonaPrestate,
			},
		},
		{
			Enabled:  true,
			InitBond: new(big.Int),
			GameType: opcm.GameTypeSuperPermissioned,
			SuperPermissionedDisputeGameConfig: &opcm.SuperPermissionedDisputeGameConfig{
				Proposer: proposer,
			},
		},
		{
			Enabled:  enabled[gameTypes.SuperCannonKonaGameType],
			InitBond: initBond,
			GameType: opcm.GameTypeSuperCannonKona,
			FaultDisputeGameConfig: &opcm.FaultDisputeGameConfig{
				AbsolutePrestate: superCannonKonaPrestate,
			},
		},
		{
			Enabled:             enabled[gameTypes.ZKDisputeGameType],
			InitBond:            initBond,
			GameType:            opcm.GameTypeZKDisputeGame,
			ZKDisputeGameConfig: zkDisputeGameConfig,
		},
	}
	// Zero out init bond for disabled games.
	for i := range configs {
		if !configs[i].Enabled {
			configs[i].InitBond = new(big.Int)
		}
	}
	return configs
}

// ZKDisputeGameConfigForRuntime returns a ZKDisputeGameConfig for use in devstack/test environments.
// AbsolutePrestate is a fixed dummy hash — ZK proofs are never verified in devstack.
// The durations are the standard ones, which the StandardValidator requires of an initial deployment.
func ZKDisputeGameConfigForRuntime() *opcm.ZKDisputeGameConfig {
	return &opcm.ZKDisputeGameConfig{
		AbsolutePrestate:     common.Hash{0x01}, // dummy for devstack, not validated at claim time
		MaxChallengeDuration: 345600,            // 4 days
		MaxProveDuration:     259200,            // 3 days
		ChallengerBond:       new(big.Int).Set(defaultZKChallengerBond),
	}
}

// zkIsInitialGame reports whether ZK_DISPUTE_GAME is the respected game and the only game type
// the fixture configures. The chain is then deployed with it, with no OPCM upgrade afterward.
func zkIsInitialGame(cfg PresetConfig) bool {
	isOther := func(gameType gameTypes.GameType) bool { return gameType != gameTypes.ZKDisputeGameType }
	return slices.Contains(cfg.RespectedGameTypes, gameTypes.ZKDisputeGameType) &&
		!slices.ContainsFunc(cfg.AddedGameTypes, isOther) &&
		!slices.ContainsFunc(cfg.RespectedGameTypes, isOther)
}

// withZKInitialGame makes ZK_DISPUTE_GAME the respected game of the initial deployment. op-deployer
// deploys it with the standard durations, which ZKDisputeGameConfigForRuntime matches.
func withZKInitialGame(_ devtest.T, _ devkeys.Keys, builder intentbuilder.Builder) {
	zk := ZKDisputeGameConfigForRuntime()
	builder.WithGlobalOverride("respectedGameType", uint32(gameTypes.ZKDisputeGameType))
	builder.WithGlobalOverride("faultGameAbsolutePrestate", zk.AbsolutePrestate)
	builder.WithGlobalOverride("zkGameChallengerBond", hexutil.EncodeBig(zk.ChallengerBond))
}

func PrestateForGameType(t devtest.CommonT, gameType gameTypes.GameType) common.Hash {
	switch gameType {
	case gameTypes.CannonKonaGameType:
		return getCannonKonaAbsolutePrestate(t)
	case gameTypes.SuperCannonKonaGameType:
		return getAbsolutePrestate(t, "rust/kona/prestate-artifacts-cannon-interop/prestate-proof.json")
	default:
		t.Require().Fail("no prestate available for game type", gameType)
		return common.Hash{}
	}
}

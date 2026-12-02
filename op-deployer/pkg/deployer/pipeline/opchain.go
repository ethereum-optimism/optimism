package pipeline

import (
	"fmt"
	"math"
	"math/big"
	"strings"

	"github.com/ethereum-optimism/optimism/op-chain-ops/addresses"
	"github.com/ethereum-optimism/optimism/op-service/jsonutil"

	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/opcm"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/standard"
	"github.com/ethereum-optimism/optimism/op-deployer/pkg/deployer/state"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/holiman/uint256"
)

// OPChainDeploymentResult must be obtained from ExecuteOPChainDeployment.
type OPChainDeploymentResult struct {
	chainID         common.Hash
	contracts       addresses.OpChainContracts
	outputContracts addresses.OpChainContracts
	initialized     bool
}

// Contracts returns the addresses emitted by DeployOPChain, matching the set
// recorded by prepare. RecordOPChainDeployment uses a separate set whose dispute
// game implementations are the ones the OPCM installs.
func (r OPChainDeploymentResult) Contracts() addresses.OpChainContracts {
	return r.outputContracts
}

func DeployOPChain(env *Env, intent *state.Intent, st *state.State, chainID common.Hash) error {
	lgr := env.Logger.New("stage", "deploy-opchain")

	if !shouldDeployOPChain(st, chainID) {
		lgr.Info("opchain deployment not needed")
		return nil
	}

	thisIntent, err := intent.Chain(chainID)
	if err != nil {
		return fmt.Errorf("failed to get chain intent: %w", err)
	}

	settlementID, private, err := PrivateChainSettlement(intent, thisIntent)
	if err != nil {
		return err
	}
	if private {
		if err := reuseSettlementContracts(st, chainID, settlementID); err != nil {
			return err
		}
		lgr.Info("opchain deployment not needed, the private chain shares its settlement chain's L1 contracts", "settlement", settlementID.Hex())
		return nil
	}

	dci, err := makeDCI(intent, thisIntent, chainID, st)
	if err != nil {
		return fmt.Errorf("error making deploy OP chain input: %w", err)
	}

	result, err := ExecuteOPChainDeployment(env, st, chainID, dci, st.ImplementationsDeployment)
	if err != nil {
		return err
	}
	// Record in memory. The stage runner writes the state after the stage succeeds.
	return RecordOPChainDeployment(st, result)
}

// ExecuteOPChainDeployment runs the deployment without recording state. impls are the
// implementations of the OPCM in dci. It sends the deployment's transactions before it returns.
func ExecuteOPChainDeployment(
	env *Env,
	st *state.State,
	chainID common.Hash,
	dci opcm.DeployOPChainInput,
	impls *addresses.ImplementationsContracts,
) (OPChainDeploymentResult, error) {
	var result OPChainDeploymentResult
	if dci.L2ChainId == nil {
		return result, fmt.Errorf("deploy OP chain input has nil L2 chain ID; expected %s", chainID.Big())
	}
	if dci.L2ChainId.Cmp(chainID.Big()) != 0 {
		return result, fmt.Errorf(
			"deploy OP chain input L2 chain ID %s does not match requested chain ID %s",
			dci.L2ChainId,
			chainID.Big(),
		)
	}
	if impls == nil || impls.OpcmV2Impl != dci.Opcm || impls.MipsImpl == (common.Address{}) {
		return result, fmt.Errorf("the implementations of OPCM %s are unknown", dci.Opcm)
	}

	lgr := env.Logger.New("stage", "deploy-opchain")
	lgr.Info("deploying OP chain using local allocs", "id", chainID.Hex())

	// We make sure that the deployer and OPCM are the same as the ones used in the dry-run, if any.
	// Skip when the deployer is the placeholder, which means non-live strategies are being used.
	if env.Deployer != standard.PlaceholderAddress {
		if err := st.CheckL1PredictInputs(env.Deployer, dci.Opcm); err != nil {
			return result, err
		}
	}

	dco, err := opcm.DeployOPChain(env.Forge, dci)
	if err != nil {
		return result, err
	}

	return ReconcileOPChainDeployment(chainID, OpChainContractsFromDeployOutput(dco), impls), nil
}

// ReconcileOPChainDeployment returns the result that a freshly receipted deployment of contracts
// records, given the implementations of its OPCM. OPCM.deploy points the proxies of the chain at
// those implementations.
func ReconcileOPChainDeployment(
	chainID common.Hash,
	contracts addresses.OpChainContracts,
	impls *addresses.ImplementationsContracts,
) OPChainDeploymentResult {
	return OPChainDeploymentResult{
		chainID:         chainID,
		contracts:       chainContractsForRecordedState(impls, contracts),
		outputContracts: contracts,
		initialized:     true,
	}
}

// RecordOPChainDeployment updates in-memory state and is safe to repeat.
func RecordOPChainDeployment(st *state.State, result OPChainDeploymentResult) error {
	if !result.initialized {
		return fmt.Errorf("cannot record an uninitialized OP chain deployment result")
	}

	st.SetChainContracts(result.chainID, result.contracts, true)
	return nil
}

// ResolveChainProofParams merges the standard dispute-game defaults with the
// intent's global and per-chain deploy overrides.
func ResolveChainProofParams(intent *state.Intent, chain *state.ChainIntent) (state.ChainProofParams, error) {
	return jsonutil.MergeJSON(
		state.ChainProofParams{
			DisputeGameType:                 standard.DisputeGameType,
			DisputeAbsolutePrestate:         standard.DisputeAbsolutePrestate,
			DisputeMaxGameDepth:             standard.DisputeMaxGameDepth,
			DisputeSplitDepth:               standard.DisputeSplitDepth,
			DisputeClockExtension:           standard.DisputeClockExtension,
			DisputeMaxClockDuration:         standard.DisputeMaxClockDuration,
			ProofMaturityDelaySeconds:       standard.ProofMaturityDelaySeconds,
			DisputeGameFinalityDelaySeconds: standard.DisputeGameFinalityDelaySeconds,
			WithdrawalDelaySeconds:          standard.WithdrawalDelaySeconds,
		},
		intent.GlobalDeployOverrides,
		chain.DeployOverrides,
	)
}

// ResolveZKChallengerBond returns the challenger bond of an initial ZK_DISPUTE_GAME deployment,
// which the zkGameChallengerBond deploy override must set. Other game types do not read the
// override and get zero. The override is not a ChainProofParams field: additional dispute games
// embed that struct and take their bond from zkDisputeGame.challengerBond.
func ResolveZKChallengerBond(intent *state.Intent, chain *state.ChainIntent, gameType uint32) (*big.Int, error) {
	if opcm.GameType(gameType) != opcm.GameTypeZKDisputeGame {
		return new(big.Int), nil
	}
	override, err := jsonutil.MergeJSON(
		struct {
			Bond hexutil.U256 `json:"zkGameChallengerBond"`
		}{},
		intent.GlobalDeployOverrides,
		chain.DeployOverrides,
	)
	if err != nil {
		return nil, fmt.Errorf("invalid zkGameChallengerBond deploy override: %w", err)
	}
	bond := (*uint256.Int)(&override.Bond).ToBig()
	if bond.Sign() == 0 {
		return nil, fmt.Errorf("ZK_DISPUTE_GAME requires a non-zero zkGameChallengerBond deploy override")
	}
	return bond, nil
}

// ResolvePreparedGameType returns the initial game type recorded by prepare after
// verifying that it matches the currently resolved game type.
func ResolvePreparedGameType(chain *state.ChainIntent, chainState *state.ChainState, current uint32) (uint32, error) {
	if chainState == nil || chainState.InitialGameType == nil {
		return 0, fmt.Errorf("chain %s has no initial game type recorded by prepare; rerun op-deployer prepare", chain.ID.Hex())
	}

	prepared := *chainState.InitialGameType
	if prepared != current {
		return 0, fmt.Errorf(
			"chain %s initial game type changed after prepare: prepared %s (%d), intent %s (%d); rerun op-deployer prepare",
			chain.ID.Hex(),
			initialGameTypeName(prepared),
			prepared,
			initialGameTypeName(current),
			current,
		)
	}
	return prepared, nil
}

func initialGameTypeName(gameType uint32) string {
	switch opcm.GameType(gameType) {
	case opcm.GameTypePermissionedCannon:
		return "PERMISSIONED_CANNON"
	case opcm.GameTypeSuperPermissioned:
		return "SUPER_PERMISSIONED"
	case opcm.GameTypeCannonKona:
		return "CANNON_KONA"
	case opcm.GameTypeSuperCannonKona:
		return "SUPER_CANNON_KONA"
	case opcm.GameTypeZKDisputeGame:
		return "ZK_DISPUTE_GAME"
	default:
		return "UNKNOWN"
	}
}

// InitialDeployRequirements defines initial game deployment requirements.
type InitialDeployRequirements struct {
	Permissionless   bool
	RequiresPrestate bool
}

// IsSuperGameType reports whether the initial game uses a super root.
func IsSuperGameType(gameType uint32) bool {
	switch opcm.GameType(gameType) {
	case opcm.GameTypeSuperCannonKona, opcm.GameTypeSuperPermissioned, opcm.GameTypeZKDisputeGame:
		return true
	default:
		return false
	}
}

// DeploymentUsesSuperRoots reports whether the starting anchors are SuperV1 roots over the
// dependency set rather than per-chain output roots. Deployed chains are ignored, their
// games being fixed on L1.
func DeploymentUsesSuperRoots(intent *state.Intent, st *state.State) (bool, error) {
	for _, chain := range intent.Chains {
		if st.IsChainDeployed(chain.ID) {
			continue
		}
		proofParams, err := ResolveChainProofParams(intent, chain)
		if err != nil {
			return false, fmt.Errorf("failed to resolve proof params for chain %s: %w", chain.ID.Hex(), err)
		}
		if IsSuperGameType(proofParams.DisputeGameType) {
			return true, nil
		}
	}
	return false, nil
}

// ValidateInitialGameTypeSet rejects an intent with more than one permissionless initial game
// type. The flag and the global override of the prestate stage commit one selected prestate to
// every chain that needs one, and a Kona prestate is not a ZK verification key. CANNON_KONA also
// has another anchor format than the super games.
func ValidateInitialGameTypeSet(gameTypes []uint32) error {
	var permissionless opcm.GameType
	found := false
	for _, gameType := range gameTypes {
		switch t := opcm.GameType(gameType); t {
		case opcm.GameTypeCannonKona, opcm.GameTypeSuperCannonKona, opcm.GameTypeZKDisputeGame:
			if found && t != permissionless {
				return fmt.Errorf("an intent can have only one permissionless initial game type (CANNON_KONA, SUPER_CANNON_KONA or ZK_DISPUTE_GAME)")
			}
			permissionless, found = t, true
		}
	}
	return nil
}

func ValidateInitialGameTypeForOPCM(gameType uint32, requireSuperGame bool, opcmAddr common.Address) error {
	var isSuperGame bool
	switch opcm.GameType(gameType) {
	case opcm.GameTypePermissionedCannon, opcm.GameTypeCannonKona:
	case opcm.GameTypeSuperPermissioned, opcm.GameTypeSuperCannonKona, opcm.GameTypeZKDisputeGame:
		isSuperGame = true
	default:
		return fmt.Errorf("unsupported initial dispute game type %d", gameType)
	}
	if isSuperGame == requireSuperGame {
		return nil
	}

	accepted := []opcm.GameType{opcm.GameTypeCannonKona, opcm.GameTypePermissionedCannon}
	enabled := "disabled"
	if requireSuperGame {
		accepted = []opcm.GameType{opcm.GameTypeSuperCannonKona, opcm.GameTypeZKDisputeGame, opcm.GameTypeSuperPermissioned}
		enabled = "enabled"
	}
	acceptedNames := make([]string, len(accepted))
	for i, acceptedType := range accepted {
		acceptedNames[i] = fmt.Sprintf("%s (%d)", initialGameTypeName(uint32(acceptedType)), acceptedType)
	}
	return fmt.Errorf(
		"initial dispute game type %s (%d) is not deployable by the OPCM at %s: it has SUPER_ROOT_GAMES_MIGRATION %s, which accepts only %s",
		initialGameTypeName(gameType),
		gameType,
		opcmAddr,
		enabled,
		strings.Join(acceptedNames, " or "),
	)
}

// ResolveInitialDeployRequirements returns requirements for a supported initial game type.
func ResolveInitialDeployRequirements(gameType uint32) (InitialDeployRequirements, error) {
	switch opcm.GameType(gameType) {
	case opcm.GameTypePermissionedCannon, opcm.GameTypeSuperPermissioned:
		return InitialDeployRequirements{}, nil
	case opcm.GameTypeCannonKona, opcm.GameTypeSuperCannonKona, opcm.GameTypeZKDisputeGame:
		return InitialDeployRequirements{
			Permissionless:   true,
			RequiresPrestate: true,
		}, nil
	default:
		return InitialDeployRequirements{}, fmt.Errorf("unsupported initial dispute game type %d", gameType)
	}
}

// BuildContinuationDCI uses the values saved by prepare.
// It reads Prestate and StartingAnchorRoot from ChainState because later steps set them.
func BuildContinuationDCI(chainID common.Hash, st *state.State) (opcm.DeployOPChainInput, error) {
	if st == nil || st.PreparedDeployment == nil || st.PreparedDeployment.Intent == nil {
		return opcm.DeployOPChainInput{}, fmt.Errorf("state was not produced by op-deployer prepare. Run op-deployer prepare")
	}
	prepared := st.PreparedDeployment
	if st.Create2Salt == (common.Hash{}) {
		return opcm.DeployOPChainInput{}, fmt.Errorf("prepared state has no CREATE2 salt. Rerun op-deployer prepare")
	}
	if prepared.Deployer == (common.Address{}) {
		return opcm.DeployOPChainInput{}, fmt.Errorf("prepared state has no predicted sender address. Rerun op-deployer prepare")
	}
	if prepared.OPCM == (common.Address{}) {
		return opcm.DeployOPChainInput{}, fmt.Errorf("prepared state has no predicted OPCM address. Rerun op-deployer prepare")
	}
	if prepared.Intent.SuperchainConfigProxy == nil || *prepared.Intent.SuperchainConfigProxy == (common.Address{}) {
		return opcm.DeployOPChainInput{}, fmt.Errorf("intent.superchainConfigProxy must be set")
	}

	if _, err := prepared.Chain(chainID); err != nil {
		return opcm.DeployOPChainInput{}, err
	}
	chainState, err := st.Chain(chainID)
	if err != nil {
		return opcm.DeployOPChainInput{}, fmt.Errorf(
			"failed to get state prepared for chain %s: %w. Rerun op-deployer prepare",
			chainID.Hex(),
			err,
		)
	}
	thisIntent, err := prepared.Intent.Chain(chainID)
	if err != nil {
		return opcm.DeployOPChainInput{}, fmt.Errorf("failed to get prepared chain intent: %w", err)
	}

	proofParams, err := ResolveChainProofParams(prepared.Intent, thisIntent)
	if err != nil {
		return opcm.DeployOPChainInput{}, fmt.Errorf("error merging prepared proof params: %w", err)
	}
	zkChallengerBond, err := ResolveZKChallengerBond(prepared.Intent, thisIntent, proofParams.DisputeGameType)
	if err != nil {
		return opcm.DeployOPChainInput{}, err
	}
	preparedGameType, err := ResolvePreparedGameType(thisIntent, chainState, proofParams.DisputeGameType)
	if err != nil {
		return opcm.DeployOPChainInput{}, err
	}
	requirements, err := ResolveInitialDeployRequirements(preparedGameType)
	if err != nil {
		return opcm.DeployOPChainInput{}, fmt.Errorf(
			"chain %s has an invalid prepared game type: %w. Rerun op-deployer prepare",
			chainID.Hex(),
			err,
		)
	}

	if requirements.RequiresPrestate {
		if chainState.Prestate == (common.Hash{}) {
			return opcm.DeployOPChainInput{}, fmt.Errorf(
				"chain %s has no prestate committed. Run op-deployer prestate",
				chainID.Hex(),
			)
		}
		if chainState.Prestate == opcm.PermissionedCannonFallbackPrestatePlaceholder {
			return opcm.DeployOPChainInput{}, fmt.Errorf(
				"chain %s has the reserved permissioned prestate placeholder committed. Rerun op-deployer prestate",
				chainID.Hex(),
			)
		}
	}

	startingAnchorRoot := opcm.DefaultStartingAnchorProposal()
	if requirements.Permissionless || chainState.StartingAnchorRoot != nil {
		if chainState.StartingAnchorRoot == nil || chainState.StartingAnchorRoot.Root == (common.Hash{}) {
			return opcm.DeployOPChainInput{}, fmt.Errorf(
				"chain %s has no valid starting anchor proposal committed. Rerun the proposal-producing stage",
				chainID.Hex(),
			)
		}
		if chainState.StartingAnchorRoot.Root == opcm.DefaultStartingAnchorRoot.Root {
			return opcm.DeployOPChainInput{}, fmt.Errorf(
				"chain %s has the permissioned starting anchor placeholder committed. Rerun the proposal-producing stage",
				chainID.Hex(),
			)
		}
		// The initial anchor must leave room for a strictly greater uint64 game sequence.
		// The field is uint64-bounded, so equality is the only invalid value representable here.
		if chainState.StartingAnchorRoot.L2SequenceNumber == math.MaxUint64 {
			return opcm.DeployOPChainInput{}, fmt.Errorf(
				"chain %s has a starting anchor sequence number that is too large. Rerun the proposal-producing stage",
				chainID.Hex(),
			)
		}

		startingAnchorRoot = opcm.Proposal{
			Root: chainState.StartingAnchorRoot.Root,
			L2SequenceNumber: new(big.Int).SetUint64(
				uint64(chainState.StartingAnchorRoot.L2SequenceNumber),
			),
		}
	}

	if requirements.RequiresPrestate {
		proofParams.DisputeAbsolutePrestate = chainState.Prestate
	}

	return BuildDeployOPChainInput(
		proofParams,
		thisIntent.Roles,
		prepared.OPCM,
		*prepared.Intent.SuperchainConfigProxy,
		chainID,
		st.Create2Salt.String(),
		thisIntent.GasLimit,
		startingAnchorRoot,
		thisIntent,
		zkChallengerBond,
	), nil
}

func makeDCI(intent *state.Intent, thisIntent *state.ChainIntent, chainID common.Hash, st *state.State) (opcm.DeployOPChainInput, error) {
	proofParams, err := ResolveChainProofParams(intent, thisIntent)
	if err != nil {
		return opcm.DeployOPChainInput{}, fmt.Errorf("error merging proof params from overrides: %w", err)
	}

	requirements, err := ResolveInitialDeployRequirements(proofParams.DisputeGameType)
	if err != nil {
		return opcm.DeployOPChainInput{}, err
	}
	if requirements.Permissionless {
		return opcm.DeployOPChainInput{}, fmt.Errorf("apply only supports permissioned deploys: permissionless chains are deployed through the prepare flow")
	}

	opcmAddr := st.ImplementationsDeployment.OpcmV2Impl
	if opcmAddr == (common.Address{}) {
		return opcm.DeployOPChainInput{}, fmt.Errorf("OPCM implementation is not deployed")
	}

	return BuildDeployOPChainInput(
		proofParams,
		thisIntent.Roles,
		opcmAddr,
		st.SuperchainDeployment.SuperchainConfigProxy,
		chainID,
		st.Create2Salt.String(),
		thisIntent.GasLimit,
		opcm.DefaultStartingAnchorProposal(),
		thisIntent,
		new(big.Int), // ZK_DISPUTE_GAME is permissionless, and apply stops above for those.
	), nil
}

func BuildDeployOPChainInput(
	proofParams state.ChainProofParams,
	roles state.ChainRoles,
	opcmAddr common.Address,
	superchainConfig common.Address,
	l2ChainID common.Hash,
	saltMixer string,
	gasLimit uint64,
	startingAnchorRoot opcm.Proposal,
	chain *state.ChainIntent,
	zkChallengerBond *big.Int,
) opcm.DeployOPChainInput {
	if gasLimit == 0 {
		gasLimit = standard.GasLimit
	}

	var cannonAbsolutePrestate common.Hash
	switch opcm.GameType(proofParams.DisputeGameType) {
	case opcm.GameTypeCannonKona:
		cannonAbsolutePrestate = opcm.PermissionedCannonFallbackPrestatePlaceholder
	case opcm.GameTypeSuperCannonKona, opcm.GameTypeSuperPermissioned, opcm.GameTypeZKDisputeGame:
		cannonAbsolutePrestate = common.Hash{}
	case opcm.GameTypePermissionedCannon:
		cannonAbsolutePrestate = proofParams.DisputeAbsolutePrestate
	}

	return opcm.DeployOPChainInput{
		OpChainProxyAdminOwner:          roles.L1ProxyAdminOwner,
		SystemConfigOwner:               roles.SystemConfigOwner,
		Batcher:                         roles.Batcher,
		UnsafeBlockSigner:               roles.UnsafeBlockSigner,
		Proposer:                        roles.Proposer,
		Challenger:                      roles.Challenger,
		BasefeeScalar:                   standard.BasefeeScalar,
		BlobBaseFeeScalar:               standard.BlobBaseFeeScalar,
		L2ChainId:                       l2ChainID.Big(),
		Opcm:                            opcmAddr,
		SaltMixer:                       saltMixer,
		GasLimit:                        gasLimit,
		DisputeGameType:                 proofParams.DisputeGameType,
		DisputeAbsolutePrestate:         proofParams.DisputeAbsolutePrestate,
		StartingAnchorRoot:              startingAnchorRoot,
		CannonAbsolutePrestate:          cannonAbsolutePrestate,
		DisputeMaxGameDepth:             new(big.Int).SetUint64(proofParams.DisputeMaxGameDepth),
		DisputeSplitDepth:               new(big.Int).SetUint64(proofParams.DisputeSplitDepth),
		DisputeClockExtension:           proofParams.DisputeClockExtension,   // 3 hours (input in seconds)
		DisputeMaxClockDuration:         proofParams.DisputeMaxClockDuration, // 3.5 days (input in seconds)
		AllowCustomDisputeParameters:    proofParams.DangerouslyAllowCustomDisputeParameters,
		ZkMaxChallengeDuration:          standard.ZKGameMaxChallengeDuration,
		ZkMaxProveDuration:              standard.ZKGameMaxProveDuration,
		ZkChallengerBond:                zkChallengerBond,
		OperatorFeeScalar:               chain.OperatorFeeScalar,
		OperatorFeeConstant:             chain.OperatorFeeConstant,
		SuperchainConfig:                superchainConfig,
		UseCustomGasToken:               chain.IsCustomGasTokenEnabled(),
		ProofMaturityDelaySeconds:       new(big.Int).SetUint64(proofParams.ProofMaturityDelaySeconds),
		DisputeGameFinalityDelaySeconds: new(big.Int).SetUint64(proofParams.DisputeGameFinalityDelaySeconds),
		WithdrawalDelaySeconds:          new(big.Int).SetUint64(proofParams.WithdrawalDelaySeconds),
		BridgeHook:                      chain.GetBridgeHook(),
	}
}

// OpChainContractsFromDeployOutput maps a DeployOPChain output to OpChainContracts
func OpChainContractsFromDeployOutput(dco opcm.DeployOPChainOutput) addresses.OpChainContracts {
	var opChainContracts addresses.OpChainContracts
	opChainContracts.OpChainProxyAdminImpl = dco.OpChainProxyAdmin
	opChainContracts.AddressManagerImpl = dco.AddressManager
	opChainContracts.L1Erc721BridgeProxy = dco.L1ERC721BridgeProxy
	opChainContracts.SystemConfigProxy = dco.SystemConfigProxy
	opChainContracts.OptimismMintableErc20FactoryProxy = dco.OptimismMintableERC20FactoryProxy
	opChainContracts.L1StandardBridgeProxy = dco.L1StandardBridgeProxy
	opChainContracts.L1CrossDomainMessengerProxy = dco.L1CrossDomainMessengerProxy
	opChainContracts.OptimismPortalProxy = dco.OptimismPortalProxy
	opChainContracts.EthLockboxProxy = dco.EthLockboxProxy
	opChainContracts.DisputeGameFactoryProxy = dco.DisputeGameFactoryProxy
	opChainContracts.AnchorStateRegistryProxy = dco.AnchorStateRegistryProxy
	opChainContracts.FaultDisputeGameImpl = dco.FaultDisputeGame
	opChainContracts.PermissionedDisputeGameImpl = dco.PermissionedDisputeGame
	opChainContracts.DelayedWethPermissionedGameProxy = dco.DelayedWETHPermissionedGameProxy
	opChainContracts.DelayedWethPermissionlessGameProxy = dco.DelayedWETHPermissionlessGameProxy
	return opChainContracts
}

func chainContractsForRecordedState(
	impls *addresses.ImplementationsContracts,
	opChainContracts addresses.OpChainContracts,
) addresses.OpChainContracts {
	if (impls.PermissionedDisputeGameImpl != common.Address{}) {
		opChainContracts.PermissionedDisputeGameImpl = impls.PermissionedDisputeGameImpl
	}
	if (impls.FaultDisputeGameImpl != common.Address{}) {
		opChainContracts.FaultDisputeGameImpl = impls.FaultDisputeGameImpl
	}

	return opChainContracts
}

// shouldDeployOPChain reports whether the given chainID still needs to be deployed.
func shouldDeployOPChain(st *state.State, chainID common.Hash) bool {
	return !st.IsChainDeployed(chainID)
}

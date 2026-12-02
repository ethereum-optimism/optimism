package state

import (
	"fmt"
	"math"
	"math/big"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/holiman/uint256"

	"github.com/ethereum-optimism/optimism/cannon/mipsevm/versions"
	"github.com/ethereum-optimism/optimism/op-chain-ops/addresses"
	"github.com/ethereum-optimism/optimism/op-chain-ops/genesis"
)

type VMType string

const (
	VMTypeAlphabet   = "ALPHABET"
	VMTypeCannon     = "CANNON"      // Corresponds to the currently released Cannon StateVersion. See: https://github.com/ethereum-optimism/optimism/blob/4c05241bc534ae5837007c32995fc62f3dd059b6/cannon/mipsevm/versions/version.go
	VMTypeCannonNext = "CANNON-NEXT" // Corresponds to the next in-development Cannon StateVersion. See: https://github.com/ethereum-optimism/optimism/blob/4c05241bc534ae5837007c32995fc62f3dd059b6/cannon/mipsevm/versions/version.go
	VMTypeZK         = "ZK"          // ZK dispute game — uses a ZK verifier instead of a MIPS VM, with super-root semantics.
)

func (v VMType) MipsVersion() uint64 {
	switch v {
	case VMTypeCannon:
		return uint64(versions.GetCurrentVersion())
	case VMTypeCannonNext:
		return uint64(versions.GetExperimentalVersion())
	default:
		// Not a mips VM - return empty value
		return 0
	}
}

// FaultGameAbsolutePrestateOverrideKey names the absolute prestate override.
const FaultGameAbsolutePrestateOverrideKey = "faultGameAbsolutePrestate"

type ChainProofParams struct {
	DisputeGameType                         uint32      `json:"respectedGameType" toml:"respectedGameType"`
	DisputeAbsolutePrestate                 common.Hash `json:"faultGameAbsolutePrestate" toml:"faultGameAbsolutePrestate"`
	DisputeMaxGameDepth                     uint64      `json:"faultGameMaxDepth" toml:"faultGameMaxDepth"`
	DisputeSplitDepth                       uint64      `json:"faultGameSplitDepth" toml:"faultGameSplitDepth"`
	DisputeClockExtension                   uint64      `json:"faultGameClockExtension" toml:"faultGameClockExtension"`
	DisputeMaxClockDuration                 uint64      `json:"faultGameMaxClockDuration" toml:"faultGameMaxClockDuration"`
	DangerouslyAllowCustomDisputeParameters bool        `json:"dangerouslyAllowCustomDisputeParameters" toml:"dangerouslyAllowCustomDisputeParameters"`
	ProofMaturityDelaySeconds               uint64      `json:"proofMaturityDelaySeconds" toml:"proofMaturityDelaySeconds"`
	DisputeGameFinalityDelaySeconds         uint64      `json:"disputeGameFinalityDelaySeconds" toml:"disputeGameFinalityDelaySeconds"`
	WithdrawalDelaySeconds                  uint64      `json:"faultGameWithdrawalDelay" toml:"faultGameWithdrawalDelay"`
	// ZKGameChallengerBond is the challenger bond of an initial ZK_DISPUTE_GAME deployment, whose
	// absolute prestate is DisputeAbsolutePrestate. Zero is unset. Additional dispute games do
	// not read it: their ZK configuration is ZKDisputeGame.
	ZKGameChallengerBond hexutil.U256 `json:"zkGameChallengerBond" toml:"zkGameChallengerBond"`
}

// ZKChallengerBond returns the ZK challenger bond, zero when unset.
func (p ChainProofParams) ZKChallengerBond() *big.Int {
	return (*uint256.Int)(&p.ZKGameChallengerBond).ToBig()
}

type AdditionalDisputeGame struct {
	ChainProofParams
	VMType        VMType
	MakeRespected bool
	// ZKDisputeGame holds ZK-specific configuration. Only used when VMType == VMTypeZK.
	ZKDisputeGame *ZKDisputeGameParams `json:"zkDisputeGame,omitempty" toml:"zkDisputeGame,omitempty"`
}

// ZKDisputeGameParams holds the configuration for a ZK dispute game in the upgrade pipeline.
type ZKDisputeGameParams struct {
	AbsolutePrestate     common.Hash  `json:"absolutePrestate" toml:"absolutePrestate"`
	MaxChallengeDuration uint64       `json:"maxChallengeDuration" toml:"maxChallengeDuration"`
	MaxProveDuration     uint64       `json:"maxProveDuration" toml:"maxProveDuration"`
	ChallengerBond       *hexutil.Big `json:"challengerBond" toml:"challengerBond"`
}

type L2DevGenesisParams struct {
	// Prefund is a map of addresses to balances (in wei), to prefund in the L2 dev genesis state.
	// This is independent of the "Prefund" functionality that may fund a default 20 test accounts.
	Prefund map[common.Address]*hexutil.U256 `json:"prefund" toml:"prefund"`
}

type CustomGasToken struct {
	Name                     string         `json:"name,omitempty" toml:"name,omitempty"`
	Symbol                   string         `json:"symbol,omitempty" toml:"symbol,omitempty"`
	InitialLiquidity         *hexutil.Big   `json:"initialLiquidity" toml:"initialLiquidity"`
	LiquidityControllerOwner common.Address `json:"liquidityControllerOwner" toml:"liquidityControllerOwner"`
}

type ChainIntent struct {
	ID                         common.Hash               `json:"id" toml:"id"`
	BaseFeeVaultRecipient      common.Address            `json:"baseFeeVaultRecipient" toml:"baseFeeVaultRecipient"`
	L1FeeVaultRecipient        common.Address            `json:"l1FeeVaultRecipient" toml:"l1FeeVaultRecipient"`
	SequencerFeeVaultRecipient common.Address            `json:"sequencerFeeVaultRecipient" toml:"sequencerFeeVaultRecipient"`
	OperatorFeeVaultRecipient  common.Address            `json:"operatorFeeVaultRecipient" toml:"operatorFeeVaultRecipient"`
	Eip1559DenominatorCanyon   uint64                    `json:"eip1559DenominatorCanyon" toml:"eip1559DenominatorCanyon"`
	Eip1559Denominator         uint64                    `json:"eip1559Denominator" toml:"eip1559Denominator"`
	Eip1559Elasticity          uint64                    `json:"eip1559Elasticity" toml:"eip1559Elasticity"`
	GasLimit                   uint64                    `json:"gasLimit" toml:"gasLimit"`
	Roles                      ChainRoles                `json:"roles" toml:"roles"`
	DeployOverrides            map[string]any            `json:"deployOverrides" toml:"deployOverrides"`
	DangerousAltDAConfig       genesis.AltDADeployConfig `json:"dangerousAltDAConfig,omitempty" toml:"dangerousAltDAConfig,omitempty"`
	AdditionalDisputeGames     []AdditionalDisputeGame   `json:"dangerousAdditionalDisputeGames" toml:"dangerousAdditionalDisputeGames,omitempty"`
	OperatorFeeScalar          uint32                    `json:"operatorFeeScalar,omitempty" toml:"operatorFeeScalar,omitempty"`
	OperatorFeeConstant        uint64                    `json:"operatorFeeConstant,omitempty" toml:"operatorFeeConstant,omitempty"`
	L1StartBlockHash           *common.Hash              `json:"l1StartBlockHash,omitempty" toml:"l1StartBlockHash,omitempty"`
	MinBaseFee                 uint64                    `json:"minBaseFee,omitempty" toml:"minBaseFee,omitempty"`
	DAFootprintGasScalar       uint16                    `json:"daFootprintGasScalar,omitempty" toml:"daFootprintGasScalar,omitempty"`
	CustomGasToken             CustomGasToken            `json:"customGasToken" toml:"customGasToken"`
	// BridgeHook is the IBridgeHook the portal screens deposits and withdrawals through.
	// Unset or zero means no hook. A pointer, because omitempty never omits a zero common.Address.
	BridgeHook *common.Address `json:"bridgeHook,omitempty" toml:"bridgeHook,omitempty"`

	// Optional. For development purposes only. Only enabled if the operation mode targets a genesis-file output.
	L2DevGenesisParams *L2DevGenesisParams `json:"l2DevGenesisParams,omitempty" toml:"l2DevGenesisParams,omitempty"`
}

type ChainRoles struct {
	L1ProxyAdminOwner common.Address `json:"l1ProxyAdminOwner" toml:"l1ProxyAdminOwner"`
	L2ProxyAdminOwner common.Address `json:"l2ProxyAdminOwner" toml:"l2ProxyAdminOwner"`
	SystemConfigOwner common.Address `json:"systemConfigOwner" toml:"systemConfigOwner"`
	UnsafeBlockSigner common.Address `json:"unsafeBlockSigner" toml:"unsafeBlockSigner"`
	Batcher           common.Address `json:"batcher" toml:"batcher"`
	Proposer          common.Address `json:"proposer" toml:"proposer"`
	Challenger        common.Address `json:"challenger" toml:"challenger"`
}

var ErrFeeVaultZeroAddress = fmt.Errorf("chain has a fee vault set to zero address")
var ErrGasLimitZeroValue = fmt.Errorf("chain has a gas limit set to zero value")
var ErrNonStandardValue = fmt.Errorf("chain contains non-standard config value")
var ErrEip1559ZeroValue = fmt.Errorf("eip1559 param is set to zero value")
var ErrIncompatibleValue = fmt.Errorf("chain contains incompatible config value")
var ErrZKDisputeGameMissingParams = fmt.Errorf("ZK dispute game is missing required params")
var ErrZKDisputeGameParamOutOfRange = fmt.Errorf("ZK dispute game param is out of range")

func (c *ChainIntent) Check() error {
	if c.ID == emptyHash {
		return fmt.Errorf("id must be set")
	}

	if err := addresses.CheckNoZeroAddresses(c.Roles); err != nil {
		return err
	}

	if c.Eip1559DenominatorCanyon == 0 ||
		c.Eip1559Denominator == 0 ||
		c.Eip1559Elasticity == 0 {
		return fmt.Errorf("%w: chainId=%s", ErrEip1559ZeroValue, c.ID)
	}

	if c.GasLimit == 0 {
		return fmt.Errorf("%w: chainId=%s", ErrGasLimitZeroValue, c.ID)
	}

	if c.BaseFeeVaultRecipient == emptyAddress ||
		c.L1FeeVaultRecipient == emptyAddress ||
		c.SequencerFeeVaultRecipient == emptyAddress ||
		c.OperatorFeeVaultRecipient == emptyAddress {
		return fmt.Errorf("%w: chainId=%s", ErrFeeVaultZeroAddress, c.ID)
	}

	// Validate CustomGasToken: if any field is set, both Name and Symbol must be present
	hasName := c.CustomGasToken.Name != ""
	hasSymbol := c.CustomGasToken.Symbol != ""
	hasAnyCustomGasTokenField := hasName || hasSymbol || c.CustomGasToken.InitialLiquidity != nil || c.CustomGasToken.LiquidityControllerOwner != (common.Address{})

	if hasAnyCustomGasTokenField {
		if !hasName {
			return fmt.Errorf("%w: CustomGasToken.Name must be set when using custom gas token, chainId=%s", ErrIncompatibleValue, c.ID)
		}
		if !hasSymbol {
			return fmt.Errorf("%w: CustomGasToken.Symbol must be set when using custom gas token, chainId=%s", ErrIncompatibleValue, c.ID)
		}

		// InitialLiquidity is optional - if not set, type(uint248).max will be used as default
		// But if it IS set, it must be non-negative
		if c.CustomGasToken.InitialLiquidity != nil && c.CustomGasToken.InitialLiquidity.ToInt().Sign() < 0 {
			return fmt.Errorf("%w: CustomGasToken.InitialLiquidity must be non-negative when custom gas token is enabled, chainId=%s", ErrIncompatibleValue, c.ID)
		}
		// LiquidityControllerOwner is optional - if not set, L2ProxyAdminOwner will be used as default
	}

	// Mirrors OPContractsManagerV2_BridgeHookNotSupported, so the user gets a readable error.
	if c.GetBridgeHook() != emptyAddress && c.IsCustomGasTokenEnabled() {
		return fmt.Errorf("%w: bridgeHook is not supported with a custom gas token, chainId=%s", ErrIncompatibleValue, c.ID)
	}

	if c.DangerousAltDAConfig.UseAltDA {
		if err := c.DangerousAltDAConfig.Check(nil); err != nil {
			return err
		}
	}

	for _, game := range c.AdditionalDisputeGames {
		// PERMISSIONED_CANNON fallbacks come from the OP chain deployment, never an additional game.
		if game.DisputeGameType == 0 || game.DisputeGameType == 1 {
			return fmt.Errorf("%w: dangerousAdditionalDisputeGames entry has respectedGameType %d; CANNON (0) and PERMISSIONED_CANNON (1) are no longer supported as additional dispute games, chainId=%s", ErrIncompatibleValue, game.DisputeGameType, c.ID)
		}
		if game.VMType == VMTypeZK {
			if game.ZKDisputeGame == nil {
				return fmt.Errorf("%w: zkDisputeGame config must be set when VMType is ZK, chainId=%s", ErrZKDisputeGameMissingParams, c.ID)
			}
			if game.ZKDisputeGame.AbsolutePrestate == (common.Hash{}) {
				return fmt.Errorf("%w: AbsolutePrestate must not be zero, chainId=%s", ErrZKDisputeGameMissingParams, c.ID)
			}
			if game.ZKDisputeGame.MaxChallengeDuration == 0 {
				return fmt.Errorf("%w: MaxChallengeDuration must be > 0, chainId=%s", ErrZKDisputeGameMissingParams, c.ID)
			}
			// Capped at uint32 max so block.timestamp + duration cannot overflow the game's uint64
			// deadline cast, which would place the deadline in the past.
			if game.ZKDisputeGame.MaxChallengeDuration > math.MaxUint32 {
				return fmt.Errorf("%w: MaxChallengeDuration must be <= %d, chainId=%s", ErrZKDisputeGameParamOutOfRange, uint64(math.MaxUint32), c.ID)
			}
			if game.ZKDisputeGame.MaxProveDuration == 0 {
				return fmt.Errorf("%w: MaxProveDuration must be > 0, chainId=%s", ErrZKDisputeGameMissingParams, c.ID)
			}
			if game.ZKDisputeGame.MaxProveDuration > math.MaxUint32 {
				return fmt.Errorf("%w: MaxProveDuration must be <= %d, chainId=%s", ErrZKDisputeGameParamOutOfRange, uint64(math.MaxUint32), c.ID)
			}
			if game.ZKDisputeGame.ChallengerBond == nil || game.ZKDisputeGame.ChallengerBond.ToInt().Sign() <= 0 {
				return fmt.Errorf("%w: ChallengerBond must be set to a positive value, chainId=%s", ErrZKDisputeGameMissingParams, c.ID)
			}
		}
	}

	return nil
}

// GetInitialLiquidity returns the native asset liquidity amount for the chain.
// If not set and custom gas token is enabled, returns type(uint248).max as the default.
// Otherwise returns zero.
func (c *ChainIntent) GetInitialLiquidity() *big.Int {
	if c.CustomGasToken.InitialLiquidity != nil {
		return c.CustomGasToken.InitialLiquidity.ToInt()
	}

	// If custom gas token is enabled but no liquidity specified, use type(uint248).max
	// This is the safe default: large enough to never go to 0, small enough to never overflow
	if c.IsCustomGasTokenEnabled() {
		maxUint248 := new(big.Int)
		maxUint248.SetString("00ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff", 16)
		return maxUint248
	}

	// When CGT is not enabled, return zero to indicate no liquidity
	return big.NewInt(0)
}

// GetLiquidityControllerOwner returns the owner of the LiquidityController.
// If not set in CustomGasToken config, defaults to L2ProxyAdminOwner.
func (c *ChainIntent) GetLiquidityControllerOwner() common.Address {
	if c.CustomGasToken.LiquidityControllerOwner != (common.Address{}) {
		return c.CustomGasToken.LiquidityControllerOwner
	}
	return c.Roles.L2ProxyAdminOwner
}

// GetBridgeHook returns the configured bridge hook, or the zero address when none is set.
func (c *ChainIntent) GetBridgeHook() common.Address {
	if c.BridgeHook == nil {
		return common.Address{}
	}
	return *c.BridgeHook
}

// IsCustomGasTokenEnabled returns true if custom gas token is enabled.
// It's enabled when both Name and Symbol are provided.
func (c *ChainIntent) IsCustomGasTokenEnabled() bool {
	return c.CustomGasToken.Name != "" && c.CustomGasToken.Symbol != ""
}

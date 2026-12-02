package params

import (
	"encoding/json"
	"fmt"
	"math/big"
	"strconv"

	"github.com/ethereum/go-ethereum/common"
)

// chainConfigFields is ChainConfig without its JSON methods, so that chainConfigJSON can
// embed it without recursing into them.
type chainConfigFields ChainConfig

// chainConfigJSON is the JSON form of ChainConfig: a go-ethereum chain config object whose
// Ethereum fork schedule is derived from the OP Stack forks, followed by the ChainConfig
// fields. Both embedded structs declare chainId, which encoding/json would drop as
// ambiguous, so it is declared directly; it leads the encoding, as in go-ethereum's.
type chainConfigJSON struct {
	ChainID *big.Int `json:"chainId"`
	ethereumForks
	chainConfigFields
}

// ethereumForks holds the Ethereum fork keys of a go-ethereum chain config, in go-ethereum's
// order. Keys that the derived schedule never sets are declared so that decoding can reject
// a value for them.
type ethereumForks struct {
	HomesteadBlock          *big.Int       `json:"homesteadBlock,omitempty"`
	DAOForkBlock            *big.Int       `json:"daoForkBlock,omitempty"`
	DAOForkSupport          bool           `json:"daoForkSupport,omitempty"`
	EIP150Block             *big.Int       `json:"eip150Block,omitempty"`
	EIP155Block             *big.Int       `json:"eip155Block,omitempty"`
	EIP158Block             *big.Int       `json:"eip158Block,omitempty"`
	ByzantiumBlock          *big.Int       `json:"byzantiumBlock,omitempty"`
	ConstantinopleBlock     *big.Int       `json:"constantinopleBlock,omitempty"`
	PetersburgBlock         *big.Int       `json:"petersburgBlock,omitempty"`
	IstanbulBlock           *big.Int       `json:"istanbulBlock,omitempty"`
	MuirGlacierBlock        *big.Int       `json:"muirGlacierBlock,omitempty"`
	BerlinBlock             *big.Int       `json:"berlinBlock,omitempty"`
	LondonBlock             *big.Int       `json:"londonBlock,omitempty"`
	ArrowGlacierBlock       *big.Int       `json:"arrowGlacierBlock,omitempty"`
	GrayGlacierBlock        *big.Int       `json:"grayGlacierBlock,omitempty"`
	MergeNetsplitBlock      *big.Int       `json:"mergeNetsplitBlock,omitempty"`
	ShanghaiTime            *uint64        `json:"shanghaiTime,omitempty"`
	CancunTime              *uint64        `json:"cancunTime,omitempty"`
	PragueTime              *uint64        `json:"pragueTime,omitempty"`
	OsakaTime               *uint64        `json:"osakaTime,omitempty"`
	BPO1Time                *uint64        `json:"bpo1Time,omitempty"`
	BPO2Time                *uint64        `json:"bpo2Time,omitempty"`
	BPO3Time                *uint64        `json:"bpo3Time,omitempty"`
	BPO4Time                *uint64        `json:"bpo4Time,omitempty"`
	BPO5Time                *uint64        `json:"bpo5Time,omitempty"`
	AmsterdamTime           *uint64        `json:"amsterdamTime,omitempty"`
	BogotaTime              *uint64        `json:"bogotaTime,omitempty"`
	UBTTime                 *uint64        `json:"ubtTime,omitempty"`
	TerminalTotalDifficulty *big.Int       `json:"terminalTotalDifficulty,omitempty"`
	DepositContractAddress  common.Address `json:"depositContractAddress"`
	EnableUBTAtGenesis      bool           `json:"enableUBTAtGenesis,omitempty"`
}

// ethereumForks returns the Ethereum fork schedule of c: every fork through the Merge
// at genesis, Shanghai with Canyon, Cancun with Ecotone, Prague with Isthmus, Osaka with
// Karst. OP Mainnet keeps the Berlin and London blocks of its pre-Bedrock history.
func (c *ChainConfig) ethereumForks() ethereumForks {
	zero := common.Big0
	out := ethereumForks{
		HomesteadBlock:          zero,
		EIP150Block:             zero,
		EIP155Block:             zero,
		EIP158Block:             zero,
		ByzantiumBlock:          zero,
		ConstantinopleBlock:     zero,
		PetersburgBlock:         zero,
		IstanbulBlock:           zero,
		MuirGlacierBlock:        zero,
		BerlinBlock:             zero,
		LondonBlock:             zero,
		ArrowGlacierBlock:       zero,
		GrayGlacierBlock:        zero,
		MergeNetsplitBlock:      zero,
		ShanghaiTime:            c.CanyonTime,
		CancunTime:              c.EcotoneTime,
		PragueTime:              c.IsthmusTime,
		OsakaTime:               c.KarstTime,
		TerminalTotalDifficulty: zero,
	}
	if c.ChainID != nil && c.ChainID.Cmp(big.NewInt(OPMainnetChainID)) == 0 {
		bedrock := big.NewInt(OPMainnetGenesisBlockNum)
		out.BerlinBlock = big.NewInt(3950000)
		out.LondonBlock = bedrock
		out.ArrowGlacierBlock = bedrock
		out.GrayGlacierBlock = bedrock
		out.MergeNetsplitBlock = bedrock
	}
	return out
}

// MarshalJSON encodes c as a go-ethereum chain config: the Ethereum fork schedule derived
// from c's OP Stack forks, followed by c's own fields.
func (c ChainConfig) MarshalJSON() ([]byte, error) {
	return json.Marshal(chainConfigJSON{
		ChainID:           c.ChainID,
		ethereumForks:     c.ethereumForks(),
		chainConfigFields: chainConfigFields(c),
	})
}

// UnmarshalJSON decodes a go-ethereum chain config that carries the OP Stack fields.
// Only the OP Stack fields are kept: the Ethereum fork schedule is derived from them.
// An Ethereum fork key that contradicts the derivation is rejected, because a client
// reading the input as a go-ethereum chain config would build a different chain than
// the decoded config describes; absent and unknown keys are accepted.
func (c *ChainConfig) UnmarshalJSON(input []byte) error {
	var dec chainConfigJSON
	if err := json.Unmarshal(input, &dec); err != nil {
		return err
	}
	out := ChainConfig(dec.chainConfigFields)
	out.ChainID = dec.ChainID
	if err := checkEthereumSchedule(&dec.ethereumForks, out.ethereumForks()); err != nil {
		return err
	}
	*c = out
	return nil
}

// checkEthereumSchedule returns an error naming the first Ethereum fork key that is set
// in dec to a value other than the one in derived.
func checkEthereumSchedule(dec *ethereumForks, derived ethereumForks) error {
	for _, f := range []struct {
		key       string
		got, want *big.Int
	}{
		{"homesteadBlock", dec.HomesteadBlock, derived.HomesteadBlock},
		{"daoForkBlock", dec.DAOForkBlock, derived.DAOForkBlock},
		{"eip150Block", dec.EIP150Block, derived.EIP150Block},
		{"eip155Block", dec.EIP155Block, derived.EIP155Block},
		{"eip158Block", dec.EIP158Block, derived.EIP158Block},
		{"byzantiumBlock", dec.ByzantiumBlock, derived.ByzantiumBlock},
		{"constantinopleBlock", dec.ConstantinopleBlock, derived.ConstantinopleBlock},
		{"petersburgBlock", dec.PetersburgBlock, derived.PetersburgBlock},
		{"istanbulBlock", dec.IstanbulBlock, derived.IstanbulBlock},
		{"muirGlacierBlock", dec.MuirGlacierBlock, derived.MuirGlacierBlock},
		{"berlinBlock", dec.BerlinBlock, derived.BerlinBlock},
		{"londonBlock", dec.LondonBlock, derived.LondonBlock},
		{"arrowGlacierBlock", dec.ArrowGlacierBlock, derived.ArrowGlacierBlock},
		{"grayGlacierBlock", dec.GrayGlacierBlock, derived.GrayGlacierBlock},
		{"mergeNetsplitBlock", dec.MergeNetsplitBlock, derived.MergeNetsplitBlock},
		{"terminalTotalDifficulty", dec.TerminalTotalDifficulty, derived.TerminalTotalDifficulty},
	} {
		if f.got != nil && (f.want == nil || f.got.Cmp(f.want) != 0) {
			return contradiction(f.key, f.got.String(), formatBig(f.want))
		}
	}
	for _, f := range []struct {
		key       string
		got, want *uint64
	}{
		{"shanghaiTime", dec.ShanghaiTime, derived.ShanghaiTime},
		{"cancunTime", dec.CancunTime, derived.CancunTime},
		{"pragueTime", dec.PragueTime, derived.PragueTime},
		{"osakaTime", dec.OsakaTime, derived.OsakaTime},
		{"bpo1Time", dec.BPO1Time, derived.BPO1Time},
		{"bpo2Time", dec.BPO2Time, derived.BPO2Time},
		{"bpo3Time", dec.BPO3Time, derived.BPO3Time},
		{"bpo4Time", dec.BPO4Time, derived.BPO4Time},
		{"bpo5Time", dec.BPO5Time, derived.BPO5Time},
		{"amsterdamTime", dec.AmsterdamTime, derived.AmsterdamTime},
		{"bogotaTime", dec.BogotaTime, derived.BogotaTime},
		{"ubtTime", dec.UBTTime, derived.UBTTime},
	} {
		if f.got != nil && (f.want == nil || *f.got != *f.want) {
			return contradiction(f.key, strconv.FormatUint(*f.got, 10), formatTime(f.want))
		}
	}
	if dec.DAOForkSupport != derived.DAOForkSupport {
		return contradiction("daoForkSupport", strconv.FormatBool(dec.DAOForkSupport), strconv.FormatBool(derived.DAOForkSupport))
	}
	if dec.EnableUBTAtGenesis != derived.EnableUBTAtGenesis {
		return contradiction("enableUBTAtGenesis", strconv.FormatBool(dec.EnableUBTAtGenesis), strconv.FormatBool(derived.EnableUBTAtGenesis))
	}
	if dec.DepositContractAddress != derived.DepositContractAddress {
		return contradiction("depositContractAddress", dec.DepositContractAddress.Hex(), derived.DepositContractAddress.Hex())
	}
	return nil
}

func contradiction(key, got, want string) error {
	return fmt.Errorf("chain config key %q is %s, but the OP Stack fork schedule implies %s", key, got, want)
}

func formatBig(v *big.Int) string {
	if v == nil {
		return "no fork"
	}
	return v.String()
}

func formatTime(v *uint64) string {
	if v == nil {
		return "no fork"
	}
	return strconv.FormatUint(*v, 10)
}

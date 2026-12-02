package forge

import (
	"bytes"
	"encoding/json"
	"fmt"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
)

// Transaction is an unsigned transaction that forge recorded for a script. It has no fees or gas
// limit: txmgr sets them. A contract creation has no To.
type Transaction struct {
	From       common.Address   `json:"from"`
	To         *common.Address  `json:"to"`
	Nonce      hexutil.Uint64   `json:"nonce"`
	Value      *hexutil.U256    `json:"value"`
	Input      hexutil.Bytes    `json:"input"`
	ChainID    *hexutil.Big     `json:"chainId"`
	Type       hexutil.Uint64   `json:"type"`
	AccessList types.AccessList `json:"accessList"`
}

func decodeTransaction(data []byte) (Transaction, error) {
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(data, &fields); err != nil {
		return Transaction{}, err
	}
	// Not chainId: forge leaves it out of a contract creation of a run without an RPC, whose
	// transactions are not sent.
	for _, name := range []string{"from", "to", "nonce", "value", "input"} {
		value, ok := fields[name]
		if !ok || (name != "to" && bytes.Equal(bytes.TrimSpace(value), []byte("null"))) {
			return Transaction{}, fmt.Errorf("missing %s", name)
		}
	}
	// Fail closed rather than silently dropping authorizations, blob data, or future fields
	// that could change what txmgr signs. Only ordinary transaction fields are supported.
	for name := range fields {
		switch name {
		case "from", "to", "nonce", "value", "input", "chainId", "type", "accessList",
			"gas", "gasPrice", "maxFeePerGas", "maxPriorityFeePerGas":
		default:
			return Transaction{}, fmt.Errorf("unsupported transaction field %q", name)
		}
	}
	var tx Transaction
	if err := json.Unmarshal(data, &tx); err != nil {
		return Transaction{}, err
	}
	return tx, nil
}

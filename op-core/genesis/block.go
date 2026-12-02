package genesis

import (
	"bytes"
	"fmt"
	"math/big"
	"slices"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	gethparams "github.com/ethereum/go-ethereum/params"
	"github.com/ethereum/go-ethereum/rlp"
	"github.com/ethereum/go-ethereum/trie"
	"github.com/holiman/uint256"

	"github.com/ethereum-optimism/optimism/op-core/predeploys"
)

// ToBlock returns the genesis block: the header fields of g over the state root of g.Alloc,
// with an empty body. An unset gas limit is go-ethereum's genesis gas limit, an unset base
// fee is 1 gwei and an unset difficulty is zero. The OP Stack forks active at genesis add
// the header fields of the Ethereum forks they include:
//   - Canyon (Shanghai): the root of an empty withdrawals list, and an empty one in the body.
//   - Ecotone (Cancun): a zero parent beacon block root and the blob gas fields, zero if unset.
//     Before Ecotone a set excess blob gas is kept.
//   - Isthmus (Prague): the hash of empty requests. The withdrawals root is the storage root
//     of the L2ToL1MessagePasser predeploy.
func (g *Genesis) ToBlock() *types.Block {
	head := &types.Header{
		ParentHash:    g.ParentHash,
		UncleHash:     types.EmptyUncleHash,
		Coinbase:      g.Coinbase,
		Root:          stateRoot(g.Alloc),
		TxHash:        types.EmptyTxsHash,
		ReceiptHash:   types.EmptyReceiptsHash,
		Difficulty:    g.Difficulty,
		Number:        new(big.Int).SetUint64(g.Number),
		GasLimit:      g.GasLimit,
		GasUsed:       g.GasUsed,
		Time:          g.Timestamp,
		Extra:         g.ExtraData,
		MixDigest:     g.Mixhash,
		Nonce:         types.EncodeNonce(g.Nonce),
		BaseFee:       g.BaseFee,
		ExcessBlobGas: g.ExcessBlobGas,
	}
	if head.GasLimit == 0 {
		head.GasLimit = gethparams.GenesisGasLimit
	}
	if head.Difficulty == nil {
		head.Difficulty = new(big.Int)
	}
	if head.BaseFee == nil {
		head.BaseFee = new(big.Int).SetUint64(gethparams.InitialBaseFee)
	}
	var withdrawals []*types.Withdrawal
	if g.Config.IsCanyon(g.Timestamp) {
		head.WithdrawalsHash = &types.EmptyWithdrawalsHash
		withdrawals = []*types.Withdrawal{}
	}
	if g.Config.IsEcotone(g.Timestamp) {
		head.ParentBeaconRoot = new(common.Hash)
		head.ExcessBlobGas = valueOrZero(g.ExcessBlobGas)
		head.BlobGasUsed = valueOrZero(g.BlobGasUsed)
	}
	if g.Config.IsIsthmus(g.Timestamp) {
		root := storageRoot(g.Alloc, predeploys.L2ToL1MessagePasserAddr)
		head.WithdrawalsHash = &root
		head.RequestsHash = &types.EmptyRequestsHash
	}
	return types.NewBlockWithHeader(head).WithBody(types.Body{Withdrawals: withdrawals})
}

func valueOrZero(v *uint64) *uint64 {
	if v == nil {
		return new(uint64)
	}
	return v
}

// stateRoot returns the root of the state trie of alloc. Every account of alloc is in the
// trie, an empty one too.
func stateRoot(alloc types.GenesisAlloc) common.Hash {
	leaves := make([]trieLeaf, 0, len(alloc))
	for addr, account := range alloc {
		balance := new(uint256.Int)
		if account.Balance != nil {
			balance = uint256.MustFromBig(account.Balance)
		}
		enc, err := rlp.EncodeToBytes(&types.StateAccount{
			Nonce:    account.Nonce,
			Balance:  balance,
			Root:     storageRoot(alloc, addr),
			CodeHash: crypto.Keccak256(account.Code),
		})
		if err != nil {
			panic(fmt.Errorf("encoding genesis account %s: %w", addr, err))
		}
		leaves = append(leaves, trieLeaf{crypto.Keccak256(addr[:]), enc})
	}
	return trieRoot(leaves)
}

// storageRoot returns the storage root of the account at addr in alloc. An account that
// alloc does not have has the empty root, like an account without storage.
func storageRoot(alloc types.GenesisAlloc, addr common.Address) common.Hash {
	account := alloc[addr]
	leaves := make([]trieLeaf, 0, len(account.Storage))
	for slot, value := range account.Storage {
		if value == (common.Hash{}) {
			continue // a zero value is the absence of the slot
		}
		enc, err := rlp.EncodeToBytes(common.TrimLeftZeroes(value[:]))
		if err != nil {
			panic(fmt.Errorf("encoding storage slot %s of %s: %w", slot, addr, err))
		}
		leaves = append(leaves, trieLeaf{crypto.Keccak256(slot[:]), enc})
	}
	return trieRoot(leaves)
}

// trieLeaf is a key and value of a secure trie: the key is the hash of the account
// address or storage slot.
type trieLeaf struct{ key, value []byte }

// trieRoot returns the root of the trie with the given leaves, whose keys are distinct.
func trieRoot(leaves []trieLeaf) common.Hash {
	// A stack trie takes its keys in ascending order.
	slices.SortFunc(leaves, func(a, b trieLeaf) int { return bytes.Compare(a.key, b.key) })
	st := trie.NewStackTrie(nil)
	for _, l := range leaves {
		if err := st.Update(l.key, l.value); err != nil {
			panic(fmt.Errorf("building genesis trie: %w", err))
		}
	}
	return st.Hash()
}

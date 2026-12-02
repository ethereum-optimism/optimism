package genesis

import (
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-core/forks"
	forkstest "github.com/ethereum-optimism/optimism/op-core/forks/test"
	"github.com/ethereum-optimism/optimism/op-core/predeploys"
	"github.com/ethereum-optimism/optimism/op-service/ptr"
)

// TestToBlockWithdrawalsRoot pins the withdrawals root of the fixture genesis: from
// Isthmus it is the L2ToL1MessagePasser storage root, before it the empty withdrawals
// root.
func TestToBlockWithdrawalsRoot(t *testing.T) {
	g := fixture(forkstest.AtGenesisThrough(forks.Isthmus))
	block := g.ToBlock()
	require.Equal(t,
		common.HexToHash("0xc14a972ff37a31d58badf880928348d5ce3fa02d50a3d935686d937d6b68b071"),
		*block.Header().WithdrawalsHash)
	require.NotNil(t, block.Withdrawals())
	require.Empty(t, block.Withdrawals())

	g = fixture(forkstest.AtGenesisThrough(forks.Holocene))
	require.Equal(t, types.EmptyWithdrawalsHash, *g.ToBlock().Header().WithdrawalsHash)
}

// TestToBlockDefaults pins the header values ToBlock gives unset fields, which no golden
// vector covers: the fixture sets them all.
func TestToBlockDefaults(t *testing.T) {
	g := fixture(forkstest.AtGenesisThrough(forks.Ecotone))
	g.GasLimit = 0
	g.BaseFee = nil
	g.Difficulty = nil
	g.ExcessBlobGas = nil
	g.BlobGasUsed = nil
	head := g.ToBlock().Header()
	require.Equal(t, uint64(4712388), head.GasLimit)
	require.Equal(t, big.NewInt(1_000_000_000), head.BaseFee)
	require.Zero(t, head.Difficulty.Sign())
	require.Equal(t, ptr.New[uint64](0), head.ExcessBlobGas)
	require.Equal(t, ptr.New[uint64](0), head.BlobGasUsed)
	require.Equal(t, &common.Hash{}, head.ParentBeaconRoot)

	g = fixture(forkstest.AtGenesisThrough(forks.Regolith))
	g.ExcessBlobGas = ptr.New[uint64](5)
	head = g.ToBlock().Header()
	require.Equal(t, ptr.New[uint64](5), head.ExcessBlobGas, "a set excess blob gas is kept before Ecotone")
	require.Nil(t, head.BlobGasUsed)
	require.Nil(t, head.ParentBeaconRoot)
	require.Nil(t, head.WithdrawalsHash)
}

// TestStateRoot pins stateRoot to the root go-ethereum's state database computes for the same
// alloc, which keeps an empty account and one without a balance.
func TestStateRoot(t *testing.T) {
	alloc := fixtureAlloc()
	alloc[common.HexToAddress("0x00000000000000000000000000000000000beef1")] = types.Account{}
	alloc[common.HexToAddress("0x00000000000000000000000000000000000beef2")] = types.Account{Nonce: 3, Code: []byte{0x00}}
	require.Equal(t,
		common.HexToHash("0x17d2a1462f5b37a057ced577297d24c275efecde8ef1b53c79982c79c25cdd8b"),
		stateRoot(alloc))
	require.Equal(t, types.EmptyRootHash, stateRoot(types.GenesisAlloc{}))
}

// TestStorageRoot pins storageRoot to the roots go-ethereum's state database computes for the
// same storage.
func TestStorageRoot(t *testing.T) {
	addr := predeploys.L2ToL1MessagePasserAddr
	storage := map[common.Hash]common.Hash{
		{0x01}:                          {0x02},
		common.BigToHash(big.NewInt(7)): common.BigToHash(big.NewInt(0x1234)),
		{0x05}:                          {}, // zero values are not stored
	}
	require.Equal(t,
		common.HexToHash("0x494d8ce4a991aa3310a547052a1b56e0ff645cec6095e068842fadcbfa209948"),
		storageRoot(types.GenesisAlloc{addr: {Storage: storage}}, addr))
	many := make(map[common.Hash]common.Hash)
	for i := range int64(300) {
		many[common.BigToHash(big.NewInt(i))] = common.BigToHash(big.NewInt(i*i + 1))
	}
	require.Equal(t,
		common.HexToHash("0x41b76207fef93e9417eb978dbe52a985974570bb80fb092cd4365257ec7f4069"),
		storageRoot(types.GenesisAlloc{addr: {Storage: many}}, addr))
	require.Equal(t, types.EmptyRootHash, storageRoot(types.GenesisAlloc{addr: {}}, addr))
	require.Equal(t, types.EmptyRootHash, storageRoot(types.GenesisAlloc{}, addr))
}

package interopbridge

import (
	"context"
	"errors"
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/stretchr/testify/require"

	optypes "github.com/ethereum-optimism/optimism/op-core/types"
	"github.com/ethereum-optimism/optimism/op-service/bigs"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/retry"
)

// stubBlockRefs replies to head lookups with the next scripted result.
type stubBlockRefs struct {
	results []stubHead
	calls   int
}

type stubHead struct {
	time uint64
	err  error
}

func (s *stubBlockRefs) BlockRefByLabel(ctx context.Context, label eth.BlockLabel) (eth.BlockRef, error) {
	next := s.results[min(s.calls, len(s.results)-1)]
	s.calls++
	if next.err != nil {
		return eth.BlockRef{}, next.err
	}
	return eth.BlockRef{Number: uint64(s.calls), Time: next.time}, nil
}

func (s *stubBlockRefs) BlockRefByNumber(ctx context.Context, num uint64) (eth.BlockRef, error) {
	panic("not used")
}

func (s *stubBlockRefs) BlockRefByHash(ctx context.Context, hash common.Hash) (eth.BlockRef, error) {
	panic("not used")
}

func TestAwaitTime(t *testing.T) {
	t.Run("returns once the head reaches the time", func(t *testing.T) {
		cl := &stubBlockRefs{results: []stubHead{{time: 99}, {time: 100}}}
		require.NoError(t, awaitTime(cl)(context.Background(), 100))
		require.Equal(t, 2, cl.calls)
	})

	t.Run("keeps waiting after a lookup failure", func(t *testing.T) {
		cl := &stubBlockRefs{results: []stubHead{{err: errors.New("no reply")}, {time: 100}}}
		require.NoError(t, awaitTime(cl)(context.Background(), 100))
		require.Equal(t, 2, cl.calls)
	})

	t.Run("reports the head it was still waiting on", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		err := awaitTime(&stubBlockRefs{results: []stubHead{{time: 99}}})(ctx, 100)
		require.ErrorIs(t, err, context.Canceled)
		require.ErrorContains(t, err, "timestamp 99")
	})

	t.Run("reports the lookup failure it was still retrying", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		lookupErr := errors.New("no reply")
		err := awaitTime(&stubBlockRefs{results: []stubHead{{err: lookupErr}}})(ctx, 100)
		require.ErrorIs(t, err, lookupErr)
		require.ErrorIs(t, err, context.Canceled)
	})
}

// stubBalances serves balances by block number. A block in missing fails its first
// read, like a load-balanced backend that has not yet seen the block.
type stubBalances struct {
	byBlock map[uint64]int64
	missing map[uint64]bool
	reads   []*big.Int
}

func (s *stubBalances) BalanceAt(ctx context.Context, account common.Address, blockNumber *big.Int) (*big.Int, error) {
	s.reads = append(s.reads, blockNumber)
	if blockNumber == nil {
		return nil, errors.New("read at latest")
	}
	num := bigs.Uint64Strict(blockNumber)
	if s.missing[num] {
		delete(s.missing, num)
		return nil, errors.New("header not found")
	}
	return big.NewInt(s.byBlock[num]), nil
}

func TestBalanceChangeInBlock(t *testing.T) {
	t.Run("measures the change in the given block", func(t *testing.T) {
		cl := &stubBalances{byBlock: map[uint64]int64{9: 5, 10: 15, 11: 100}}
		before, after, err := balanceChangeInBlock(context.Background(), cl, retry.Fixed(0), common.Address{}, big.NewInt(10))
		require.NoError(t, err)
		require.Equal(t, big.NewInt(5), before)
		require.Equal(t, big.NewInt(15), after)
	})

	t.Run("retries a backend that has not seen the block", func(t *testing.T) {
		cl := &stubBalances{byBlock: map[uint64]int64{9: 0, 10: 7}, missing: map[uint64]bool{10: true}}
		before, after, err := balanceChangeInBlock(context.Background(), cl, retry.Fixed(0), common.Address{}, big.NewInt(10))
		require.NoError(t, err)
		require.Equal(t, big.NewInt(0), before)
		require.Equal(t, big.NewInt(7), after)
		require.Len(t, cl.reads, 3)
	})

	t.Run("reports a read that never succeeds", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		_, _, err := balanceChangeInBlock(ctx, &stubBalances{}, retry.Fixed(0), common.Address{}, big.NewInt(10))
		require.ErrorIs(t, err, context.Canceled)
		require.ErrorContains(t, err, "block 9")
	})
}

// stubInclusion serves receipts in order (the last one repeats) and knows only the blocks in known.
type stubInclusion struct {
	receipts []common.Hash
	known    map[common.Hash]eth.BlockRef
	calls    int
}

func (s *stubInclusion) TransactionReceipt(ctx context.Context, txHash common.Hash) (*optypes.Receipt, error) {
	hash := s.receipts[min(s.calls, len(s.receipts)-1)]
	s.calls++
	return &optypes.Receipt{Receipt: types.Receipt{TxHash: txHash, BlockHash: hash}}, nil
}

func (s *stubInclusion) BlockRefByHash(ctx context.Context, hash common.Hash) (eth.BlockRef, error) {
	ref, ok := s.known[hash]
	if !ok {
		return eth.BlockRef{}, ethereum.NotFound
	}
	return ref, nil
}

func TestCanonicalReceipt(t *testing.T) {
	sealed := common.Hash{0x02}
	known := map[common.Hash]eth.BlockRef{sealed: {Hash: sealed, Number: 10}}

	t.Run("fetches the receipt again until its block is found", func(t *testing.T) {
		cl := &stubInclusion{receipts: []common.Hash{{0x01}, sealed}, known: known}
		rec, err := canonicalReceipt(context.Background(), cl, 10, retry.Fixed(0), common.Hash{0xaa})
		require.NoError(t, err)
		require.Equal(t, sealed, rec.BlockHash)
		require.Equal(t, 2, cl.calls)
	})

	t.Run("reports a block that is never found", func(t *testing.T) {
		cl := &stubInclusion{receipts: []common.Hash{{0x01}}, known: known}
		_, err := canonicalReceipt(context.Background(), cl, 3, retry.Fixed(0), common.Hash{0xaa})
		require.ErrorIs(t, err, ethereum.NotFound)
		require.Equal(t, 3, cl.calls)
	})
}

// stubLatestBalances serves "latest" balances by chain.
type stubLatestBalances struct{ bal int64 }

func (s stubLatestBalances) BalanceAt(ctx context.Context, account common.Address, blockNumber *big.Int) (*big.Int, error) {
	return big.NewInt(s.bal), nil
}

func TestRequireFunded(t *testing.T) {
	chain := func(name string, id uint64, bal int64) FundedChain {
		return FundedChain{Name: name, ChainID: eth.ChainIDFromUInt64(id), Client: stubLatestBalances{bal}}
	}

	t.Run("passes when funded on every chain", func(t *testing.T) {
		require.NoError(t, RequireFunded(context.Background(), common.Address{}, chain("A", 10, 1), chain("B", 20, 1)))
	})

	t.Run("names every unfunded chain", func(t *testing.T) {
		err := RequireFunded(context.Background(), common.Address{}, chain("A", 10, 0), chain("B", 20, 1), chain("C", 30, 0))
		require.ErrorContains(t, err, "must be funded on both chains to start")
		require.ErrorContains(t, err, "chain A (chain ID 10) has 0 ETH, chain C (chain ID 30) has 0 ETH")
		require.NotContains(t, err.Error(), "chain B")
	})
}

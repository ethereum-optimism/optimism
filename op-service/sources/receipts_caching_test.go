package sources

import (
	"context"
	"errors"
	"math/rand"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	optypes "github.com/ethereum-optimism/optimism/op-core/types"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum/go-ethereum/common"
	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
)

type mockReceiptsProvider struct {
	mock.Mock
}

func (m *mockReceiptsProvider) FetchReceipts(ctx context.Context, blockInfo eth.BlockInfo, txHashes []common.Hash) (optypes.Receipts, error) {
	block := eth.ToBlockID(blockInfo)
	args := m.Called(ctx, block, txHashes)
	return args.Get(0).(optypes.Receipts), args.Error(1)
}

func TestCachingReceiptsProvider_Caching(t *testing.T) {
	block, receipts := randomRpcBlockAndReceipts(rand.New(rand.NewSource(69)), 4)
	txHashes := receiptTxHashes(receipts)
	blockid := block.BlockID()
	mrp := new(mockReceiptsProvider)
	rp := NewCachingReceiptsProvider(mrp, nil, 1)
	ctx, done := context.WithTimeout(context.Background(), 10*time.Second)
	defer done()

	opReceipts, err := optypes.FromGethReceipts(receipts)
	require.NoError(t, err)
	mrp.On("FetchReceipts", ctx, blockid, txHashes).
		Return(opReceipts, error(nil)).
		Once() // receipts should be cached after first fetch

	bInfo, _, _ := block.Info(true, true)
	for i := 0; i < 4; i++ {
		gotRecs, err := rp.FetchReceipts(ctx, bInfo, txHashes)
		require.NoError(t, err)
		for i, gotRec := range gotRecs {
			requireEqualReceipt(t, receipts[i], &gotRec.Receipt)
		}
	}
	mrp.AssertExpectations(t)
}

func TestCachingReceiptsProvider_Concurrency(t *testing.T) {
	block, receipts := randomRpcBlockAndReceipts(rand.New(rand.NewSource(69)), 4)
	txHashes := receiptTxHashes(receipts)
	blockid := block.BlockID()
	mrp := new(mockReceiptsProvider)
	rp := NewCachingReceiptsProvider(mrp, nil, 1)

	opReceipts, err := optypes.FromGethReceipts(receipts)
	require.NoError(t, err)
	mrp.On("FetchReceipts", mock.Anything, blockid, txHashes).
		Return(opReceipts, error(nil)).
		Once() // receipts should be cached after first fetch

	runConcurrentFetchingTest(t, rp, 32, receipts, block)

	mrp.AssertExpectations(t)
}

func TestCachingReceiptsProvider_FailedFetchReleasesLock(t *testing.T) {
	block, receipts := randomRpcBlockAndReceipts(rand.New(rand.NewSource(69)), 4)
	txHashes := receiptTxHashes(receipts)
	mrp := new(mockReceiptsProvider)
	rp := NewCachingReceiptsProvider(mrp, nil, 1)

	mrp.On("FetchReceipts", mock.Anything, block.BlockID(), txHashes).
		Return(optypes.Receipts(nil), errors.New("fetch failed")).
		Once()

	bInfo, _, _ := block.Info(true, true)
	_, err := rp.FetchReceipts(t.Context(), bInfo, txHashes)
	require.ErrorContains(t, err, "fetch failed")
	require.Empty(t, rp.fetching, "a failed fetch must not leave its per-block lock behind")
	mrp.AssertExpectations(t)
}

func TestCachingReceiptsProvider_FailedFetchKeepsWaitersOnSameLock(t *testing.T) {
	block, receipts := randomRpcBlockAndReceipts(rand.New(rand.NewSource(69)), 4)
	blockID := block.BlockID()
	txHashes := receiptTxHashes(receipts)
	mrp := new(mockReceiptsProvider)
	rp := NewCachingReceiptsProvider(mrp, nil, 1)
	var waiting *receiptFetchLock
	unavailable := errors.New("temporarily unavailable")
	mrp.On("FetchReceipts", mock.Anything, blockID, txHashes).
		Run(func(mock.Arguments) {
			// Retain the reference a second caller takes before waiting.
			waiting = rp.retainFetchingLock(blockID.Hash)
		}).
		Return(optypes.Receipts(nil), unavailable).
		Once()

	bInfo, _, _ := block.Info(true, true)
	_, err := rp.FetchReceipts(t.Context(), bInfo, txHashes)
	require.ErrorIs(t, err, unavailable)
	late := rp.retainFetchingLock(blockID.Hash)
	require.Same(t, waiting, late)
	rp.releaseFetchingLock(blockID.Hash, late)
	require.Same(t, waiting, rp.fetching[blockID.Hash])
	rp.releaseFetchingLock(blockID.Hash, waiting)
	require.Empty(t, rp.fetching)
	mrp.AssertExpectations(t)
}

// gatedReceiptsProvider fails every fetch, holding call n until gates[n-1] is closed.
type gatedReceiptsProvider struct {
	calls atomic.Int32
	gates []chan struct{}
}

func (p *gatedReceiptsProvider) FetchReceipts(context.Context, eth.BlockInfo, []common.Hash) (optypes.Receipts, error) {
	<-p.gates[p.calls.Add(1)-1]
	return nil, errors.New("temporarily unavailable")
}

func TestCachingReceiptsProvider_FailedFetchDoesNotOverlapWaiters(t *testing.T) {
	block, _ := randomRpcBlockAndReceipts(rand.New(rand.NewSource(69)), 1)
	bInfo, _, _ := block.Info(true, true)
	inner := &gatedReceiptsProvider{gates: []chan struct{}{make(chan struct{}), make(chan struct{}), make(chan struct{})}}
	close(inner.gates[2])
	rp := NewCachingReceiptsProvider(inner, nil, 1)
	users := func() int {
		rp.fetchingMu.Lock()
		defer rp.fetchingMu.Unlock()
		if mu := rp.fetching[block.Hash]; mu != nil {
			return mu.users
		}
		return 0
	}

	var wg sync.WaitGroup
	errs := make(chan error, 3)
	fetch := func() {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, err := rp.FetchReceipts(t.Context(), bInfo, nil)
			errs <- err
		}()
	}

	fetch() // A fetches
	require.Eventually(t, func() bool { return inner.calls.Load() == 1 }, 5*time.Second, time.Millisecond)
	fetch() // B queues behind A
	require.Eventually(t, func() bool { return users() == 2 }, 5*time.Second, time.Millisecond)
	close(inner.gates[0]) // A fails, B fetches next
	require.Eventually(t, func() bool { return inner.calls.Load() == 2 }, 5*time.Second, time.Millisecond)
	fetch() // C arrives while B fetches
	require.Never(t, func() bool { return inner.calls.Load() > 2 }, 100*time.Millisecond, time.Millisecond,
		"a new caller fetched while a waiter's fetch was in flight")
	close(inner.gates[1])
	wg.Wait()

	close(errs)
	for err := range errs {
		require.ErrorContains(t, err, "temporarily unavailable")
	}
	require.EqualValues(t, 3, inner.calls.Load())
	require.Empty(t, rp.fetching)
}

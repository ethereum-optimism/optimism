package sources

import (
	"context"
	"errors"
	"math/rand"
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

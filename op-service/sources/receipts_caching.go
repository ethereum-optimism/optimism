package sources

import (
	"context"
	"sync"

	optypes "github.com/ethereum-optimism/optimism/op-core/types"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/sources/caching"
	"github.com/ethereum/go-ethereum/common"
)

// A CachingReceiptsProvider caches successful receipt fetches from the inner
// ReceiptsProvider. It also avoids duplicate in-flight requests per block hash.
type CachingReceiptsProvider struct {
	inner ReceiptsProvider
	cache *caching.LRUCache[common.Hash, optypes.Receipts]

	// lock fetching process for each block hash to avoid duplicate requests
	fetching   map[common.Hash]*receiptFetchLock
	fetchingMu sync.Mutex // protects the map and each lock's users count
}

type receiptFetchLock struct {
	sync.Mutex
	users int
}

func NewCachingReceiptsProvider(inner ReceiptsProvider, m caching.Metrics, cacheSize int) *CachingReceiptsProvider {
	return &CachingReceiptsProvider{
		inner:    inner,
		cache:    caching.NewLRUCache[common.Hash, optypes.Receipts](m, "receipts", cacheSize),
		fetching: make(map[common.Hash]*receiptFetchLock),
	}
}

func NewCachingRPCReceiptsProvider(client rpcClient, log log.Logger, config RPCReceiptsConfig, m caching.Metrics, cacheSize int) *CachingReceiptsProvider {
	return NewCachingReceiptsProvider(NewRPCReceiptsFetcher(client, log, config), m, cacheSize)
}

func (p *CachingReceiptsProvider) retainFetchingLock(blockHash common.Hash) *receiptFetchLock {
	p.fetchingMu.Lock()
	defer p.fetchingMu.Unlock()

	mu := p.fetching[blockHash]
	if mu == nil {
		mu = new(receiptFetchLock)
		p.fetching[blockHash] = mu
	}
	mu.users++
	return mu
}

func (p *CachingReceiptsProvider) releaseFetchingLock(blockHash common.Hash, mu *receiptFetchLock) {
	p.fetchingMu.Lock()
	defer p.fetchingMu.Unlock()

	mu.users--
	// Callers already waiting must share this lock with new callers.
	if mu.users == 0 {
		delete(p.fetching, blockHash)
	}
}

// FetchReceipts fetches receipts for the given block and transaction hashes
// it expects that the inner FetchReceipts implementation handles validation
func (p *CachingReceiptsProvider) FetchReceipts(ctx context.Context, blockInfo eth.BlockInfo, txHashes []common.Hash) (optypes.Receipts, error) {
	block := eth.ToBlockID(blockInfo)
	if r, ok := p.cache.Get(block.Hash); ok {
		return r, nil
	}

	mu := p.retainFetchingLock(block.Hash)
	defer p.releaseFetchingLock(block.Hash, mu)
	mu.Lock()
	defer mu.Unlock()
	// Other routine might have fetched in the meantime
	if r, ok := p.cache.Get(block.Hash); ok {
		return r, nil
	}

	r, err := p.inner.FetchReceipts(ctx, blockInfo, txHashes)
	if err != nil {
		return nil, err
	}

	p.cache.Add(block.Hash, r)
	return r, nil
}

func (p *CachingReceiptsProvider) isInnerNil() bool {
	return p.inner == nil
}

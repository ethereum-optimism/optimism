package raftwallogdb

import (
	"fmt"
	"testing"

	"github.com/stretchr/testify/require"

	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
)

// openBenchDB opens a database holding block 0 and blocks more blocks of logs logs each.
func openBenchDB(b *testing.B, blocks uint64, logs uint32) *DB {
	b.Helper()
	db, err := Open(b.TempDir(), cacheTestChain, testLogger(b))
	require.NoError(b, err)
	b.Cleanup(func() { _ = db.Close() })
	base := forkBlockID(0, 0)
	require.NoError(b, db.SealBlock(forkBlockID(0, 1).Hash, base, 0))
	sealFork(b, db, 0, base, blocks, func(uint64) uint32 { return logs })
	return db
}

var benchLogCounts = []uint32{1, 10_000, 100_000}

// BenchmarkContains measures a lookup into a block of the given size that an earlier lookup has
// cached.
func BenchmarkContains(b *testing.B) {
	for _, logs := range benchLogCounts {
		b.Run(fmt.Sprintf("logs=%d", logs), func(b *testing.B) {
			db := openBenchDB(b, 1, logs)
			q := forkQuery(0, 1, logs-1)
			_, err := db.Contains(q)
			require.NoError(b, err)
			b.ReportAllocs()
			for b.Loop() {
				if _, err := db.Contains(q); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}

// BenchmarkContainsFirstLookup measures the lookup that caches a block of the given size: it
// reads the block's raft-wal entry and writes its hashes to the cache. It looks up one block after
// the other, and empties the cache, off the clock, each time it has cached them all.
func BenchmarkContainsFirstLookup(b *testing.B) {
	const blocks = 8
	for _, logs := range benchLogCounts {
		b.Run(fmt.Sprintf("logs=%d", logs), func(b *testing.B) {
			db := openBenchDB(b, blocks, logs)
			b.ReportAllocs()
			for i := 0; b.Loop(); i++ {
				n := uint64(i%blocks) + 1
				if n == 1 {
					b.StopTimer()
					db.containsCache.reset()
					b.StartTimer()
				}
				if _, err := db.Contains(forkQuery(0, n, logs-1)); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}

// BenchmarkContainsAcrossBlocks cycles lookups across many large cached blocks, so no single
// block stays hot.
func BenchmarkContainsAcrossBlocks(b *testing.B) {
	const blocks, logs = 64, 100_000
	db := openBenchDB(b, blocks, logs)
	queries := make([]messages.ContainsQuery, blocks)
	for i := range queries {
		queries[i] = forkQuery(0, uint64(i+1), uint32(i*1_847)%logs)
		_, err := db.Contains(queries[i])
		require.NoError(b, err)
	}
	b.ReportAllocs()
	for i := 0; b.Loop(); i++ {
		if _, err := db.Contains(queries[i%blocks]); err != nil {
			b.Fatal(err)
		}
	}
}

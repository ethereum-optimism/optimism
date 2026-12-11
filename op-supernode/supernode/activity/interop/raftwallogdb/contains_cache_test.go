package raftwallogdb

import (
	"crypto/subtle"
	"encoding/binary"
	"errors"
	"fmt"
	"math/rand"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/stretchr/testify/require"
	"golang.org/x/sync/errgroup"

	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/testlog"

	"github.com/ethereum-optimism/optimism/op-core/interop"
	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
)

var cacheTestChain = eth.ChainIDFromUInt64(10)

func testLogger(t testing.TB) log.Logger {
	return testlog.Logger(t, log.LevelError)
}

// A fork is one history of blocks: blocks of different forks at the same height differ in their
// hash and in every log hash, and in nothing else.
func forkBlockID(fork byte, n uint64) eth.BlockID {
	var h common.Hash
	h[0], h[1] = 0xB1, fork
	binary.BigEndian.PutUint64(h[24:], n)
	return eth.BlockID{Hash: h, Number: n}
}

func forkLogHash(fork byte, n uint64, i uint32) common.Hash {
	var h common.Hash
	h[0], h[1] = 0x10, fork
	binary.BigEndian.PutUint32(h[16:], i)
	binary.BigEndian.PutUint64(h[24:], n)
	return h
}

// sealFork seals the blocks after parent up to and including to, as blocks of fork. Block n has
// logs(n) logs and timestamp 2n.
func sealFork(t testing.TB, db *DB, fork byte, parent eth.BlockID, to uint64, logs func(n uint64) uint32) eth.BlockID {
	t.Helper()
	for n := parent.Number + 1; n <= to; n++ {
		for i := uint32(0); i < logs(n); i++ {
			require.NoError(t, db.AddLog(forkLogHash(fork, n, i), parent, i, nil))
		}
		blk := forkBlockID(fork, n)
		require.NoError(t, db.SealBlock(parent.Hash, blk, n*2))
		parent = blk
	}
	return parent
}

// forkQuery asks for log i of block n of fork.
func forkQuery(fork byte, n uint64, i uint32) messages.ContainsQuery {
	return forkQueryAt(fork, n, i, n*2)
}

// forkQueryAt asks for log i of block n of fork, as a message that gives the block this timestamp.
func forkQueryAt(fork byte, n uint64, i uint32, timestamp uint64) messages.ContainsQuery {
	return messages.ContainsQuery{
		Timestamp: timestamp,
		BlockNum:  n,
		LogIdx:    i,
		Checksum: messages.ChecksumArgs{
			BlockNumber: n, LogIndex: i, Timestamp: timestamp, ChainID: cacheTestChain, LogHash: forkLogHash(fork, n, i),
		}.Checksum(),
	}
}

func twoLogs(uint64) uint32 { return 2 }

// containsUncached answers a query as Contains does, without the cache.
func containsUncached(d *DB, query messages.ContainsQuery) (messages.BlockSeal, error) {
	if err := d.checkContainsRange(query); err != nil {
		return messages.BlockSeal{}, err
	}
	seal, _, err := d.containsFromWAL(query)
	return seal, err
}

// requireAnswersFromWAL asserts that Contains gives the answer the raft-wal entry gives, on the
// lookup that may cache the block and on the one after it.
func requireAnswersFromWAL(t *testing.T, db *DB, query messages.ContainsQuery) {
	t.Helper()
	want, wantErr := containsUncached(db, query)
	for _, lookup := range []string{"first", "second"} {
		got, err := db.Contains(query)
		require.Equal(t, want, got, "%s lookup of %+v", lookup, query)
		if wantErr == nil {
			require.NoError(t, err, "%s lookup of %+v", lookup, query)
		} else {
			require.EqualError(t, err, wantErr.Error(), "%s lookup of %+v", lookup, query)
		}
	}
}

// TestContainsCache_MatchesWAL runs random seals, reorgs, clears and reopens, and after each step
// asks for logs of every block that was ever sealed at the heights around the database's range,
// including the blocks that a reorg has since replaced.
func TestContainsCache_MatchesWAL(t *testing.T) {
	t.Parallel()
	type sealed struct {
		fork byte
		n    uint64
		logs uint32
	}
	for seed := int64(1); seed <= 4; seed++ {
		t.Run(fmt.Sprintf("seed=%d", seed), func(t *testing.T) {
			t.Parallel()
			rng := rand.New(rand.NewSource(seed))
			dir := t.TempDir()
			db, err := Open(dir, cacheTestChain, testLogger(t))
			require.NoError(t, err)
			defer func() { _ = db.Close() }()

			var (
				history []sealed // every block ever sealed
				fork    byte
				head    eth.BlockID
			)
			logCounts := map[uint64]uint32{}
			logs := func(n uint64) uint32 { return logCounts[n] }
			seal := func(to uint64) {
				for n := head.Number + 1; n <= to; n++ {
					logCounts[n] = uint32(rng.Intn(40))
					history = append(history, sealed{fork, n, logCounts[n]})
				}
				head = sealFork(t, db, fork, head, to, logs)
			}
			// startAt seals the first block of an empty database. Its parent hash is not zero, so
			// that Open does not take it for a virtual parent of the old layout (see compat_virtual_parent.go) and hide it.
			startAt := func(n uint64) {
				fork++
				head = forkBlockID(fork, n)
				require.NoError(t, db.SealBlock(forkBlockID(fork, n-1).Hash, head, n*2))
				history = append(history, sealed{fork, n, 0})
			}
			check := func() {
				first, latest := db.firstBlock, db.latest.Number
				for _, b := range history {
					if b.n+2 < first || b.n > latest+2 {
						continue
					}
					requireAnswersFromWAL(t, db, forkQuery(b.fork, b.n, b.logs)) // one past the last log
					if b.logs == 0 {
						continue
					}
					requireAnswersFromWAL(t, db, forkQuery(b.fork, b.n, 0))
					requireAnswersFromWAL(t, db, forkQuery(b.fork, b.n, b.logs-1))
					requireAnswersFromWAL(t, db, forkQueryAt(b.fork, b.n, 0, b.n*2+1))
				}
			}

			startAt(1 + uint64(rng.Intn(1000)))
			for step := 0; step < 40; step++ {
				switch op := rng.Intn(10); {
				case op < 5:
					seal(head.Number + 1 + uint64(rng.Intn(3)))
				case op < 8 && head.Number > db.firstBlock:
					target := db.firstBlock + uint64(rng.Intn(int(head.Number-db.firstBlock)))
					targetSeal, err := db.FindSealedBlock(target)
					require.NoError(t, err)
					head = targetSeal.ID()
					require.NoError(t, db.Rewind(head))
					fork++
				case op < 9:
					require.NoError(t, db.Clear())
					startAt(1 + uint64(rng.Intn(1000)))
				default:
					require.NoError(t, db.Close())
					reopened, err := Open(dir, cacheTestChain, testLogger(t))
					require.NoError(t, err)
					db = reopened
				}
				check()
			}
		})
	}
}

// TestContainsCache_ReorgDropsReplacedBlocks rewinds a database whose every block is cached, and
// seals other blocks in place of the removed ones: no log of a removed block is found again.
func TestContainsCache_ReorgDropsReplacedBlocks(t *testing.T) {
	t.Parallel()
	db := tempDB(t)
	const last = 70
	forkAt := map[uint64]byte{} // the fork whose block the database holds at each height
	head := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(forkBlockID(0, 1).Hash, head, 0))
	sealFork(t, db, 0, head, last, twoLogs)

	check := func(forks byte) {
		for n := uint64(1); n <= last; n++ {
			for fork := byte(0); fork <= forks; fork++ {
				_, err := db.Contains(forkQuery(fork, n, 1))
				if fork == forkAt[n] {
					require.NoError(t, err, "block %d of fork %d is in the database", n, fork)
				} else {
					require.ErrorIs(t, err, interop.ErrConflict, "block %d of fork %d is not in the database", n, fork)
				}
			}
			require.True(t, db.containsCache.isCached(n), "block %d", n)
		}
	}
	check(0)

	for i, target := range []uint64{68, 64, 63, 1} {
		fork := byte(i + 1)
		seal, err := db.FindSealedBlock(target)
		require.NoError(t, err)
		require.NoError(t, db.Rewind(seal.ID()))
		require.False(t, db.containsCache.isCached(1), "a rewind empties the cache")
		sealFork(t, db, fork, seal.ID(), last, twoLogs)
		for n := target + 1; n <= last; n++ {
			forkAt[n] = fork
		}
		check(fork)
	}

	// A rewind to the latest block removes nothing, and keeps the cache.
	latest, ok := db.LatestSealedBlock()
	require.True(t, ok)
	require.NoError(t, db.Rewind(latest))
	require.True(t, db.containsCache.isCached(last))
}

// TestContainsCache_ClearEmpties clears a database whose blocks are cached, and seals blocks of
// other heights at the positions of the old ones: a message that names a new block's height with
// an old block's log is not found.
func TestContainsCache_ClearEmpties(t *testing.T) {
	t.Parallel()
	db := tempDB(t)
	base := forkBlockID(0, 10)
	require.NoError(t, db.SealBlock(forkBlockID(0, 9).Hash, base, 20))
	sealFork(t, db, 0, base, 14, twoLogs)
	for n := uint64(11); n <= 14; n++ {
		_, err := db.Contains(forkQuery(0, n, 0))
		require.NoError(t, err)
		require.True(t, db.containsCache.isCached(n-10))
	}

	require.NoError(t, db.Clear())
	for pos := uint64(0); pos <= 4; pos++ {
		require.False(t, db.containsCache.isCached(pos), "position %d", pos)
	}
	for _, file := range []*os.File{db.containsCache.blocksFile, db.containsCache.hashesFile} {
		info, err := file.Stat()
		require.NoError(t, err)
		require.Zero(t, info.Size(), file.Name())
	}

	// Block 22 takes the position that block 12 had. Give it block 12's timestamp, which the old
	// cached record would confirm.
	base = forkBlockID(1, 20)
	require.NoError(t, db.SealBlock(forkBlockID(1, 19).Hash, base, 20))
	for n := uint64(21); n <= 24; n++ {
		blk := forkBlockID(1, n)
		require.NoError(t, db.AddLog(forkLogHash(1, n, 0), base, 0, nil))
		require.NoError(t, db.SealBlock(base.Hash, blk, (n-10)*2))
		base = blk
	}
	old := messages.ContainsQuery{Timestamp: 24, BlockNum: 22, LogIdx: 0}
	old.Checksum = messages.ChecksumArgs{
		BlockNumber: 22, LogIndex: 0, Timestamp: 24, ChainID: cacheTestChain, LogHash: forkLogHash(0, 12, 0),
	}.Checksum()
	requireAnswersFromWAL(t, db, old)
	_, err := db.Contains(old)
	require.ErrorIs(t, err, interop.ErrConflict)
}

// TestContainsCache_LargeBlock looks up logs past the 16-bit range in a cached block.
func TestContainsCache_LargeBlock(t *testing.T) {
	t.Parallel()
	db := tempDB(t)
	const logs = 70_000
	base := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(forkBlockID(0, 1).Hash, base, 0))
	sealFork(t, db, 0, base, 1, func(uint64) uint32 { return logs })
	for _, i := range []uint32{0, 65_535, 65_536, logs - 1, logs} {
		requireAnswersFromWAL(t, db, forkQuery(0, 1, i))
		requireAnswersFromWAL(t, db, forkQuery(1, 1, i))
	}
	require.True(t, db.containsCache.isCached(1))
	require.NoError(t, db.w.Close())
	for _, i := range []uint32{0, 65_535, 65_536, logs - 1} {
		_, err := db.Contains(forkQuery(0, 1, i))
		require.NoError(t, err, "log %d", i)
	}
}

// TestContainsCache_SecondLookupSkipsWAL closes the raft-wal under the database. Every message in
// a block that a lookup has cached is still confirmed. Nothing else is answered: not a message in
// a block that no lookup has found a message in, and not a message that a cached block does not
// hold.
func TestContainsCache_SecondLookupSkipsWAL(t *testing.T) {
	t.Parallel()
	db := tempDB(t)
	head := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(forkBlockID(0, 1).Hash, head, 0))
	logs := func(n uint64) uint32 { return uint32(n) * 3 }
	sealFork(t, db, 0, head, 5, logs)

	for _, n := range []uint64{3, 1, 4, 2} {
		_, err := db.Contains(forkQuery(0, n, 1))
		require.NoError(t, err)
	}
	_, err := db.Contains(forkQuery(1, 5, 1))
	require.ErrorIs(t, err, interop.ErrConflict)
	require.NoError(t, db.w.Close())

	for n := uint64(1); n <= 4; n++ {
		for i := uint32(0); i < logs(n); i++ {
			seal, err := db.Contains(forkQuery(0, n, i))
			require.NoError(t, err, "log %d of block %d", i, n)
			require.Equal(t, messages.BlockSeal{Hash: forkBlockID(0, n).Hash, Number: n, Timestamp: n * 2}, seal)
		}
	}
	for name, query := range map[string]messages.ContainsQuery{
		"block that is not cached": forkQuery(0, 5, 1),
		"log of another fork":      forkQuery(1, 1, 1),
		"wrong timestamp":          forkQueryAt(0, 1, 1, 3),
		"log index past the last":  forkQuery(0, 1, logs(1)),
	} {
		_, err = db.Contains(query)
		require.ErrorIs(t, err, interop.ErrDatabaseFailure, name)
		require.NotErrorIs(t, err, interop.ErrConflict, name)
	}
}

// TestContainsCache_ReadsOnlyCachedPositions puts the record of a cached block at the position of
// a block that is not cached, as stale bytes would be: the cache does not answer for it.
func TestContainsCache_ReadsOnlyCachedPositions(t *testing.T) {
	t.Parallel()
	c, err := openContainsCache(t.TempDir(), testLogger(t))
	require.NoError(t, err)
	defer c.close()
	rec := blockRecord{Hash: hash(0xB1), Timestamp: 7, LogCount: 1, hashes: hash(0xAA).Bytes()}
	c.put(3, rec)
	block, logHash, ok := c.logHash(3, 0)
	require.True(t, ok)
	require.Equal(t, cachedBlock{Hash: rec.Hash, Timestamp: 7}, block)
	require.Equal(t, hash(0xAA), logHash)

	var record [cacheRecordSize]byte
	_, err = c.blocksFile.ReadAt(record[:], 3*cacheRecordSize)
	require.NoError(t, err)
	for _, pos := range []int64{2, 5, 70} {
		_, err = c.blocksFile.WriteAt(record[:], pos*cacheRecordSize)
		require.NoError(t, err)
		_, _, ok = c.logHash(uint64(pos), 0)
		require.False(t, ok, "position %d", pos)
	}
}

// TestContainsCache_RecordPastTheHashes puts a record under the current mask whose log count
// runs past the written hashes, as noise from a lost page could: the lookups past the hashes miss,
// and the cache stays on.
func TestContainsCache_RecordPastTheHashes(t *testing.T) {
	t.Parallel()
	c, err := openContainsCache(t.TempDir(), testLogger(t))
	require.NoError(t, err)
	defer c.close()
	c.put(3, blockRecord{Hash: hash(0xB1), Timestamp: 7, LogCount: 1, hashes: hash(0xAA).Bytes()})

	var buf [cacheRecordSize]byte
	encodeCacheRecord(buf[:], cacheRecord{block: cachedBlock{Hash: hash(0xB1), Timestamp: 7}, logCount: 3})
	subtle.XORBytes(buf[:], buf[:], c.mask[:])
	_, err = c.blocksFile.WriteAt(buf[:], 3*cacheRecordSize)
	require.NoError(t, err)

	_, logHash, ok := c.logHash(3, 0)
	require.True(t, ok)
	require.Equal(t, hash(0xAA), logHash)
	for _, i := range []uint32{1, 2} {
		_, _, ok := c.logHash(3, i)
		require.False(t, ok, "log %d", i)
	}
	require.NotNil(t, c.blocksFile)
}

// TestContainsCache_EmptiedOnOpen leaves the cache files of other blocks at the same heights in
// the directory, as a process that died would: Open must not answer from them.
func TestContainsCache_EmptiedOnOpen(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	paths := []string{filepath.Join(dir, cacheBlocksFileName), filepath.Join(dir, cacheHashesFileName)}
	db, err := Open(dir, cacheTestChain, testLogger(t))
	require.NoError(t, err)
	base := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(common.Hash{}, base, 0))
	sealFork(t, db, 0, base, 3, twoLogs)
	for n := uint64(1); n <= 3; n++ {
		_, err := db.Contains(forkQuery(0, n, 0))
		require.NoError(t, err)
	}
	var stale [][]byte
	for _, path := range paths {
		content, err := os.ReadFile(path)
		require.NoError(t, err)
		require.NotEmpty(t, content)
		stale = append(stale, content)
	}

	// Replace blocks 1..3, then close: the cache files go with the database.
	require.NoError(t, db.Rewind(base))
	sealFork(t, db, 1, base, 3, twoLogs)
	require.NoError(t, db.Close())
	for _, path := range paths {
		require.NoFileExists(t, path)
	}

	for i, path := range paths {
		require.NoError(t, os.WriteFile(path, stale[i], 0o644))
	}
	db, err = Open(dir, cacheTestChain, testLogger(t))
	require.NoError(t, err)
	defer func() { _ = db.Close() }()
	for _, path := range paths {
		info, err := os.Stat(path)
		require.NoError(t, err)
		require.Zero(t, info.Size(), path)
	}
	for n := uint64(1); n <= 3; n++ {
		_, err := db.Contains(forkQuery(0, n, 0))
		require.ErrorIs(t, err, interop.ErrConflict, "block %d of the replaced fork", n)
		_, err = db.Contains(forkQuery(1, n, 0))
		require.NoError(t, err, "block %d", n)
	}
}

// TestContainsCache_ConcurrentLookups has lookups fill the cache from several goroutines while
// blocks are sealed.
func TestContainsCache_ConcurrentLookups(t *testing.T) {
	t.Parallel()
	db := tempDB(t)
	const blocks, logs = 20, 8
	base := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(common.Hash{}, base, 0))
	head := sealFork(t, db, 0, base, blocks, func(uint64) uint32 { return logs })

	var readers errgroup.Group
	for r := 0; r < 8; r++ {
		readers.Go(func() error {
			for n := uint64(1); n <= blocks; n++ {
				for i := uint32(0); i < logs; i++ {
					seal, err := db.Contains(forkQuery(0, n, i))
					if err != nil {
						return fmt.Errorf("log %d of block %d: %w", i, n, err)
					}
					if seal.Hash != forkBlockID(0, n).Hash {
						return fmt.Errorf("log %d of block %d: got block %s", i, n, seal.Hash)
					}
					if _, err := db.Contains(forkQuery(1, n, i)); err == nil {
						return fmt.Errorf("log %d of block %d: found a log of another fork", i, n)
					}
				}
			}
			return nil
		})
	}
	sealFork(t, db, 0, head, blocks+10, twoLogs)
	require.NoError(t, readers.Wait())
}

// TestContainsCache_LostPages zeroes the cache files of cached blocks, as when the kernel loses
// their pages, then closes the files: every lookup still gets the raft-wal entry's answer, and
// only the failed reads of the closed files turn the cache off.
// TestContainsCache_BytesFromBeforeARewind covers a lost page that reads as earlier bytes.
func TestContainsCache_LostPages(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	logger, logs := testlog.CaptureLogger(t, log.LevelError)
	db, err := Open(dir, cacheTestChain, logger)
	require.NoError(t, err)
	defer func() { _ = db.Close() }()
	base := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(forkBlockID(0, 1).Hash, base, 0))
	sealFork(t, db, 0, base, 4, twoLogs)

	// zeroHash asks for a log whose hash is zero, which zeros in an unmasked cache would confirm.
	zeroHash := func(n uint64) messages.ContainsQuery {
		q := messages.ContainsQuery{Timestamp: n * 2, BlockNum: n, LogIdx: 1}
		q.Checksum = messages.ChecksumArgs{BlockNumber: n, LogIndex: 1, Timestamp: n * 2, ChainID: cacheTestChain}.Checksum()
		return q
	}
	check := func(damage string) {
		for n := uint64(1); n <= 4; n++ {
			queries := []messages.ContainsQuery{zeroHash(n)}
			for i := uint32(0); i < 3; i++ {
				queries = append(queries, forkQuery(0, n, i), forkQuery(1, n, i))
			}
			for _, query := range queries {
				want, wantErr := containsUncached(db, query)
				got, err := db.Contains(query)
				require.Equal(t, want, got, "%s: %+v", damage, query)
				require.Equal(t, wantErr == nil, err == nil, "%s: %+v", damage, query)
				require.NotErrorIs(t, err, interop.ErrDatabaseFailure, "%s: %+v", damage, query)
			}
		}
	}
	check("intact")
	require.True(t, db.containsCache.isCached(4))

	zero := func(name string) {
		path := filepath.Join(dir, name)
		info, err := os.Stat(path)
		require.NoError(t, err)
		require.NotZero(t, info.Size())
		require.NoError(t, os.WriteFile(path, make([]byte, info.Size()), 0o644))
	}
	zero(cacheHashesFileName)
	check("zeroed hashes")
	zero(cacheBlocksFileName)
	check("zeroed records")
	require.True(t, db.containsCache.isCached(4))
	require.Nil(t, logs.FindLog(testlog.NewMessageContainsFilter("Contains cache is off")))

	require.NoError(t, db.containsCache.hashesFile.Close())
	require.NoError(t, db.containsCache.blocksFile.Close())
	check("closed files")
	require.Nil(t, db.containsCache.blocksFile)
	require.NoFileExists(t, filepath.Join(dir, cacheBlocksFileName))
	logs.RequireMessageContainedOnce(t, "Contains cache is off")
	check("cache off")
}

// TestContainsCache_ReadFailureTurnsItOff fails the reads of a cache file: the first failed read
// turns the cache off, and logs it.
func TestContainsCache_ReadFailureTurnsItOff(t *testing.T) {
	t.Parallel()
	rec := blockRecord{Hash: hash(0xB1), Timestamp: 7, LogCount: 1, hashes: hash(0xAA).Bytes()}
	for name, file := range map[string]func(c *containsCache) *os.File{
		"Records": func(c *containsCache) *os.File { return c.blocksFile },
		"Hashes":  func(c *containsCache) *os.File { return c.hashesFile },
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()
			logger, logs := testlog.CaptureLogger(t, log.LevelError)
			c, err := openContainsCache(t.TempDir(), logger)
			require.NoError(t, err)
			defer c.close()
			c.put(3, rec)
			c.put(4, rec)
			require.NoError(t, file(c).Close())
			for _, pos := range []uint64{3, 4} {
				_, _, ok := c.logHash(pos, 0)
				require.False(t, ok, "position %d", pos)
			}
			require.Nil(t, c.blocksFile)
			logs.RequireMessageContainedOnce(t, "Contains cache is off")
		})
	}
}

// TestContainsCache_BytesFromBeforeARewind puts the bytes that a cache file held before a Rewind
// back under the blocks cached after it, as a file system may when it loses a page. It then asks
// for every log hash the database ever held, as every log of every block: each lookup still gets
// the raft-wal entry's answer.
func TestContainsCache_BytesFromBeforeARewind(t *testing.T) {
	t.Parallel()
	const last = 4
	for name, stale := range map[string][]string{
		"Hashes":  {cacheHashesFileName},
		"Records": {cacheBlocksFileName},
		"Both":    {cacheBlocksFileName, cacheHashesFileName},
	} {
		t.Run(name, func(t *testing.T) {
			t.Parallel()
			dir := t.TempDir()
			db, err := Open(dir, cacheTestChain, testLogger(t))
			require.NoError(t, err)
			defer func() { _ = db.Close() }()
			base := forkBlockID(0, 0)
			require.NoError(t, db.SealBlock(forkBlockID(0, 1).Hash, base, 0))
			sealFork(t, db, 0, base, last, twoLogs)
			cache := func(fork func(n uint64) byte, order ...uint64) {
				for _, n := range order {
					_, err := db.Contains(forkQuery(fork(n), n, 0))
					require.NoError(t, err)
				}
			}
			// The two orders put each block's hashes at another place before and after the Rewind.
			cache(func(uint64) byte { return 0 }, 4, 1, 2, 3)
			before := map[string][]byte{}
			for _, file := range stale {
				before[file], err = os.ReadFile(filepath.Join(dir, file))
				require.NoError(t, err)
			}

			target, err := db.FindSealedBlock(2)
			require.NoError(t, err)
			require.NoError(t, db.Rewind(target.ID()))
			sealFork(t, db, 1, target.ID(), last, twoLogs)
			forkAt := func(n uint64) byte {
				if n > 2 {
					return 1
				}
				return 0
			}
			cache(forkAt, 1, 2, 3, 4)
			for file, content := range before {
				require.NoError(t, os.WriteFile(filepath.Join(dir, file), content, 0o644))
			}

			logHashes := []common.Hash{{}}
			for fork := byte(0); fork < 2; fork++ {
				for n := uint64(1); n <= last; n++ {
					logHashes = append(logHashes, forkLogHash(fork, n, 0), forkLogHash(fork, n, 1))
				}
			}
			for _, logHash := range logHashes {
				for n := uint64(1); n <= last; n++ {
					for logIdx := uint32(0); logIdx < 3; logIdx++ {
						for timestamp := uint64(2); timestamp <= 2*last; timestamp += 2 {
							query := messages.ContainsQuery{Timestamp: timestamp, BlockNum: n, LogIdx: logIdx}
							query.Checksum = messages.ChecksumArgs{
								BlockNumber: n, LogIndex: logIdx, Timestamp: timestamp, ChainID: cacheTestChain, LogHash: logHash,
							}.Checksum()
							requireAnswersFromWAL(t, db, query)
						}
					}
				}
			}
			for n := uint64(1); n <= last; n++ {
				_, err := db.Contains(forkQuery(forkAt(n), n, 1))
				require.NoError(t, err, "block %d", n)
			}
			require.NotNil(t, db.containsCache.blocksFile, "stale bytes are noise, not a failed read")
		})
	}
}

// TestContainsCache_LogIndexPastTheBlock asks for a log index past a cached block's last log, with
// the hash that the cache file holds at that place: a log of the next cached block.
func TestContainsCache_LogIndexPastTheBlock(t *testing.T) {
	t.Parallel()
	db := tempDB(t)
	base := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(forkBlockID(0, 1).Hash, base, 0))
	sealFork(t, db, 0, base, 3, twoLogs)
	for n := uint64(1); n <= 3; n++ { // in this order, so that their hashes are adjacent in the file
		_, err := db.Contains(forkQuery(0, n, 0))
		require.NoError(t, err)
	}
	for _, c := range []struct {
		logIdx         uint32
		neighbor       uint64
		neighborLogIdx uint32
	}{{2, 2, 0}, {3, 2, 1}, {4, 3, 0}} {
		query := messages.ContainsQuery{Timestamp: 2, BlockNum: 1, LogIdx: c.logIdx}
		query.Checksum = messages.ChecksumArgs{
			BlockNumber: 1, LogIndex: c.logIdx, Timestamp: 2, ChainID: cacheTestChain,
			LogHash: forkLogHash(0, c.neighbor, c.neighborLogIdx),
		}.Checksum()
		_, err := db.Contains(query)
		require.ErrorIs(t, err, interop.ErrConflict, "log index %d", c.logIdx)
	}
}

// TestContainsCache_WritesOnce checks the parts of the rule that each byte of the files is
// written at most once under one mask: a cached block is not written again, a failed write or
// truncate turns the cache off, and a record cannot span two pages.
func TestContainsCache_WritesOnce(t *testing.T) {
	t.Parallel()
	require.Zero(t, 4096%cacheRecordSize, "records must not span pages")
	require.Zero(t, 4096%logHashSize, "hashes must not span pages")
	first := blockRecord{Hash: hash(0xB1), Timestamp: 7, LogCount: 1, hashes: hash(0xAA).Bytes()}
	second := blockRecord{Hash: hash(0xB2), Timestamp: 8, LogCount: 1, hashes: hash(0xBB).Bytes()}

	t.Run("CachedBlock", func(t *testing.T) {
		c, err := openContainsCache(t.TempDir(), testLogger(t))
		require.NoError(t, err)
		defer c.close()
		c.put(3, first)
		c.put(3, second)
		block, logHash, ok := c.logHash(3, 0)
		require.True(t, ok)
		require.Equal(t, cachedBlock{Hash: first.Hash, Timestamp: 7}, block)
		require.Equal(t, hash(0xAA), logHash)
		info, err := c.hashesFile.Stat()
		require.NoError(t, err)
		require.EqualValues(t, logHashSize, info.Size())
	})

	failures := map[string]func(t *testing.T, c *containsCache){
		"HashesWrite": func(t *testing.T, c *containsCache) {
			require.NoError(t, c.hashesFile.Close())
			c.put(4, second)
		},
		"RecordWrite": func(t *testing.T, c *containsCache) {
			require.NoError(t, c.blocksFile.Close())
			c.put(4, second)
		},
		"HashesTruncate": func(t *testing.T, c *containsCache) {
			require.NoError(t, c.hashesFile.Close())
			c.reset()
		},
		"RecordsTruncate": func(t *testing.T, c *containsCache) {
			require.NoError(t, c.blocksFile.Close())
			c.reset()
		},
	}
	for name, fail := range failures {
		t.Run(name, func(t *testing.T) {
			logger, logs := testlog.CaptureLogger(t, log.LevelError)
			c, err := openContainsCache(t.TempDir(), logger)
			require.NoError(t, err)
			defer c.close()
			c.put(3, first)
			fail(t, c)
			logs.RequireMessageContainedOnce(t, "Contains cache is off")
			require.Nil(t, c.blocksFile)
			c.put(5, second)
			for _, pos := range []uint64{3, 4, 5} {
				_, _, ok := c.logHash(pos, 0)
				require.False(t, ok, "position %d", pos)
			}
		})
	}
}

// TestContainsCache_LookupsDuringReorgs runs lookups for the blocks of every fork while the
// database is rewound and resealed as new forks: a lookup never confirms a block that is not the
// one it asked for.
func TestContainsCache_LookupsDuringReorgs(t *testing.T) {
	t.Parallel()
	db := tempDB(t)
	const last = 40
	base := forkBlockID(0, 0)
	require.NoError(t, db.SealBlock(forkBlockID(0, 1).Hash, base, 0))
	sealFork(t, db, 0, base, last, twoLogs)

	var stop atomic.Bool
	defer stop.Store(true)
	var forks atomic.Int32
	var confirmed atomic.Int64
	var readers errgroup.Group
	for r := int64(0); r < 6; r++ {
		readers.Go(func() error {
			rng := rand.New(rand.NewSource(r))
			for !stop.Load() {
				fork, n := byte(rng.Intn(int(forks.Load())+1)), uint64(1+rng.Intn(last))
				seal, err := db.Contains(forkQuery(fork, n, uint32(rng.Intn(2))))
				if err == nil && seal.Hash != forkBlockID(fork, n).Hash {
					return fmt.Errorf("block %d of fork %d: got block %s", n, fork, seal.Hash)
				}
				if errors.Is(err, interop.ErrDatabaseFailure) {
					return err
				}
				if err == nil {
					confirmed.Add(1)
				}
			}
			return nil
		})
	}
	rng := rand.New(rand.NewSource(1))
	for fork := byte(1); fork <= 25; fork++ {
		seal, err := db.FindSealedBlock(uint64(rng.Intn(last)))
		require.NoError(t, err)
		require.NoError(t, db.Rewind(seal.ID()))
		sealFork(t, db, fork, seal.ID(), last, twoLogs)
		forks.Store(int32(fork))
	}
	stop.Store(true)
	require.NoError(t, readers.Wait())
	require.NotZero(t, confirmed.Load(), "the readers confirmed no message")
}

// TestContainsCache_PreVirtualParentLayout checks the positions of cached blocks in a database
// whose first raft-wal entry is hidden.
func TestContainsCache_PreVirtualParentLayout(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	activation := forkBlockID(0, 100)
	seedPreVirtualParentDB(t, dir, activation, hash(0x63), 200)

	db, err := Open(dir, cacheTestChain, testLogger(t))
	require.NoError(t, err)
	defer func() { _ = db.Close() }()
	sealFork(t, db, 0, activation, 103, twoLogs)

	for n := uint64(99); n <= 104; n++ {
		requireAnswersFromWAL(t, db, forkQuery(0, n, 0))
		requireAnswersFromWAL(t, db, forkQuery(0, n, 1))
	}
	_, err = db.Contains(forkQuery(0, 99, 0))
	require.ErrorIs(t, err, interop.ErrSkipped)
	_, err = db.Contains(forkQuery(0, 102, 1))
	require.NoError(t, err)
}

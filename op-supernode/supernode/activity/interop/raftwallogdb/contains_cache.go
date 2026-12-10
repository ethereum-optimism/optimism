package raftwallogdb

import (
	"crypto/rand"
	"crypto/subtle"
	"encoding/binary"
	"errors"
	"os"
	"path/filepath"
	"sync"

	"github.com/ethereum/go-ethereum/common"

	"github.com/ethereum-optimism/optimism/op-service/log"
)

const (
	cacheBlocksFileName = "contains-cache.blocks"
	cacheHashesFileName = "contains-cache.hashes"

	// cachedBlockSize is the size of one record of contains-cache.blocks:
	//
	//	[ 0..32) block hash
	//	[32..40) timestamp  (uint64 BE)
	//	[40..48) offset of the block's first log hash in contains-cache.hashes (uint64 BE)
	//	[48..52) log count  (uint32 BE)
	//	[52..64) zero
	cachedBlockSize = 64
)

type cachedBlock struct {
	Hash      common.Hash
	Timestamp uint64
}

// containsCache lets Contains confirm a message without reading the source block's raft-wal
// entry, whose size grows with the block's log count. It holds, for each block that a lookup has
// found a message in, the block's hash, timestamp, log count and log hashes.
//
// The cache only ever confirms a message, and what it confirms is what the block's raft-wal entry
// held when the block was cached. That differs from a raft-wal read only if the entry can no
// longer be read. Contains takes every other answer, and the data of a block that is not
// cached, from the raft-wal entry. So a cache that is empty or turned off costs
// time and changes no answer, and no error of a cache file is an error of a lookup. A cache that
// turns off logs it, because lookups are then as slow as they were without it, and so does the
// first read of the files that fails. Open fails if it cannot create the files, so a database
// never starts without its cache.
//
// The cache is two files next to the raft-wal segments (raft-wal ignores files without its
// suffix):
//
//	contains-cache.blocks: one fixed-size record per block, at the block's position: its number
//	                       minus the first block's.
//	contains-cache.hashes: the log hashes of the cached blocks, back to back in the order the
//	                       blocks were cached.
//
// These rules keep the cache from confirming a message the database does not hold:
//
//   - No byte of the files is read unless the cached bit of its block is set. The bits are in
//     memory, and a bit is set only after this process wrote the block's record and hashes from
//     the block's raft-wal entry. Open starts with no bit set and empties the files.
//   - Rewind and Clear empty the cache, files and bits, before they remove a block. So between
//     two of them the block at a position does not change.
//   - The bytes in the files are masked: XORed with random bytes that are in memory only, and
//     drawn anew at Open and each time the cache is emptied. Nothing fsyncs the files, so the
//     kernel may lose a written page without reporting it. The page then reads as zeros, or as
//     what its disk blocks held earlier, which can be this cache's bytes from before a Rewind.
//     Bytes that were not written under the current mask unmask to noise, which confirms nothing.
//   - Under one mask each byte of the files is written at most once: a block is cached once, and
//     a failed write turns the cache off until the next Open. So a lost page cannot read as
//     another block's bytes under the current mask. A record and a hash never span two pages, so
//     a lost page does not leave part of one.
//
// Size: contains-cache.hashes holds 32 bytes per log of every cached block, so at most about the
// size of the raft-wal segments again.
type containsCache struct {
	log log.Logger
	mu  sync.RWMutex

	// nil once the cache is off
	blocksFile *os.File
	hashesFile *os.File

	cached    []uint64              // bit set: position → the block there is cached
	hashesEnd uint64                // where the next cached block's hashes go
	mask      [cachedBlockSize]byte // XORed into each record, and its first half into each hash

	readFailure sync.Once
}

// openContainsCache opens an empty cache in dir.
func openContainsCache(dir string, logger log.Logger) (*containsCache, error) {
	blocksFile, err := os.OpenFile(filepath.Join(dir, cacheBlocksFileName), os.O_RDWR|os.O_CREATE|os.O_TRUNC, 0o644)
	if err != nil {
		return nil, err
	}
	hashesFile, err := os.OpenFile(filepath.Join(dir, cacheHashesFileName), os.O_RDWR|os.O_CREATE|os.O_TRUNC, 0o644)
	if err != nil {
		_ = blocksFile.Close()
		return nil, err
	}
	c := &containsCache{log: logger, blocksFile: blocksFile, hashesFile: hashesFile}
	c.newMask()
	return c, nil
}

func (c *containsCache) newMask() {
	_, _ = rand.Read(c.mask[:]) // never fails
}

func (c *containsCache) logOff(err error) {
	c.log.Error("Contains cache is off until restart: every lookup reads a whole raft-wal entry", "err", err)
}

// logReadFailure logs the first read of a cached block that fails. Lookups into such a block
// read its raft-wal entry until the cache is next emptied.
func (c *containsCache) logReadFailure(err error) {
	c.readFailure.Do(func() {
		c.log.Error("Contains cache read failed: lookups into the block read its whole raft-wal entry", "err", err)
	})
}

func (c *containsCache) isCached(pos uint64) bool {
	word := pos / 64
	return word < uint64(len(c.cached)) && c.cached[word]&(1<<(pos%64)) != 0
}

// logHash returns the block at pos and the hash of its log i, if the block is cached and the
// cache holds that hash. It reports false in every other case, a failed read included.
func (c *containsCache) logHash(pos uint64, i uint32) (cachedBlock, common.Hash, bool) {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if !c.isCached(pos) {
		return cachedBlock{}, common.Hash{}, false
	}
	var buf [cachedBlockSize]byte
	if _, err := c.blocksFile.ReadAt(buf[:], int64(pos*cachedBlockSize)); err != nil {
		c.logReadFailure(err)
		return cachedBlock{}, common.Hash{}, false
	}
	subtle.XORBytes(buf[:], buf[:], c.mask[:])
	hashOffset := binary.BigEndian.Uint64(buf[40:48])
	logCount := binary.BigEndian.Uint32(buf[48:52])
	if i >= logCount {
		return cachedBlock{}, common.Hash{}, false
	}
	var h common.Hash
	if _, err := c.hashesFile.ReadAt(h[:], int64(hashOffset+uint64(i)*logHashSize)); err != nil {
		c.logReadFailure(err)
		return cachedBlock{}, common.Hash{}, false
	}
	subtle.XORBytes(h[:], h[:], c.mask[:logHashSize])
	return cachedBlock{Hash: common.BytesToHash(buf[0:32]), Timestamp: binary.BigEndian.Uint64(buf[32:40])}, h, true
}

// put caches the block at pos from its raft-wal entry.
func (c *containsCache) put(pos uint64, rec blockRecord) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.blocksFile == nil || c.isCached(pos) {
		return
	}
	var buf [cachedBlockSize]byte
	copy(buf[0:32], rec.Hash[:])
	binary.BigEndian.PutUint64(buf[32:40], rec.Timestamp)
	binary.BigEndian.PutUint64(buf[40:48], c.hashesEnd)
	binary.BigEndian.PutUint32(buf[48:52], rec.LogCount)
	subtle.XORBytes(buf[:], buf[:], c.mask[:])
	_, hashesErr := c.hashesFile.WriteAt(c.masked(rec.hashes), int64(c.hashesEnd))
	_, blockErr := c.blocksFile.WriteAt(buf[:], int64(pos*cachedBlockSize))
	if err := errors.Join(hashesErr, blockErr); err != nil {
		c.logOff(err)
		c.turnOff()
		return
	}

	word := pos / 64
	if word >= uint64(len(c.cached)) {
		c.cached = append(c.cached, make([]uint64, word+1-uint64(len(c.cached)))...)
	}
	c.cached[word] |= 1 << (pos % 64)
	c.hashesEnd += uint64(len(rec.hashes))
}

// masked returns a copy of hashes with the mask XORed into each hash.
func (c *containsCache) masked(hashes []byte) []byte {
	out := make([]byte, len(hashes))
	for n := copy(out, c.mask[:logHashSize]); n < len(out); n *= 2 {
		copy(out[n:], out[:n])
	}
	subtle.XORBytes(out, out, hashes)
	return out
}

// reset empties the cache.
func (c *containsCache) reset() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.cached = nil
	c.hashesEnd = 0
	c.newMask()
	if c.blocksFile == nil {
		return
	}
	// If the files keep their bytes, later writes would write some bytes a second time.
	if err := errors.Join(c.blocksFile.Truncate(0), c.hashesFile.Truncate(0)); err != nil {
		c.logOff(err)
		c.turnOff()
	}
}

// close turns the cache off, without a log. A second call does nothing.
func (c *containsCache) close() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.turnOff()
}

// turnOff stops the cache for the life of the DB and removes its files. A failure to close or
// remove a file is not an error: nothing reads the files again, and Open empties what is left.
func (c *containsCache) turnOff() {
	if c.blocksFile == nil {
		return
	}
	_, _ = c.blocksFile.Close(), c.hashesFile.Close()
	_, _ = os.Remove(c.blocksFile.Name()), os.Remove(c.hashesFile.Name())
	c.blocksFile, c.hashesFile, c.cached = nil, nil, nil
}

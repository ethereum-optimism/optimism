// Package raftwallogdb implements LogsDB on top of hashicorp/raft-wal.
//
// Each sealed block (block-record + all of its logs) is a single raft-wal
// entry. Entry index = block.Number + 1 (offset by 1 because raft-wal reserves
// index 0). StoreLog fsyncs the entry to disk before returning, so SealBlock
// is durable on return. AddLog buffers in memory and the entry is built on
// SealBlock — atomicity is therefore guaranteed by the single StoreLog call.
//
// Contains reads a block's raft-wal entry until a lookup has found a message
// in the block. After that it confirms the block's messages from a cache
// derived from the entry (see contains_cache.go), at a cost that does not
// depend on the block's log count.
package raftwallogdb

import (
	"encoding/binary"
	"fmt"
	"sync"

	"github.com/ethereum/go-ethereum/common"
	"github.com/hashicorp/raft"
	wal "github.com/hashicorp/raft-wal"

	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"

	"github.com/ethereum-optimism/optimism/op-core/interop"
	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
)

// Entry layout for a sealed block (raft-wal stores all of this in a single Log entry):
//
//	[ 0..80) blockRecord:
//	    [ 0..32) hash
//	    [32..64) parentHash
//	    [64..72) timestamp     (uint64 BE)
//	    [72..76) logCount      (uint32 BE)
//	    [76..80) execMsgCount  (uint32 BE)
//	[80                 ..  80 + 32*N    ) logHashes[N]
//	[80 + 32*N          ..  80 + 32*N + 88*M) execMsgs[M], each 88 bytes:
//	    [ 0.. 4) localLogIdx   (uint32 BE)  // which slot in *this* block carries the executing message
//	    [ 4..36) chainID       (32-byte big-endian)
//	    [36..44) blockNum      (uint64 BE)  // initiating message's block on source chain
//	    [44..48) initLogIdx    (uint32 BE)  // initiating message's log index on source chain
//	    [48..56) timestamp     (uint64 BE)
//	    [56..88) checksum
//
// N = logCount, M = execMsgCount. raft-wal reads an entry whole, so every
// read of a block costs in proportion to N and M.
const (
	blockRecordSize   = 80
	logHashSize       = 32
	execMsgRecordSize = 88
	hashesOffset      = blockRecordSize
)

type DB struct {
	mu            sync.RWMutex
	w             *wal.WAL
	containsCache *containsCache
	chainID       eth.ChainID

	pendingParent eth.BlockID
	pendingLogs   []pendingLog
	hasPending    bool

	latest     eth.BlockID
	latestTS   uint64
	hasBlocks  bool
	firstBlock uint64
}

type pendingLog struct {
	hash    common.Hash
	logIdx  uint32
	execMsg *messages.ExecutingMessage
}

type blockRecord struct {
	Hash         common.Hash
	ParentHash   common.Hash
	Timestamp    uint64
	LogCount     uint32
	ExecMsgCount uint32

	// hashes and execMsgs are sub-slices of the decoded entry buffer.
	// Nil on records built for encoding.
	hashes   []byte
	execMsgs []byte
}

func (r *blockRecord) encodeInto(buf []byte) {
	copy(buf[0:32], r.Hash[:])
	copy(buf[32:64], r.ParentHash[:])
	binary.BigEndian.PutUint64(buf[64:72], r.Timestamp)
	binary.BigEndian.PutUint32(buf[72:76], r.LogCount)
	binary.BigEndian.PutUint32(buf[76:80], r.ExecMsgCount)
}

// LogHash returns the log hash at slot i. Caller must ensure i < r.LogCount.
func (r *blockRecord) LogHash(i uint32) common.Hash {
	var h common.Hash
	off := int(i) * logHashSize
	copy(h[:], r.hashes[off:off+logHashSize])
	return h
}

// ExecMsg returns the i-th executing-message record as (localLogIdx, msg).
// Caller must ensure i < r.ExecMsgCount.
func (r *blockRecord) ExecMsg(i uint32) (uint32, *messages.ExecutingMessage) {
	off := int(i) * execMsgRecordSize
	return decodeExecMsg(r.execMsgs[off : off+execMsgRecordSize])
}

// decodeBlockRecord parses an entry and verifies its full length matches the
// header's declared counts.
func decodeBlockRecord(buf []byte) (blockRecord, error) {
	if len(buf) < blockRecordSize {
		return blockRecord{}, fmt.Errorf("%w: blockRecord: short buffer %d", interop.ErrDataCorruption, len(buf))
	}
	var r blockRecord
	copy(r.Hash[:], buf[0:32])
	copy(r.ParentHash[:], buf[32:64])
	r.Timestamp = binary.BigEndian.Uint64(buf[64:72])
	r.LogCount = binary.BigEndian.Uint32(buf[72:76])
	r.ExecMsgCount = binary.BigEndian.Uint32(buf[76:80])

	expected := blockRecordSize + int(r.LogCount)*logHashSize + int(r.ExecMsgCount)*execMsgRecordSize
	if len(buf) != expected {
		return blockRecord{}, fmt.Errorf("%w: entry length %d, expected %d", interop.ErrDataCorruption, len(buf), expected)
	}
	hashesEnd := hashesOffset + int(r.LogCount)*logHashSize
	r.hashes = buf[hashesOffset:hashesEnd]
	r.execMsgs = buf[hashesEnd:]
	return r, nil
}

// encodeExecMsgInto writes an 88-byte execMsg record (with embedded logIdx) to buf.
func encodeExecMsgInto(buf []byte, logIdx uint32, em *messages.ExecutingMessage) {
	binary.BigEndian.PutUint32(buf[0:4], logIdx)
	chainBytes := em.ChainID.Bytes32()
	copy(buf[4:36], chainBytes[:])
	binary.BigEndian.PutUint64(buf[36:44], em.BlockNum)
	binary.BigEndian.PutUint32(buf[44:48], em.LogIdx)
	binary.BigEndian.PutUint64(buf[48:56], em.Timestamp)
	copy(buf[56:88], em.Checksum[:])
}

// decodeExecMsg reads an 88-byte execMsg record and returns (logIdx, msg).
func decodeExecMsg(buf []byte) (uint32, *messages.ExecutingMessage) {
	logIdx := binary.BigEndian.Uint32(buf[0:4])
	var chainBytes [32]byte
	copy(chainBytes[:], buf[4:36])
	em := &messages.ExecutingMessage{
		ChainID:   eth.ChainIDFromBytes32(chainBytes),
		BlockNum:  binary.BigEndian.Uint64(buf[36:44]),
		LogIdx:    binary.BigEndian.Uint32(buf[44:48]),
		Timestamp: binary.BigEndian.Uint64(buf[48:56]),
	}
	copy(em.Checksum[:], buf[56:88])
	return logIdx, em
}

func indexFor(blockNum uint64) uint64 { return blockNum + 1 }
func blockNumFor(idx uint64) uint64   { return idx - 1 }

// Open opens or creates a raft-wal-backed LogsDB at dir. It logs with logger as given, so logger
// should identify the chain.
func Open(dir string, chainID eth.ChainID, logger log.Logger) (*DB, error) {
	w, err := wal.Open(dir)
	if err != nil {
		return nil, fmt.Errorf("failed to open raft-wal at %s: %w", dir, err)
	}
	cache, err := openContainsCache(dir, logger)
	if err != nil {
		_ = w.Close()
		return nil, fmt.Errorf("failed to open contains cache at %s: %w", dir, err)
	}
	d := &DB{w: w, containsCache: cache, chainID: chainID}
	if err := d.loadBounds(); err != nil {
		_ = d.Close()
		return nil, err
	}
	return d, nil
}

// loadBounds reads the database's first and latest block from raft-wal.
func (d *DB) loadBounds() error {
	first, err := d.w.FirstIndex()
	if err != nil {
		return fmt.Errorf("FirstIndex: %w", err)
	}
	last, err := d.w.LastIndex()
	if err != nil {
		return fmt.Errorf("LastIndex: %w", err)
	}
	if first == 0 || last == 0 {
		d.hasBlocks = false
		return nil
	}
	rec, err := d.readBlockAt(last)
	if err != nil {
		return fmt.Errorf("read latest: %w", err)
	}
	d.firstBlock = blockNumFor(first)
	d.latest = eth.BlockID{Hash: rec.Hash, Number: blockNumFor(last)}
	d.latestTS = rec.Timestamp
	d.hasBlocks = true
	// COMPATIBILITY: hide a pre-#20726 virtual-parent head entry, if any.
	// Safe to delete with compat_virtual_parent.go once no such databases
	// remain in operation.
	return d.hidePreVirtualParentLayout()
}

// readBlockAt fetches the block record at the given raft-wal index.
func (d *DB) readBlockAt(idx uint64) (blockRecord, error) {
	var entry raft.Log
	if err := d.w.GetLog(idx, &entry); err != nil {
		return blockRecord{}, fmt.Errorf("%w: GetLog(idx %d, block %d): %w",
			interop.ErrDatabaseFailure, idx, blockNumFor(idx), err)
	}
	rec, err := decodeBlockRecord(entry.Data)
	if err != nil {
		return blockRecord{}, fmt.Errorf("%w: decode block record at idx %d (block %d): %w",
			interop.ErrDatabaseFailure, idx, blockNumFor(idx), err)
	}
	return rec, nil
}

func (d *DB) LatestSealedBlock() (eth.BlockID, bool) {
	d.mu.RLock()
	defer d.mu.RUnlock()
	if !d.hasBlocks {
		return eth.BlockID{}, false
	}
	return d.latest, true
}

func (d *DB) FirstSealedBlock() (messages.BlockSeal, error) {
	d.mu.RLock()
	defer d.mu.RUnlock()
	if !d.hasBlocks {
		return messages.BlockSeal{}, interop.ErrFuture
	}
	rec, err := d.readBlockAt(indexFor(d.firstBlock))
	if err != nil {
		return messages.BlockSeal{}, err
	}
	return messages.BlockSeal{Hash: rec.Hash, Number: d.firstBlock, Timestamp: rec.Timestamp}, nil
}

func (d *DB) FindSealedBlock(number uint64) (messages.BlockSeal, error) {
	d.mu.RLock()
	defer d.mu.RUnlock()
	if !d.hasBlocks {
		return messages.BlockSeal{}, interop.ErrFuture
	}
	if number > d.latest.Number {
		return messages.BlockSeal{}, interop.ErrFuture
	}
	if number < d.firstBlock {
		return messages.BlockSeal{}, interop.ErrSkipped
	}
	rec, err := d.readBlockAt(indexFor(number))
	if err != nil {
		return messages.BlockSeal{}, err
	}
	return messages.BlockSeal{Hash: rec.Hash, Number: number, Timestamp: rec.Timestamp}, nil
}

func (d *DB) OpenBlock(blockNum uint64) (eth.BlockRef, uint32, map[uint32]*messages.ExecutingMessage, error) {
	d.mu.RLock()
	defer d.mu.RUnlock()
	if !d.hasBlocks {
		return eth.BlockRef{}, 0, nil, interop.ErrFuture
	}
	if blockNum > d.latest.Number {
		return eth.BlockRef{}, 0, nil, interop.ErrFuture
	}
	if blockNum < d.firstBlock {
		return eth.BlockRef{}, 0, nil, interop.ErrSkipped
	}
	rec, err := d.readBlockAt(indexFor(blockNum))
	if err != nil {
		return eth.BlockRef{}, 0, nil, err
	}
	ref := eth.BlockRef{
		Hash:       rec.Hash,
		Number:     blockNum,
		ParentHash: rec.ParentHash,
		Time:       rec.Timestamp,
	}
	execMsgs := make(map[uint32]*messages.ExecutingMessage, rec.ExecMsgCount)
	for i := uint32(0); i < rec.ExecMsgCount; i++ {
		idx, em := rec.ExecMsg(i)
		execMsgs[idx] = em
	}
	return ref, rec.LogCount, execMsgs, nil
}

func (d *DB) Contains(query messages.ContainsQuery) (messages.BlockSeal, error) {
	d.mu.RLock()
	defer d.mu.RUnlock()
	if err := d.checkContainsRange(query); err != nil {
		return messages.BlockSeal{}, err
	}

	// The cache can only confirm the message. d.firstBlock does not change while a block is
	// cached: once the database holds blocks only clearLocked changes it, after it has emptied
	// the cache.
	pos := query.BlockNum - d.firstBlock
	if block, logHash, ok := d.containsCache.logHash(pos, query.LogIdx); ok &&
		block.Timestamp == query.Timestamp && d.messageChecksum(query, logHash) == query.Checksum {
		return messages.BlockSeal{Hash: block.Hash, Number: query.BlockNum, Timestamp: block.Timestamp}, nil
	}

	seal, rec, err := d.containsFromWAL(query)
	if err != nil {
		return messages.BlockSeal{}, err
	}
	d.containsCache.put(pos, rec)
	return seal, nil
}

// checkContainsRange returns the error Contains gives for a query outside the database's blocks.
func (d *DB) checkContainsRange(query messages.ContainsQuery) error {
	if !d.hasBlocks {
		return interop.ErrFuture
	}
	if query.BlockNum > d.latest.Number {
		if d.latestTS > query.Timestamp {
			return interop.ErrConflict
		}
		return interop.ErrFuture
	}
	if query.BlockNum < d.firstBlock {
		return interop.ErrSkipped
	}
	return nil
}

// containsFromWAL answers a query for a block in the database's range from the block's raft-wal
// entry, and returns the entry.
func (d *DB) containsFromWAL(query messages.ContainsQuery) (messages.BlockSeal, blockRecord, error) {
	rec, err := d.readBlockAt(indexFor(query.BlockNum))
	if err != nil {
		return messages.BlockSeal{}, blockRecord{}, err
	}
	if query.LogIdx >= rec.LogCount {
		return messages.BlockSeal{}, blockRecord{}, interop.ErrConflict
	}
	if rec.Timestamp != query.Timestamp {
		return messages.BlockSeal{}, blockRecord{}, fmt.Errorf("timestamp mismatch: expected %d, got %d: %w", query.Timestamp, rec.Timestamp, interop.ErrConflict)
	}
	if d.messageChecksum(query, rec.LogHash(query.LogIdx)) != query.Checksum {
		return messages.BlockSeal{}, blockRecord{}, fmt.Errorf("checksum mismatch: %w", interop.ErrConflict)
	}
	return messages.BlockSeal{Hash: rec.Hash, Number: query.BlockNum, Timestamp: rec.Timestamp}, rec, nil
}

// messageChecksum returns the checksum of the message the query asks for, if its log has the
// given hash.
func (d *DB) messageChecksum(query messages.ContainsQuery, logHash common.Hash) messages.MessageChecksum {
	return messages.ChecksumArgs{
		BlockNumber: query.BlockNum,
		LogIndex:    query.LogIdx,
		Timestamp:   query.Timestamp,
		ChainID:     d.chainID,
		LogHash:     logHash,
	}.Checksum()
}

func (d *DB) AddLog(logHash common.Hash, parentBlock eth.BlockID, logIdx uint32, execMsg *messages.ExecutingMessage) error {
	d.mu.Lock()
	defer d.mu.Unlock()

	// Genesis cannot carry logs: the EVM never executes the genesis block, so a
	// log against the zero BlockID is invalid from any legitimate writer.
	if parentBlock == (eth.BlockID{}) {
		return fmt.Errorf("%w: genesis does not have logs", interop.ErrOutOfOrder)
	}

	if d.hasBlocks {
		if parentBlock != d.latest {
			return fmt.Errorf("%w: AddLog parent %s does not match latest sealed %s", interop.ErrOutOfOrder, parentBlock, d.latest)
		}
	}
	if d.hasPending {
		if parentBlock != d.pendingParent {
			return fmt.Errorf("%w: AddLog parent %s does not match pending parent %s", interop.ErrOutOfOrder, parentBlock, d.pendingParent)
		}
		if logIdx != uint32(len(d.pendingLogs)) {
			return fmt.Errorf("%w: AddLog index %d does not match expected %d", interop.ErrOutOfOrder, logIdx, len(d.pendingLogs))
		}
	} else {
		if logIdx != 0 {
			return fmt.Errorf("%w: first AddLog of a block must have index 0, got %d", interop.ErrOutOfOrder, logIdx)
		}
		d.pendingParent = parentBlock
		d.hasPending = true
	}
	d.pendingLogs = append(d.pendingLogs, pendingLog{hash: logHash, logIdx: logIdx, execMsg: execMsg})
	return nil
}

func (d *DB) SealBlock(parentHash common.Hash, block eth.BlockID, timestamp uint64) error {
	d.mu.Lock()
	defer d.mu.Unlock()

	if d.hasBlocks {
		if block.Number != d.latest.Number+1 {
			return fmt.Errorf("%w: SealBlock expected number %d, got %d", interop.ErrConflict, d.latest.Number+1, block.Number)
		}
		if parentHash != d.latest.Hash {
			return fmt.Errorf("%w: SealBlock parent %s does not match latest %s", interop.ErrConflict, parentHash, d.latest.Hash)
		}
		if timestamp < d.latestTS {
			return fmt.Errorf("%w: SealBlock timestamp %d before latest %d", interop.ErrConflict, timestamp, d.latestTS)
		}
	}
	if d.hasPending {
		expectedParent := eth.BlockID{Hash: parentHash, Number: block.Number - 1}
		if d.pendingParent != expectedParent {
			return fmt.Errorf("%w: SealBlock parent %s does not match pending logs' parent %s", interop.ErrConflict, expectedParent, d.pendingParent)
		}
	}

	// Build the entry: blockRecord || logHashes || execMsgs.
	logCount := uint32(len(d.pendingLogs))
	execCount := uint32(0)
	for _, p := range d.pendingLogs {
		if p.execMsg != nil {
			execCount++
		}
	}
	dataLen := blockRecordSize + int(logCount)*logHashSize + int(execCount)*execMsgRecordSize
	data := make([]byte, dataLen)

	rec := blockRecord{
		Hash:         block.Hash,
		ParentHash:   parentHash,
		Timestamp:    timestamp,
		LogCount:     logCount,
		ExecMsgCount: execCount,
	}
	rec.encodeInto(data[:blockRecordSize])

	hashesEnd := hashesOffset + int(logCount)*logHashSize
	execOff := hashesEnd
	for i, p := range d.pendingLogs {
		copy(data[hashesOffset+i*logHashSize:hashesOffset+(i+1)*logHashSize], p.hash[:])
		if p.execMsg != nil {
			encodeExecMsgInto(data[execOff:execOff+execMsgRecordSize], p.logIdx, p.execMsg)
			execOff += execMsgRecordSize
		}
	}

	entry := &raft.Log{
		Index: indexFor(block.Number),
		Data:  data,
	}
	if err := d.w.StoreLog(entry); err != nil {
		return fmt.Errorf("failed to commit block seal: %w", err)
	}

	if !d.hasBlocks {
		d.firstBlock = block.Number
	}
	d.latest = block
	d.latestTS = timestamp
	d.hasBlocks = true
	d.pendingLogs = d.pendingLogs[:0]
	d.hasPending = false
	d.pendingParent = eth.BlockID{}
	return nil
}

func (d *DB) Rewind(newHead eth.BlockID) error {
	d.mu.Lock()
	defer d.mu.Unlock()

	if !d.hasBlocks || newHead.Number < d.firstBlock {
		return d.clearLocked()
	}
	if newHead.Number > d.latest.Number {
		return fmt.Errorf("%w: cannot rewind to %s, latest is %s", interop.ErrFuture, newHead, d.latest)
	}

	rec, err := d.readBlockAt(indexFor(newHead.Number))
	if err != nil {
		return err
	}
	if rec.Hash != newHead.Hash {
		return fmt.Errorf("%w: rewind target %s does not match stored hash %s", interop.ErrConflict, newHead.Hash, rec.Hash)
	}

	if newHead.Number < d.latest.Number {
		// Before the entries go, so the cache never holds a block the WAL may have lost.
		d.containsCache.reset()
		if err := d.w.DeleteRange(indexFor(newHead.Number+1), indexFor(d.latest.Number)); err != nil {
			return fmt.Errorf("failed to truncate raft-wal: %w", err)
		}
	}

	d.latest = newHead
	d.latestTS = rec.Timestamp
	d.pendingLogs = d.pendingLogs[:0]
	d.hasPending = false
	d.pendingParent = eth.BlockID{}
	return nil
}

func (d *DB) Clear() error {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.clearLocked()
}

func (d *DB) clearLocked() error {
	d.containsCache.reset()
	if d.hasBlocks {
		if err := d.w.DeleteRange(indexFor(d.firstBlock), indexFor(d.latest.Number)); err != nil {
			return fmt.Errorf("failed to clear raft-wal: %w", err)
		}
	}
	d.hasBlocks = false
	d.latest = eth.BlockID{}
	d.latestTS = 0
	d.firstBlock = 0
	d.pendingLogs = d.pendingLogs[:0]
	d.hasPending = false
	d.pendingParent = eth.BlockID{}
	return nil
}

func (d *DB) Close() error {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.containsCache.close()
	return d.w.Close()
}

package derive

import (
	"bytes"
	"compress/zlib"
	"context"
	"io"
	"math/big"
	"testing"

	"github.com/ethereum-optimism/optimism/op-node/metrics"
	"github.com/ethereum-optimism/optimism/op-node/rollup"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/holiman/uint256"
	"github.com/stretchr/testify/require"
)

type stubRawChannelProvider struct {
	origin   eth.L1BlockRef
	channels [][]byte
	idx      int
}

func (p *stubRawChannelProvider) Origin() eth.L1BlockRef { return p.origin }
func (p *stubRawChannelProvider) Reset(_ context.Context, _ eth.L1BlockRef, _ eth.SystemConfig) error {
	return io.EOF
}
func (p *stubRawChannelProvider) FlushChannel() {}
func (p *stubRawChannelProvider) NextRawChannel(_ context.Context) ([]byte, error) {
	if p.idx >= len(p.channels) {
		return nil, io.EOF
	}
	ch := p.channels[p.idx]
	p.idx++
	return ch, nil
}

// TestChannelInReaderSpanBatchDeriveError covers a span batch that passes RawSpanBatch.decode but
// fails DeriveSpanBatch with a non-critical error. After Holocene, Fast Channel Invalidation drops
// the rest of the channel; before Holocene, only the malformed batch is dropped.
func TestChannelInReaderSpanBatchDeriveError(t *testing.T) {
	malformedSpan := &RawSpanBatch{
		spanBatchPrefix: spanBatchPrefix{
			relTimestamp:  0,
			l1OriginNum:   1,
			parentCheck:   [20]byte{0x11},
			l1OriginCheck: [20]byte{0x22},
		},
		spanBatchPayload: spanBatchPayload{
			blockCount:    1,
			originBits:    big.NewInt(0),
			blockTxCounts: []uint64{1},
			txs: &spanBatchTxs{
				totalBlockTxCount: 1,
				zeroToBits:        big.NewInt(1),
				yParityBits:       big.NewInt(0),
				txSigs: []spanBatchSignature{
					{v: big.NewInt(0), r: uint256.NewInt(1), s: uint256.NewInt(2)},
				},
				txNonces:      []uint64{0},
				txGases:       []uint64{21000},
				txDatas:       []hexutil.Bytes{{0x02, 0xc0}}, // passes ReadTxData, fails UnmarshalBinary in derive()
				txTypes:       []int{2},
				protectedBits: big.NewInt(0),
			},
		},
	}

	validSingular := &SingularBatch{
		ParentHash: common.Hash{0xaa},
		EpochNum:   rollup.Epoch(1),
		EpochHash:  common.Hash{0xbb},
		Timestamp:  1002,
	}

	compressBatches := func(t *testing.T, batches ...InnerBatchData) []byte {
		t.Helper()
		var buf bytes.Buffer
		zw := zlib.NewWriter(&buf)
		for _, b := range batches {
			var bBuf bytes.Buffer
			require.NoError(t, NewBatchData(b).EncodeRLP(&bBuf))
			_, err := zw.Write(bBuf.Bytes())
			require.NoError(t, err)
		}
		require.NoError(t, zw.Close())
		return buf.Bytes()
	}

	zero := uint64(0)
	cfg := &rollup.Config{
		BlockTime:    2,
		Genesis:      rollup.Genesis{L2Time: 1000},
		L2ChainID:    big.NewInt(10),
		DeltaTime:    &zero,
		FjordTime:    &zero,
		HoloceneTime: &zero,
	}
	preHoloceneCfg := &rollup.Config{
		BlockTime: 2,
		Genesis:   rollup.Genesis{L2Time: 1000},
		L2ChainID: big.NewInt(10),
		DeltaTime: &zero,
		FjordTime: &zero,
	}

	newReader := func(t *testing.T, cfg *rollup.Config, batches ...InnerBatchData) *ChannelInReader {
		prov := &stubRawChannelProvider{
			origin:   eth.L1BlockRef{Number: 1, Time: 1000},
			channels: [][]byte{compressBatches(t, batches...)},
		}
		return NewChannelInReader(cfg, testlog.Logger(t, log.LevelDebug), prov, metrics.NoopMetrics)
	}

	t.Run("holocene: malformed span batch drops remaining channel", func(t *testing.T) {
		reader := newReader(t, cfg, malformedSpan, validSingular)

		b1, err1 := reader.NextBatch(context.Background())
		require.Nil(t, b1)
		require.ErrorIs(t, err1, NotEnoughData)

		b2, err2 := reader.NextBatch(context.Background())
		require.Nil(t, b2)
		require.ErrorIs(t, err2, io.EOF, "trailing batch in the invalidated channel must not be read")
	})

	t.Run("pre-holocene: malformed span batch is dropped alone", func(t *testing.T) {
		reader := newReader(t, preHoloceneCfg, malformedSpan, validSingular)

		b1, err1 := reader.NextBatch(context.Background())
		require.Nil(t, b1)
		require.ErrorIs(t, err1, NotEnoughData)

		b2, err2 := reader.NextBatch(context.Background())
		require.NoError(t, err2)
		sb, ok := b2.AsSingularBatch()
		require.True(t, ok)
		require.Equal(t, uint64(1002), sb.Timestamp)
	})

	t.Run("holocene: valid span batch followed by singular batch reads both", func(t *testing.T) {
		validSpan := &RawSpanBatch{
			spanBatchPrefix: spanBatchPrefix{
				relTimestamp:  0,
				l1OriginNum:   1,
				parentCheck:   [20]byte{0x11},
				l1OriginCheck: [20]byte{0x22},
			},
			spanBatchPayload: spanBatchPayload{
				blockCount:    1,
				originBits:    big.NewInt(0),
				blockTxCounts: []uint64{0},
				txs: &spanBatchTxs{
					zeroToBits:    big.NewInt(0),
					yParityBits:   big.NewInt(0),
					protectedBits: big.NewInt(0),
				},
			},
		}
		reader := newReader(t, cfg, validSpan, validSingular)

		b1, err1 := reader.NextBatch(context.Background())
		require.NoError(t, err1)
		require.Equal(t, SpanBatchType, b1.GetBatchType())

		b2, err2 := reader.NextBatch(context.Background())
		require.NoError(t, err2)
		sb, ok := b2.AsSingularBatch()
		require.True(t, ok)
		require.Equal(t, uint64(1002), sb.Timestamp)
	})
}

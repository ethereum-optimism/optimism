package sources

import (
	"context"
	crand "crypto/rand"
	"errors"
	"math/big"
	"math/rand"
	"slices"
	"testing"

	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"

	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/rpc"
	"github.com/ethereum/go-ethereum/trie"

	"github.com/ethereum-optimism/optimism/op-node/rollup"
	"github.com/ethereum-optimism/optimism/op-service/bigs"
	"github.com/ethereum-optimism/optimism/op-service/client"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/sources/caching"
)

type mockRPC struct {
	mock.Mock
}

func (m *mockRPC) BatchCallContext(ctx context.Context, b []rpc.BatchElem) error {
	return m.MethodCalled("BatchCallContext", ctx, b).Get(0).([]error)[0]
}

func (m *mockRPC) CallContext(ctx context.Context, result any, method string, args ...any) error {
	return m.MethodCalled("CallContext", ctx, result, method, args).Get(0).([]error)[0]
}

func (m *mockRPC) Subscribe(ctx context.Context, namespace string, channel any, args ...any) (ethereum.Subscription, error) {
	called := m.MethodCalled("Subscribe", namespace, channel, args)
	return called.Get(0).(*rpc.ClientSubscription), called.Get(1).([]error)[0]
}

func (m *mockRPC) Close() {
	m.MethodCalled("Close")
}

var _ client.RPC = (*mockRPC)(nil)

var testEthClientConfig = &EthClientConfig{
	ReceiptsCacheSize:     10,
	TransactionsCacheSize: 10,
	HeadersCacheSize:      10,
	PayloadsCacheSize:     10,
	MaxRequestsPerBatch:   20,
	MaxConcurrentRequests: 10,
	TrustRPC:              false,
	MustBePostMerge:       false,
	RPCProviderKind:       RPCKindStandard,
}

func randHash() (out common.Hash) {
	_, _ = crand.Read(out[:])
	return out
}

func randHeader() (*types.Header, *RPCHeader) {
	hdr := &types.Header{
		ParentHash:  randHash(),
		UncleHash:   randHash(),
		Coinbase:    common.Address{},
		Root:        randHash(),
		TxHash:      randHash(),
		ReceiptHash: randHash(),
		Bloom:       types.Bloom{},
		Difficulty:  big.NewInt(42),
		Number:      big.NewInt(1234),
		GasLimit:    0,
		GasUsed:     0,
		Time:        123456,
		Extra:       make([]byte, 0),
		MixDigest:   randHash(),
		Nonce:       types.BlockNonce{},
		BaseFee:     big.NewInt(100),
	}
	rhdr := &RPCHeader{
		ParentHash:  hdr.ParentHash,
		UncleHash:   hdr.UncleHash,
		Coinbase:    hdr.Coinbase,
		Root:        hdr.Root,
		TxHash:      hdr.TxHash,
		ReceiptHash: hdr.ReceiptHash,
		Bloom:       eth.Bytes256(hdr.Bloom),
		Difficulty:  *(*hexutil.Big)(hdr.Difficulty),
		Number:      hexutil.Uint64(bigs.Uint64Strict(hdr.Number)),
		GasLimit:    hexutil.Uint64(hdr.GasLimit),
		GasUsed:     hexutil.Uint64(hdr.GasUsed),
		Time:        hexutil.Uint64(hdr.Time),
		Extra:       hdr.Extra,
		MixDigest:   hdr.MixDigest,
		Nonce:       hdr.Nonce,
		BaseFee:     (*hexutil.Big)(hdr.BaseFee),
		Hash:        hdr.Hash(),
	}
	return hdr, rhdr
}

func TestToCallArgIncludesFeeFields(t *testing.T) {
	to := common.Address{0x01}
	accessList := types.AccessList{
		{Address: common.Address{0x02}, StorageKeys: []common.Hash{{0x03}}},
	}
	msg := ethereum.CallMsg{
		From:       common.Address{0x04},
		To:         &to,
		Gas:        123_456,
		GasPrice:   big.NewInt(1),
		GasFeeCap:  big.NewInt(2),
		GasTipCap:  big.NewInt(3),
		Value:      big.NewInt(4),
		Data:       []byte{0x05, 0x06},
		AccessList: accessList,
	}

	arg, ok := ToCallArg(msg).(map[string]interface{})
	require.True(t, ok)
	require.Equal(t, msg.From, arg["from"])
	require.Equal(t, msg.To, arg["to"])
	require.Equal(t, hexutil.Uint64(msg.Gas), arg["gas"])
	require.Equal(t, (*hexutil.Big)(msg.GasPrice), arg["gasPrice"])
	require.Equal(t, (*hexutil.Big)(msg.GasFeeCap), arg["maxFeePerGas"])
	require.Equal(t, (*hexutil.Big)(msg.GasTipCap), arg["maxPriorityFeePerGas"])
	require.Equal(t, (*hexutil.Big)(msg.Value), arg["value"])
	require.Equal(t, hexutil.Bytes(msg.Data), arg["data"])
	require.Equal(t, accessList, arg["accessList"])
}

func TestEthClient_InfoByHash(t *testing.T) {
	m := new(mockRPC)
	_, rhdr := randHeader()
	expectedInfo, _ := rhdr.Info(true, false)
	ctx := context.Background()
	m.On("CallContext", ctx, new(*RPCHeader),
		"eth_getBlockByHash", []any{rhdr.Hash, false}).Run(func(args mock.Arguments) {
		*args[1].(**RPCHeader) = rhdr
	}).Return([]error{nil})
	s, err := NewEthClient(m, nil, nil, testEthClientConfig)
	require.NoError(t, err)
	info, err := s.InfoByHash(ctx, rhdr.Hash)
	require.NoError(t, err)
	require.Equal(t, info, expectedInfo)
	m.Mock.AssertExpectations(t)
	// Again, without expecting any calls from the mock, the cache will return the block
	info, err = s.InfoByHash(ctx, rhdr.Hash)
	require.NoError(t, err)
	require.Equal(t, info, expectedInfo)
	m.Mock.AssertExpectations(t)
}

func TestEthClient_InfoByNumber(t *testing.T) {
	m := new(mockRPC)
	_, rhdr := randHeader()
	expectedInfo, _ := rhdr.Info(true, false)
	n := rhdr.Number
	ctx := context.Background()
	m.On("CallContext", ctx, new(*RPCHeader),
		"eth_getBlockByNumber", []any{n.String(), false}).Run(func(args mock.Arguments) {
		*args[1].(**RPCHeader) = rhdr
	}).Return([]error{nil})
	s, err := NewL1Client(m, nil, nil, L1ClientDefaultConfig(&rollup.Config{SeqWindowSize: 10}, true, RPCKindStandard))
	require.NoError(t, err)
	info, err := s.InfoByNumber(ctx, uint64(n))
	require.NoError(t, err)
	require.Equal(t, info, expectedInfo)
	m.Mock.AssertExpectations(t)
}

func TestL1Client_L1BlockRefsByNumbers(t *testing.T) {
	ctx := context.Background()
	_, rhdr1 := randHeader()
	rhdr2 := *rhdr1
	rhdr2.Number = 1235
	hdr2, err := rhdr2.Header(true, false)
	require.NoError(t, err)
	rhdr2.Hash = hdr2.Hash()
	newClient := func(t *testing.T, trustRPC bool, batchErr error, fill func(b []rpc.BatchElem)) (*L1Client, *mockRPC) {
		m := new(mockRPC)
		m.On("BatchCallContext", ctx, mock.Anything).Run(func(args mock.Arguments) {
			fill(args[1].([]rpc.BatchElem))
		}).Return([]error{batchErr})
		s, err := NewL1Client(m, nil, nil, L1ClientDefaultConfig(&rollup.Config{SeqWindowSize: 10}, trustRPC, RPCKindStandard))
		require.NoError(t, err)
		return s, m
	}

	t.Run("fetches all numbers in one batch", func(t *testing.T) {
		s, m := newClient(t, false, nil, func(b []rpc.BatchElem) {
			require.Len(t, b, 2)
			for i, n := range []string{"0x4d2", "0x4d3"} {
				require.Equal(t, "eth_getBlockByNumber", b[i].Method)
				require.Equal(t, []any{n, false}, b[i].Args)
			}
			*b[0].Result.(**RPCHeader) = rhdr1
			*b[1].Result.(**RPCHeader) = &rhdr2
		})
		refs, err := s.L1BlockRefsByNumbers(ctx, []uint64{1234, 1235})
		require.NoError(t, err)
		var expected []eth.L1BlockRef
		for _, rhdr := range []*RPCHeader{rhdr1, &rhdr2} {
			header, err := rhdr.Header(true, false)
			require.NoError(t, err)
			expected = append(expected, eth.InfoToL1BlockRef(eth.HeaderBlockInfo(header)))
		}
		require.Equal(t, expected, refs)
		m.AssertNumberOfCalls(t, "BatchCallContext", 1)

		// The fetched refs are cached by hash.
		ref, err := s.L1BlockRefByHash(ctx, refs[0].Hash)
		require.NoError(t, err)
		require.Equal(t, refs[0], ref)
		m.AssertNumberOfCalls(t, "BatchCallContext", 1)
	})

	t.Run("no numbers makes no request", func(t *testing.T) {
		s, m := newClient(t, true, nil, func([]rpc.BatchElem) {})
		refs, err := s.L1BlockRefsByNumbers(ctx, nil)
		require.NoError(t, err)
		require.Empty(t, refs)
		m.AssertNotCalled(t, "BatchCallContext", mock.Anything, mock.Anything)
	})

	t.Run("one number makes a single call", func(t *testing.T) {
		m := new(mockRPC)
		m.On("CallContext", ctx, new(*RPCHeader),
			"eth_getBlockByNumber", []any{"0x4d2", false}).Run(func(args mock.Arguments) {
			*args[1].(**RPCHeader) = rhdr1
		}).Return([]error{nil})
		s, err := NewL1Client(m, nil, nil, L1ClientDefaultConfig(&rollup.Config{SeqWindowSize: 10}, false, RPCKindStandard))
		require.NoError(t, err)
		refs, err := s.L1BlockRefsByNumbers(ctx, []uint64{1234})
		require.NoError(t, err)
		require.Len(t, refs, 1)
		require.Equal(t, rhdr1.Hash, refs[0].Hash)
		m.AssertNotCalled(t, "BatchCallContext", mock.Anything, mock.Anything)
	})

	errElement := errors.New("element failed")
	errTransport := errors.New("transport failed")
	wrongHash := *rhdr1
	wrongHash.Hash = randHash()
	tests := []struct {
		name     string
		trustRPC bool
		batchErr error
		fill     func(b []rpc.BatchElem)
		nums     []uint64
		errIs    error
		errText  string
	}{
		{
			name:     "transport error",
			trustRPC: true,
			batchErr: errTransport,
			fill:     func([]rpc.BatchElem) {},
			nums:     []uint64{1234, 1235},
			errIs:    errTransport,
		},
		{
			name:     "element error",
			trustRPC: true,
			fill: func(b []rpc.BatchElem) {
				*b[0].Result.(**RPCHeader) = rhdr1
				b[1].Error = errElement
			},
			nums:  []uint64{1234, 1235},
			errIs: errElement,
		},
		{
			name:     "element not found error",
			trustRPC: true,
			fill: func(b []rpc.BatchElem) {
				*b[0].Result.(**RPCHeader) = rhdr1
				b[1].Error = errors.New("header not found")
			},
			nums:  []uint64{1234, 1235},
			errIs: ethereum.NotFound,
		},
		{
			name:     "missing block",
			trustRPC: true,
			fill: func(b []rpc.BatchElem) {
				*b[0].Result.(**RPCHeader) = rhdr1
			},
			nums:  []uint64{1234, 1235},
			errIs: ethereum.NotFound,
		},
		{
			name:     "wrong block number",
			trustRPC: true,
			fill: func(b []rpc.BatchElem) {
				*b[0].Result.(**RPCHeader) = &rhdr2
			},
			nums:    []uint64{1234, 1235},
			errText: "does not match requested ID",
		},
		{
			name:     "header hash does not match an untrusted RPC",
			trustRPC: false,
			fill: func(b []rpc.BatchElem) {
				*b[0].Result.(**RPCHeader) = &wrongHash
			},
			nums:    []uint64{1234, 1235},
			errText: "failed to verify block hash",
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			s, _ := newClient(t, tt.trustRPC, tt.batchErr, tt.fill)
			_, err := s.L1BlockRefsByNumbers(ctx, tt.nums)
			if tt.errIs != nil {
				require.ErrorIs(t, err, tt.errIs)
			} else {
				require.ErrorContains(t, err, tt.errText)
			}
		})
	}
}

func TestEthClient_WrongInfoByNumber(t *testing.T) {
	m := new(mockRPC)
	_, rhdr := randHeader()
	rhdr2 := *rhdr
	rhdr2.Number += 1
	n := rhdr.Number
	ctx := context.Background()
	m.On("CallContext", ctx, new(*RPCHeader),
		"eth_getBlockByNumber", []any{n.String(), false}).Run(func(args mock.Arguments) {
		*args[1].(**RPCHeader) = &rhdr2
	}).Return([]error{nil})
	s, err := NewL1Client(m, nil, nil, L1ClientDefaultConfig(&rollup.Config{SeqWindowSize: 10}, true, RPCKindStandard))
	require.NoError(t, err)
	_, err = s.InfoByNumber(ctx, uint64(n))
	require.Error(t, err, "cannot accept the wrong block")
	m.Mock.AssertExpectations(t)
}

func TestEthClient_WrongInfoByHash(t *testing.T) {
	m := new(mockRPC)
	_, rhdr := randHeader()
	rhdr2 := *rhdr
	rhdr2.Root[0] += 1
	rhdr2.Hash = rhdr2.computeBlockHash()
	k := rhdr.Hash
	ctx := context.Background()
	m.On("CallContext", ctx, new(*RPCHeader),
		"eth_getBlockByHash", []any{k, false}).Run(func(args mock.Arguments) {
		*args[1].(**RPCHeader) = &rhdr2
	}).Return([]error{nil})
	s, err := NewL1Client(m, nil, nil, L1ClientDefaultConfig(&rollup.Config{SeqWindowSize: 10}, true, RPCKindStandard))
	require.NoError(t, err)
	_, err = s.InfoByHash(ctx, k)
	require.Error(t, err, "cannot accept the wrong block")
	m.Mock.AssertExpectations(t)
}

func newEthClientWithCaches(metrics caching.Metrics, cacheSize int) *EthClient {
	return &EthClient{
		transactionsCache: caching.NewLRUCache[common.Hash, RawTransactions](metrics, "txs", cacheSize),
		headersCache:      caching.NewLRUCache[common.Hash, *types.Header](metrics, "headers", cacheSize),
		payloadsCache:     caching.NewLRUCache[common.Hash, *eth.ExecutionPayloadEnvelope](metrics, "payloads", cacheSize),
	}
}

// TestReceiptValidation tests that the receipt validation is performed by the underlying RPCReceiptsFetcher
func TestReceiptValidation(t *testing.T) {
	require := require.New(t)
	mrpc := new(mockRPC)
	rp := NewRPCReceiptsFetcher(mrpc, nil, RPCReceiptsConfig{})
	const numTxs = 1
	block, _ := randomRpcBlockAndReceipts(rand.New(rand.NewSource(420)), numTxs)
	//txHashes := receiptTxHashes(receipts)
	ctx := context.Background()

	mrpc.On("CallContext",
		ctx,
		mock.Anything,
		"eth_getTransactionReceipt",
		mock.Anything).
		Run(func(args mock.Arguments) {
		}).
		Return([]error{nil})

	// when the block is requested, the block is returned
	mrpc.On("CallContext",
		ctx,
		mock.Anything,
		"eth_getBlockByHash",
		mock.Anything).
		Run(func(args mock.Arguments) {
			*(args[1].(**RPCBlock)) = block
		}).
		Return([]error{nil})

	ethcl := newEthClientWithCaches(nil, numTxs)
	ethcl.client = mrpc
	ethcl.recProvider = rp
	ethcl.trustRPC = true

	_, _, err := ethcl.FetchReceipts(ctx, block.Hash)
	require.ErrorContains(err, "unexpected nil block number")
}

// testRPCBlock returns a verifiable RPC block with the given raw transactions.
func testRPCBlock(txs RawTransactions) *RPCBlock {
	block := &RPCBlock{
		RPCHeader: RPCHeader{
			UncleHash: types.EmptyUncleHash,
			Number:    123,
			Time:      1_700_000_000,
			BaseFee:   (*hexutil.Big)(big.NewInt(7)),
			TxHash:    types.DeriveSha(txs, trie.NewStackTrie(nil)),
		},
		Transactions: txs,
	}
	block.Hash = block.computeBlockHash()
	return block
}

// newEthClientServing returns an EthClient whose RPC serves block to exactly one method(arg) call.
func newEthClientServing(t *testing.T, block *RPCBlock, method string, arg any) *EthClient {
	m := new(mockRPC)
	m.On("CallContext", mock.Anything, new(*RPCBlock), method, []any{arg, true}).Run(func(args mock.Arguments) {
		*args[1].(**RPCBlock) = block
	}).Return([]error{nil}).Once()
	t.Cleanup(func() { m.AssertExpectations(t) })
	s, err := NewEthClient(m, nil, nil, DefaultEthClientConfig(10))
	require.NoError(t, err)
	return s
}

// TestEthClientInfoAndTxsRejectsOpTxs checks that a plain EthClient's whole-body accessors reject
// a block holding either OP Stack tx type with ErrOpTxInBody, while InfoAndUserTxsByHash serves it.
func TestEthClientInfoAndTxsRejectsOpTxs(t *testing.T) {
	ctx := t.Context()
	txs := l2BlockTxs(t)
	deposit, user, postExec := txs[0], txs[1:len(txs)-1], txs[len(txs)-1]
	lagoon := testRPCBlock(txs)

	for _, rc := range []struct {
		name  string
		block *RPCBlock
	}{
		{"lagoon block", lagoon},
		{"deposit only", testRPCBlock(append(RawTransactions{deposit}, user...))},
		{"post-exec only", testRPCBlock(append(slices.Clone(user), postExec))},
	} {
		block := rc.block
		t.Run(rc.name+"/InfoAndTxsByHash", func(t *testing.T) {
			s := newEthClientServing(t, block, "eth_getBlockByHash", block.Hash)
			_, _, err := s.InfoAndTxsByHash(ctx, block.Hash)
			require.ErrorIs(t, err, ErrOpTxInBody)
		})
		t.Run(rc.name+"/InfoAndTxsByNumber", func(t *testing.T) {
			s := newEthClientServing(t, block, "eth_getBlockByNumber", hexutil.EncodeUint64(uint64(block.Number)))
			_, _, err := s.InfoAndTxsByNumber(ctx, uint64(block.Number))
			require.ErrorIs(t, err, ErrOpTxInBody)
		})
	}

	t.Run("InfoAndUserTxsByHash", func(t *testing.T) {
		s := newEthClientServing(t, lagoon, "eth_getBlockByHash", lagoon.Hash)
		info, userTxs, err := s.InfoAndUserTxsByHash(ctx, lagoon.Hash)
		require.NoError(t, err)
		require.Equal(t, lagoon.Hash, info.Hash())
		require.Equal(t, user.Hashes(), mustRawTransactions(userTxs).Hashes())
	})

	t.Run("decodes a body without OP Stack txs", func(t *testing.T) {
		userOnly := testRPCBlock(user)
		s := newEthClientServing(t, userOnly, "eth_getBlockByHash", userOnly.Hash)
		_, decoded, err := s.InfoAndTxsByHash(ctx, userOnly.Hash)
		require.NoError(t, err)
		require.Equal(t, user.Hashes(), mustRawTransactions(decoded).Hashes())
	})
}

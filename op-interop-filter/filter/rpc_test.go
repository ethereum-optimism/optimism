package filter

import (
	"context"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/rpc"
	"github.com/stretchr/testify/require"

	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
	"github.com/ethereum-optimism/optimism/op-interop-filter/flags"
	"github.com/ethereum-optimism/optimism/op-interop-filter/metrics"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	safety "github.com/ethereum-optimism/optimism/op-service/eth/safety"
	"github.com/ethereum-optimism/optimism/op-service/log"
	oprpc "github.com/ethereum-optimism/optimism/op-service/rpc"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
)

func TestQueryFrontendGetBlockHashByNumberRPC(t *testing.T) {
	logger := testlog.Logger(t, log.LevelInfo)
	mock := newMockChainIngester()
	mock.AddBlock(eth.BlockID{Hash: common.HexToHash("0x01"), Number: 100})
	mock.AddBlock(eth.BlockID{Hash: common.HexToHash("0x02"), Number: 200})

	backend := NewBackend(context.Background(), BackendParams{
		Logger:         logger,
		Metrics:        metrics.NoopMetrics,
		Chains:         map[eth.ChainID]ChainIngester{eth.ChainIDFromUInt64(testChainA): mock},
		CrossValidator: &mockCrossValidator{},
	})

	server := oprpc.NewServer(
		"127.0.0.1",
		0,
		"test",
		oprpc.WithLogger(logger),
	)
	server.AddAPI(rpc.API{
		Namespace: "interop",
		Service:   &QueryFrontend{backend: backend},
	})

	require.NoError(t, server.Start())
	t.Cleanup(func() {
		_ = server.Stop()
	})

	client, err := rpc.Dial("http://" + server.Endpoint())
	require.NoError(t, err)
	t.Cleanup(client.Close)

	t.Run("latest selector", func(t *testing.T) {
		var result common.Hash
		err := client.Call(&result, "interop_getBlockHashByNumber", eth.ChainIDFromUInt64(testChainA), "latest")
		require.NoError(t, err)
		require.Equal(t, common.HexToHash("0x02"), result)
	})

	t.Run("numeric selector", func(t *testing.T) {
		var result common.Hash
		err := client.Call(&result, "interop_getBlockHashByNumber", eth.ChainIDFromUInt64(testChainA), rpc.BlockNumber(100))
		require.NoError(t, err)
		require.Equal(t, common.HexToHash("0x01"), result)
	})

	t.Run("missing block", func(t *testing.T) {
		var result common.Hash
		err := client.Call(&result, "interop_getBlockHashByNumber", eth.ChainIDFromUInt64(testChainA), rpc.BlockNumber(999))
		require.ErrorContains(t, err, "not found")
	})

	t.Run("unknown chain", func(t *testing.T) {
		var result common.Hash
		err := client.Call(&result, "interop_getBlockHashByNumber", eth.ChainIDFromUInt64(999), rpc.BlockNumber(100))
		require.ErrorContains(t, err, "unknown chain")
	})

	t.Run("unsupported tag", func(t *testing.T) {
		var result common.Hash
		err := client.Call(&result, "interop_getBlockHashByNumber", eth.ChainIDFromUInt64(testChainA), "safe")
		require.ErrorContains(t, err, "unsupported block tag")
	})
}

// op-reth gives up on a check after its client timeout and drops the connection. The RPC server
// must cancel the request context then, so the backend stops validating entries nobody will read.
func TestQueryFrontendCheckAccessListStopsWhenClientTimesOut(t *testing.T) {
	logger := testlog.Logger(t, log.LevelInfo)
	var validated atomic.Int64
	cv := &mockCrossValidator{onValidate: func() {
		validated.Add(1)
		time.Sleep(20 * time.Millisecond)
	}}
	backend := NewBackend(context.Background(), BackendParams{
		Logger:         logger,
		Metrics:        metrics.NoopMetrics,
		Chains:         map[eth.ChainID]ChainIngester{eth.ChainIDFromUInt64(testChainA): newMockChainIngester()},
		CrossValidator: cv,
	})
	server := oprpc.NewServer("127.0.0.1", 0, "test", oprpc.WithLogger(logger))
	server.AddAPI(rpc.API{Namespace: "interop", Service: &QueryFrontend{backend: backend}})
	require.NoError(t, server.Start())
	t.Cleanup(func() { _ = server.Stop() })
	client, err := rpc.Dial("http://" + server.Endpoint())
	require.NoError(t, err)
	t.Cleanup(client.Close)

	// 64 distinct entries at 20ms each would take 1.28s uncancelled.
	accesses := make([]messages.Access, flags.DefaultMaxAccessEntries)
	for i := range accesses {
		accesses[i] = validAccess(100, 10, uint32(i))
	}
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	err = client.CallContext(ctx, nil, "interop_checkAccessList",
		messages.EncodeAccessList(accesses), safety.LocalUnsafe, makeExecDescriptor(testChainA, 150, 0))
	require.ErrorIs(t, err, context.DeadlineExceeded)

	time.Sleep(300 * time.Millisecond)
	stoppedAt := validated.Load()
	time.Sleep(200 * time.Millisecond)
	require.Equal(t, stoppedAt, validated.Load(), "validation must stop once the client is gone")
	require.Less(t, stoppedAt, int64(len(accesses)/2))
}

package sysgo

import (
	"context"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/rpc"

	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-service/eth/safety"
	oprpc "github.com/ethereum-optimism/optimism/op-service/rpc"
)

type permissiveInteropQuery struct{}

// CheckAccessList accepts every access list.
func (*permissiveInteropQuery) CheckAccessList(context.Context, []common.Hash, safety.Level,
	messages.ExecutingDescriptor) error {
	return nil
}

type permissiveInteropAdmin struct{}

// GetFailsafeEnabled never reports failsafe.
func (*permissiveInteropAdmin) GetFailsafeEnabled(context.Context) (bool, error) {
	return false, nil
}

// startPermissiveInteropFilter starts an interop filter that accepts every interop tx, and returns
// its HTTP endpoint. Without a filter, op-reth rejects interop txs on a chain that schedules
// interop, and interop tests send them, invalid ones included, through nodes that don't run the
// real filter.
func startPermissiveInteropFilter(t devtest.T) string {
	server := oprpc.NewServer("127.0.0.1", 0, "permissive-interop-filter", oprpc.WithLogger(t.Logger()))
	server.AddAPI(rpc.API{Namespace: "interop", Service: &permissiveInteropQuery{}})
	server.AddAPI(rpc.API{Namespace: "admin", Service: &permissiveInteropAdmin{}})
	t.Require().NoError(server.Start())
	t.Cleanup(func() { _ = server.Stop() })
	return "http://" + server.Endpoint()
}

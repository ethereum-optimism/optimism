package sources

import (
	"context"
	"errors"
	"fmt"
	"math/big"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/event"
	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-service/client"
)

// newHeadsRPC serves a newHeads subscription that delivers one header, or fails with err. Like
// client.PollingClient, it only accepts a send-only channel.
type newHeadsRPC struct {
	client.RPC
	header *types.Header
	err    error
}

func (r newHeadsRPC) Subscribe(_ context.Context, _ string, channel any, _ ...any) (ethereum.Subscription, error) {
	ch, ok := channel.(chan<- *types.Header)
	if !ok {
		return nil, fmt.Errorf("unexpected channel type %T", channel)
	}
	return event.NewSubscription(func(quit <-chan struct{}) error {
		if r.err != nil {
			return r.err
		}
		select {
		case ch <- r.header:
		case <-quit:
			return nil
		}
		<-quit
		return nil
	}), nil
}

func TestEthClientSubscribeNewHead(t *testing.T) {
	subscribe := func(t *testing.T, rpc newHeadsRPC) (*types.Header, error) {
		s, err := NewEthClient(rpc, nil, nil, testEthClientConfig)
		require.NoError(t, err)
		heads := make(chan *types.Header, 1)
		sub, err := s.SubscribeNewHead(context.Background(), heads)
		require.NoError(t, err)
		defer sub.Unsubscribe()
		select {
		case head := <-heads:
			return head, nil
		case err := <-sub.Err():
			return nil, err
		case <-time.After(5 * time.Second):
			t.Fatal("no head or subscription error")
			return nil, nil
		}
	}

	t.Run("valid", func(t *testing.T) {
		header := &types.Header{Number: big.NewInt(7), Time: 42, BaseFee: big.NewInt(1)}
		head, err := subscribe(t, newHeadsRPC{header: header})
		require.NoError(t, err)
		require.Equal(t, header, head)
	})

	t.Run("subscription error", func(t *testing.T) {
		subErr := errors.New("connection lost")
		_, err := subscribe(t, newHeadsRPC{err: subErr})
		require.ErrorIs(t, err, subErr)
	})

	invalid := map[string]*types.Header{
		"nil header":       nil,
		"nil number":       {BaseFee: big.NewInt(1)},
		"number above u64": {Number: new(big.Int).Lsh(big.NewInt(1), 64), BaseFee: big.NewInt(1)},
		"no base fee":      {Number: big.NewInt(7)},
	}
	for name, header := range invalid {
		t.Run(name, func(t *testing.T) {
			_, err := subscribe(t, newHeadsRPC{header: header})
			require.ErrorContains(t, err, "invalid new head")
		})
	}
}

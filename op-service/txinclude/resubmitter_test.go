package txinclude_test

import (
	"context"
	"errors"
	"sync"
	"testing"
	"time"

	"github.com/ethereum-optimism/optimism/op-service/txinclude"
	"github.com/ethereum/go-ethereum/core"
	"github.com/ethereum/go-ethereum/core/txpool"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/stretchr/testify/require"
)

type mockSender struct {
	errs   []error
	calls  uint64
	txs    []*types.Transaction
	onSend func(uint64)
}

func (m *mockSender) SendTransaction(ctx context.Context, tx *types.Transaction) error {
	call := m.calls
	m.calls++
	m.txs = append(m.txs, tx)
	if m.onSend != nil {
		m.onSend(m.calls)
	}
	if call < uint64(len(m.errs)) {
		return m.errs[call]
	}
	return nil
}

func TestResubmitterSuccessfulTransaction(t *testing.T) {
	inner := &mockSender{}
	resubmitter := txinclude.NewResubmitter(inner, time.Millisecond)
	var wg sync.WaitGroup
	defer wg.Wait()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	wg.Add(1)
	go func() {
		defer wg.Done()
		tx := types.NewTx(&types.DynamicFeeTx{Nonce: 3})
		require.ErrorIs(t, resubmitter.SendTransaction(ctx, tx), context.Canceled)
		require.NotEmpty(t, inner.txs)
		require.Equal(t, inner.txs[0], tx)
	}()
}

func TestResubmitterRetriesNonceTooLowAfterPossiblySuccessfulSubmission(t *testing.T) {
	tests := []struct {
		name     string
		firstErr error
	}{
		{name: "submitted"},
		{name: "already known", firstErr: txpool.ErrAlreadyKnown},
		{name: "unknown error", firstErr: errors.New("ambiguous transport error")},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			inner := &mockSender{
				errs: []error{test.firstErr, core.ErrNonceTooLow, core.ErrNonceTooLow},
				onSend: func(call uint64) {
					if call == 3 {
						cancel()
					}
				},
			}
			resubmitter := txinclude.NewResubmitter(inner, time.Millisecond)

			err := resubmitter.SendTransaction(ctx, types.NewTx(&types.DynamicFeeTx{}))
			require.ErrorIs(t, err, context.Canceled)
			require.Equal(t, uint64(3), inner.calls)
		})
	}
}

func TestResubmitterFatalErrors(t *testing.T) {
	inner := &mockSender{
		// Just test a subset of them, including an initial ErrNonceTooLow.
		errs: []error{core.ErrNonceTooLow, txpool.ErrInvalidSender, txpool.ErrReplaceUnderpriced, txpool.ErrGasLimit},
	}
	resubmitter := txinclude.NewResubmitter(inner, time.Millisecond)
	for _, want := range inner.errs {
		require.Equal(t, want, resubmitter.SendTransaction(context.Background(), types.NewTx(&types.DynamicFeeTx{})))
	}
}

func TestResubmitterInteropRejections(t *testing.T) {
	for _, test := range []struct {
		err     error
		fatalAs error
	}{
		{err: errors.New("interop filter rejected access list: conflicting data exists in the database"), fatalAs: txinclude.ErrInteropAccessListRejected},
		{err: errors.New("interop filter rejected access list: no interop filter configured"), fatalAs: txinclude.ErrInteropAccessListRejected},
		{err: errors.New("cross chain tx is invalid before interop"), fatalAs: txinclude.ErrCrossChainTxPreInterop},
		{err: errors.New("interop quorum not reached: 0 definitive responses, 1 required")},
	} {
		ctx, cancel := context.WithCancel(context.Background())
		inner := &mockSender{errs: []error{test.err}, onSend: func(call uint64) {
			if call == 2 {
				cancel()
			}
		}}
		err := txinclude.NewResubmitter(inner, time.Millisecond).SendTransaction(ctx, types.NewTx(&types.DynamicFeeTx{}))
		if test.fatalAs != nil {
			require.ErrorIs(t, err, test.fatalAs)
			require.Equal(t, uint64(1), inner.calls)
		} else {
			require.ErrorIs(t, err, context.Canceled)
		}
		cancel()
	}
}

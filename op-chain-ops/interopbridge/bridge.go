// Package interopbridge implements the canonical cross-chain ETH bridge used by
// the interop test tools (check-lagoon and interop-smoke): it sends ETH through
// the SuperchainETHBridge predeploy, relays the resulting message itself, and
// verifies the recipient was credited. Both tools share this one implementation.
package interopbridge

import (
	"context"
	"crypto/ecdsa"
	"fmt"
	"math/big"
	"strings"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/lmittmann/w3"

	"github.com/ethereum-optimism/optimism/op-core/predeploys"
	optypes "github.com/ethereum-optimism/optimism/op-core/types"
	"github.com/ethereum-optimism/optimism/op-service/apis"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/retry"
	"github.com/ethereum-optimism/optimism/op-service/txintent"
	"github.com/ethereum-optimism/optimism/op-service/txplan"
)

// maxRelayRetries caps submission/inclusion retry attempts. The effective bound
// is the caller's context deadline; this is just large enough not to give up
// before that deadline ends the retries.
const maxRelayRetries = 1024

// headPollInterval is how often the destination head is re-read while waiting for it to reach
// the messages a tx executes.
const headPollInterval = time.Second

// sendETHFn is the SuperchainETHBridge.sendETH(to, chainId) entrypoint.
var sendETHFn = w3.MustNewFunc("sendETH(address,uint256)", "bytes32")

// SendETHTrigger initiates a cross-chain ETH transfer through the
// SuperchainETHBridge predeploy. The bridged amount is the tx value.
type SendETHTrigger struct {
	Recipient   common.Address
	Destination eth.ChainID
}

func (t *SendETHTrigger) To() (*common.Address, error) {
	addr := predeploys.SuperchainETHBridgeAddr
	return &addr, nil
}

func (t *SendETHTrigger) EncodeInput() ([]byte, error) {
	return sendETHFn.EncodeArgs(t.Recipient, t.Destination.ToBig())
}

func (t *SendETHTrigger) AccessList() (types.AccessList, error) {
	return nil, nil
}

// BridgePlan estimates gas and retries submission and inclusion to ride out
// cross-chain propagation; the overall wait is capped by the caller's context.
func BridgePlan(cl apis.EthClient, key *ecdsa.PrivateKey) txplan.Option {
	return txplan.Combine(
		txplan.WithChainID(cl),
		txplan.WithPrivateKey(key),
		txplan.WithPendingNonce(cl),
		txplan.WithAgainstLatestBlock(cl),
		txplan.WithEstimator(cl, true),
		txplan.WithRetrySubmission(cl, maxRelayRetries, retry.Exponential()),
		WithCanonicalInclusion(cl, maxRelayRetries, retry.Exponential()),
		txintent.WithInteropDependencyWait(awaitTime(cl)),
	)
}

// InclusionClient reads a tx's receipt and the block it names.
type InclusionClient interface {
	txplan.ReceiptGetter
	txplan.BlockGetter
}

// WithCanonicalInclusion replaces txplan.WithRetryInclusion and txplan.WithBlockInclusionInfo.
// A public RPC can return a receipt whose block hash is never found by hash, so the receipt is
// fetched again until its block is.
func WithCanonicalInclusion(cl InclusionClient, maxAttempts int, strategy retry.Strategy) txplan.Option {
	return func(tx *txplan.PlannedTx) {
		tx.Included.DependOn(&tx.Signed, &tx.Submitted)
		tx.Included.Fn(func(ctx context.Context) (*optypes.Receipt, error) {
			return canonicalReceipt(ctx, cl, maxAttempts, strategy, tx.Signed.Value().Hash())
		})
		tx.IncludedBlock.DependOn(&tx.Included)
		tx.IncludedBlock.Fn(func(ctx context.Context) (eth.BlockRef, error) {
			return retry.Do(ctx, maxAttempts, strategy, func() (eth.BlockRef, error) {
				return cl.BlockRefByHash(ctx, tx.Included.Value().BlockHash)
			})
		})
	}
}

func canonicalReceipt(ctx context.Context, cl InclusionClient, maxAttempts int, strategy retry.Strategy, txHash common.Hash) (*optypes.Receipt, error) {
	return retry.Do(ctx, maxAttempts, strategy, func() (*optypes.Receipt, error) {
		rec, err := cl.TransactionReceipt(ctx, txHash)
		if err != nil {
			return nil, err
		}
		if _, err := cl.BlockRefByHash(ctx, rec.BlockHash); err != nil {
			return nil, fmt.Errorf("block %s of receipt: %w", rec.BlockHash, err)
		}
		return rec, nil
	})
}

// awaitTime blocks until the chain's unsafe head reaches minTime. Head lookups fail transiently
// on a live chain, so a failure is only reported if the head never reaches minTime.
func awaitTime(cl apis.EthBlockRef) txintent.AwaitTimeFn {
	return func(ctx context.Context, minTime uint64) error {
		for {
			head, err := cl.BlockRefByLabel(ctx, eth.Unsafe)
			if err == nil && head.Time >= minTime {
				return nil
			}
			select {
			case <-ctx.Done():
				if err != nil {
					return fmt.Errorf("head lookup failed: %w: %w", err, ctx.Err())
				}
				return fmt.Errorf("head is %d at timestamp %d: %w", head.Number, head.Time, ctx.Err())
			case <-time.After(headPollInterval):
			}
		}
	}
}

// BridgeETH sends amount of ETH from key's account on src to recipient on dst via
// the SuperchainETHBridge predeploy, relays the message itself, and asserts the
// recipient's dst-chain balance grew by exactly amount in the relay's block. The wait
// is bounded by ctx.
func BridgeETH(ctx context.Context, logger log.Logger, src, dst apis.EthClient, dstChainID eth.ChainID, key *ecdsa.PrivateKey, amount eth.ETH, recipient common.Address) error {
	send := txintent.NewIntent[*SendETHTrigger, *txintent.InteropOutput](BridgePlan(src, key), txplan.WithValue(amount))
	send.Content.Set(&SendETHTrigger{Recipient: recipient, Destination: dstChainID})
	if _, err := send.PlannedTx.Success.Eval(ctx); err != nil {
		return fmt.Errorf("send ETH: %w", err)
	}
	sendReceipt := send.PlannedTx.Included.Value()
	sender := crypto.PubkeyToAddress(key.PublicKey)
	// The sender's balance is only logged, so a failed read must not stop the relay.
	senderBefore, senderAfter, err := balanceChangeInBlock(ctx, src, retry.Fixed(headPollInterval), sender, sendReceipt.BlockNumber)
	if err != nil {
		logger.Warn("sent ETH; could not read sender balance", "tx", sendReceipt.TxHash, "block", sendReceipt.BlockNumber, "err", err)
	} else {
		logger.Info("sent ETH", "tx", sendReceipt.TxHash, "block", sendReceipt.BlockNumber,
			"sender", sender, "srcBalanceBefore", inEther(senderBefore), "srcBalanceAfter", inEther(senderAfter))
	}

	relay := txintent.NewIntent[*txintent.RelayTrigger, *txintent.InteropOutput](BridgePlan(dst, key))
	relay.Content.DependOn(&send.Result)
	relay.Content.Fn(txintent.RelayIndexed(predeploys.L2toL2CrossDomainMessengerAddr, &send.Result, &send.PlannedTx.Included, 1))
	if _, err := relay.PlannedTx.Success.Eval(ctx); err != nil {
		return fmt.Errorf("relay ETH: %w", err)
	}
	receipt := relay.PlannedTx.Included.Value()
	logger.Info("relayed ETH", "tx", receipt.TxHash, "block", receipt.BlockNumber)

	before, after, err := balanceChangeInBlock(ctx, dst, retry.Fixed(headPollInterval), recipient, receipt.BlockNumber)
	if err != nil {
		return err
	}
	if credited := new(big.Int).Sub(after, before); credited.Cmp(amount.ToBig()) != 0 {
		return fmt.Errorf("recipient credited %s wei, want %s wei", credited, amount.ToBig())
	}
	logger.Info("bridged ETH", "amount", amount, "recipient", recipient,
		"dstBalanceBefore", inEther(before), "dstBalanceAfter", inEther(after))
	return nil
}

// balanceChangeInBlock returns account's balance before and after block. Both reads are pinned
// to a block number, not "latest": a load-balanced RPC can serve "latest" from a backend
// that has not yet seen block. A backend without block fails the read, so it is retried.
func balanceChangeInBlock(ctx context.Context, cl balanceReader, strategy retry.Strategy, account common.Address, block *big.Int) (before, after *big.Int, err error) {
	balanceAt := func(num *big.Int) (*big.Int, error) {
		bal, err := retry.Do(ctx, maxRelayRetries, strategy, func() (*big.Int, error) {
			return cl.BalanceAt(ctx, account, num)
		})
		if err != nil {
			return nil, fmt.Errorf("read balance of %s at block %d: %w", account, num, err)
		}
		return bal, nil
	}
	if before, err = balanceAt(new(big.Int).Sub(block, common.Big1)); err != nil {
		return nil, nil, err
	}
	if after, err = balanceAt(block); err != nil {
		return nil, nil, err
	}
	return before, after, nil
}

// FundedChain names a chain whose balance RequireFunded checks.
type FundedChain struct {
	Name    string
	ChainID eth.ChainID
	Client  balanceReader
}

// RequireFunded fails before any transaction is sent if account has no ETH on one of chains:
// the account pays gas on every chain, and a run would otherwise fail partway with an opaque
// gas-estimation error.
func RequireFunded(ctx context.Context, account common.Address, chains ...FundedChain) error {
	var unfunded []string
	for _, c := range chains {
		bal, err := c.Client.BalanceAt(ctx, account, nil)
		if err != nil {
			return fmt.Errorf("read balance of %s on chain %s (chain ID %s): %w", account, c.Name, c.ChainID, err)
		}
		if bal.Sign() == 0 {
			unfunded = append(unfunded, fmt.Sprintf("chain %s (chain ID %s) has 0 ETH", c.Name, c.ChainID))
		}
	}
	if len(unfunded) > 0 {
		return fmt.Errorf("account %s must be funded on both chains to start: %s", account, strings.Join(unfunded, ", "))
	}
	return nil
}

// inEther formats a wei balance in ether, for logs.
func inEther(wei *big.Int) string {
	return eth.WeiBig(wei).EtherString() + " ETH"
}

type balanceReader interface {
	BalanceAt(ctx context.Context, account common.Address, blockNumber *big.Int) (*big.Int, error)
}

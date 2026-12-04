package filter

import (
	"context"
	"fmt"
	"sync"
	"sync/atomic"
	"time"

	"github.com/ethereum-optimism/optimism/op-interop-filter/metrics"
	"github.com/ethereum-optimism/optimism/op-service/eth"

	"github.com/ethereum-optimism/optimism/op-core/interop"
	messages "github.com/ethereum-optimism/optimism/op-core/interop/messages"
	safety "github.com/ethereum-optimism/optimism/op-service/eth/safety"
	"github.com/ethereum-optimism/optimism/op-service/log"
)

// LockstepCrossValidator validates cross-chain executing messages and tracks
// the cross-validated timestamp.
//
// "Lockstep" refers to its synchronization model: all chains must reach the same
// timestamp before validation can advance. This is simpler but means a slow chain
// holds back validation for all chains.
//
// Simplifications in this implementation:
//   - No cycle detection: same-block executing messages are not supported
//   - Lockstep advancement: waits for ALL chains to reach timestamp T before
//     validating T, rather than validating each chain independently
//
// Future improvement: per-chain validation that tracks cross-validated timestamp
// independently for each chain, allowing faster chains to advance without waiting.
type LockstepCrossValidator struct {
	log     log.Logger
	metrics metrics.Metricer

	messageExpiryWindow uint64
	startTimestamp      uint64 // Initial timestamp to start validation from
	validationInterval  time.Duration

	// Chain ingesters keyed by chain ID (read-only after construction)
	chains map[eth.ChainID]ChainIngester

	// Single global cross-validated timestamp
	crossValidatedTs atomic.Uint64
	crossValidatedOK atomic.Bool

	// advanceMu serializes validation passes with resets, so a pass that read
	// pre-rewind ingester state cannot store its watermark after a reset.
	advanceMu sync.Mutex

	// Error state for validation failures
	errMu sync.RWMutex
	err   *ValidatorError

	// onFailsafeChange, if set, is invoked after the error state changes so the
	// backend can refresh the failsafe metric. Set once before Start.
	onFailsafeChange func()

	ctx    context.Context
	cancel context.CancelFunc
	wg     sync.WaitGroup
}

// NewLockstepCrossValidator creates a new LockstepCrossValidator.
// The startTimestamp is used to initialize the cross-validated timestamp on first run.
func NewLockstepCrossValidator(
	parentCtx context.Context,
	logger log.Logger,
	m metrics.Metricer,
	messageExpiryWindow uint64,
	startTimestamp uint64,
	validationInterval time.Duration,
	chains map[eth.ChainID]ChainIngester,
) *LockstepCrossValidator {
	ctx, cancel := context.WithCancel(parentCtx)

	return &LockstepCrossValidator{
		log:                 logger.New("component", "cross-validator"),
		metrics:             m,
		messageExpiryWindow: messageExpiryWindow,
		startTimestamp:      startTimestamp,
		validationInterval:  validationInterval,
		chains:              chains,
		ctx:                 ctx,
		cancel:              cancel,
	}
}

// Start starts the validation loop
func (v *LockstepCrossValidator) Start() error {
	v.log.Info("Starting cross-validator", "chains", len(v.chains))

	v.wg.Add(1)
	go v.runValidationLoop()

	return nil
}

// Stop stops the validation loop
func (v *LockstepCrossValidator) Stop() error {
	v.log.Info("Stopping cross-validator")
	v.cancel()
	v.wg.Wait()
	return nil
}

// Error returns the current validation error state, if any.
func (v *LockstepCrossValidator) Error() *ValidatorError {
	v.errMu.RLock()
	defer v.errMu.RUnlock()
	return v.err
}

// setError sets the validation error state. There is intentionally no clear
// path today: the cross-validator does not self-recover, so its error — and the
// failsafe_reason_active{reason="cross_validation"} gauge — clears only on
// process restart. If a recovery path is ever added, it MUST also fire
// onFailsafeChange so the failsafe metrics drop back accordingly.
func (v *LockstepCrossValidator) setError(msg string) {
	v.errMu.Lock()
	v.err = &ValidatorError{
		Message: msg,
	}
	v.errMu.Unlock()

	// Invoke after releasing errMu: the callback recomputes the backend's
	// combined failsafe state, which reads Error() and would re-acquire errMu.
	if v.onFailsafeChange != nil {
		v.onFailsafeChange()
	}
}

// SetOnFailsafeChange registers a callback invoked after the error state
// changes. Used by the backend to keep the failsafe metric in sync.
func (v *LockstepCrossValidator) SetOnFailsafeChange(fn func()) {
	v.onFailsafeChange = fn
}

// CrossValidatedTimestamp returns the global cross-validated timestamp.
func (v *LockstepCrossValidator) CrossValidatedTimestamp() (uint64, bool) {
	if !v.crossValidatedOK.Load() {
		return 0, false
	}
	return v.crossValidatedTs.Load(), true
}

// ResetCrossValidatedTimestamp rewinds validation progress after a logs DB rewind.
// It waits for any in-flight validation pass, which may have read pre-rewind state.
func (v *LockstepCrossValidator) ResetCrossValidatedTimestamp(timestamp uint64) {
	v.advanceMu.Lock()
	defer v.advanceMu.Unlock()

	if v.crossValidatedOK.Load() && v.crossValidatedTs.Load() <= timestamp {
		return
	}
	v.storeCrossValidatedTimestamp(timestamp)
	v.crossValidatedOK.Store(true)
	v.log.Info("Reset cross-validated timestamp", "timestamp", timestamp)
}

// validateInitBeforeInclusion enforces Rule 1: the initiating message must be strictly
// before the inclusion timestamp. It needs no ingested data, so callers can run it before
// any availability gate to keep the verdict definitive.
func validateInitBeforeInclusion(initTimestamp, inclusionTimestamp uint64) error {
	if initTimestamp >= inclusionTimestamp {
		return fmt.Errorf("initiating message timestamp %d not before inclusion timestamp %d: %w",
			initTimestamp, inclusionTimestamp, interop.ErrConflict)
	}
	return nil
}

// validateMessageTiming validates temporal constraints for cross-chain messages.
func validateMessageTiming(
	ingester ChainIngester,
	chainID eth.ChainID,
	initTimestamp, inclusionTimestamp, messageExpiryWindow, timeout, execTimestamp uint64,
) error {
	if !ingester.IsValidInitiatingTimestamp(initTimestamp) {
		return fmt.Errorf("initiating message on chain %s at timestamp %d is not after the Lagoon activation block: %w",
			chainID, initTimestamp, interop.ErrConflict)
	}
	if err := validateInitBeforeInclusion(initTimestamp, inclusionTimestamp); err != nil {
		return err
	}

	// Rule 2: message must not be expired at inclusion
	if inclusionTimestamp-initTimestamp > messageExpiryWindow {
		return fmt.Errorf("initiating message expired: inclusion %d - init %d > expiry window %d: %w",
			inclusionTimestamp, initTimestamp, messageExpiryWindow, interop.ErrConflict)
	}

	// Rule 3: if timeout set, message must not expire before timeout deadline
	if timeout > 0 {
		if execTimestamp < initTimestamp {
			return fmt.Errorf("exec timestamp %d before initiating message timestamp %d: %w",
				execTimestamp, initTimestamp, interop.ErrConflict)
		}
		// The timeout must fit in the lifetime the message has left at execution.
		execAge := execTimestamp - initTimestamp
		if execAge > messageExpiryWindow || timeout > messageExpiryWindow-execAge {
			return fmt.Errorf("initiating message will expire before timeout: "+
				"exec %d - init %d + timeout %d > expiry window %d: %w",
				execTimestamp, initTimestamp, timeout, messageExpiryWindow, interop.ErrConflict)
		}
	}

	return nil
}

// ValidateAccessEntry validates a single access list entry against all message validity rules.
func (v *LockstepCrossValidator) ValidateAccessEntry(
	access messages.Access,
	minSafety safety.Level,
	execDescriptor messages.ExecutingDescriptor,
) error {
	// Rule 1 does not depend on how far the filter has ingested, so it runs before the
	// availability gates below. A message whose initiating timestamp is at or after the
	// executing timestamp is invalid no matter what, and must stay a definitive ErrConflict
	// instead of the ErrOutOfScope those gates return.
	if err := validateInitBeforeInclusion(access.Timestamp, execDescriptor.Timestamp); err != nil {
		return err
	}

	// Check that we have ingested data for the requested timestamp
	minIngestedTs, ok := v.getMinIngestedTimestamp()
	if !ok || access.Timestamp > minIngestedTs {
		return fmt.Errorf("timestamp %d not yet ingested (min ingested: %d): %w",
			access.Timestamp, minIngestedTs, interop.ErrOutOfScope)
	}

	// Check cross-unsafe timestamp
	if minSafety == safety.CrossUnsafe {
		crossValidatedTs, ok := v.CrossValidatedTimestamp()
		if !ok {
			return fmt.Errorf("cross-validated timestamp not available: %w", interop.ErrOutOfScope)
		}
		if access.Timestamp > crossValidatedTs {
			return fmt.Errorf("message at timestamp %d not yet cross-unsafe validated "+
				"(current cross-validated timestamp: %d): %w",
				access.Timestamp, crossValidatedTs, interop.ErrOutOfScope)
		}
	}

	ingester, ok := v.chains[access.ChainID]
	if !ok {
		return fmt.Errorf("source chain %s: %w", access.ChainID, interop.ErrUnknownChain)
	}

	// Validate timing constraints (including timeout if set)
	if err := validateMessageTiming(
		ingester,
		access.ChainID,
		access.Timestamp,
		execDescriptor.Timestamp,
		v.messageExpiryWindow,
		execDescriptor.Timeout,
		execDescriptor.Timestamp,
	); err != nil {
		return err
	}

	query := messages.ContainsQuery{
		Timestamp: access.Timestamp,
		BlockNum:  access.BlockNumber,
		LogIdx:    access.LogIndex,
		Checksum:  access.Checksum,
	}
	_, err := ingester.Contains(query)
	return err
}

func (v *LockstepCrossValidator) validateExecutingMessage(
	execMsg *messages.ExecutingMessage,
	inclusionTimestamp uint64,
) error {
	ingester, ok := v.chains[execMsg.ChainID]
	if !ok {
		return fmt.Errorf("source chain %s: %w", execMsg.ChainID, interop.ErrUnknownChain)
	}

	// Validate timing constraints (no timeout for background validation)
	if err := validateMessageTiming(
		ingester,
		execMsg.ChainID,
		execMsg.Timestamp,
		inclusionTimestamp,
		v.messageExpiryWindow,
		0, 0, // no timeout
	); err != nil {
		return err
	}

	query := messages.ContainsQuery{
		Timestamp: execMsg.Timestamp,
		BlockNum:  execMsg.BlockNum,
		LogIdx:    execMsg.LogIdx,
		Checksum:  execMsg.Checksum,
	}
	_, err := ingester.Contains(query)
	return err
}

func (v *LockstepCrossValidator) runValidationLoop() {
	defer v.wg.Done()

	ticker := time.NewTicker(v.validationInterval)
	defer ticker.Stop()

	for {
		select {
		case <-v.ctx.Done():
			return
		case <-ticker.C:
			v.advanceValidation()
		}
	}
}

// advanceValidation tries to advance the cross-validated timestamp one step at a time.
func (v *LockstepCrossValidator) advanceValidation() {
	v.advanceMu.Lock()
	defer v.advanceMu.Unlock()

	// Stop if we've already hit a validation error
	if v.Error() != nil {
		return
	}

	// All chains must be ready and error-free
	for _, ingester := range v.chains {
		if ingester.Error() != nil {
			return
		}
		if !ingester.Ready() {
			return
		}
	}

	minIngestedTs, ok := v.getMinIngestedTimestamp()
	if !ok {
		return
	}

	// Lazy initialization: start from the configured start timestamp
	if !v.crossValidatedOK.Load() {
		v.storeCrossValidatedTimestamp(v.startTimestamp)
		v.crossValidatedOK.Store(true)
		v.log.Info("Cross-validator initialized", "startTimestamp", v.startTimestamp)
		return
	}

	currentTs := v.crossValidatedTs.Load()

	// Try to advance one timestamp at a time until we catch up or hit an error
	for {
		nextTs := currentTs + 1

		// Don't go past what all chains have ingested
		if nextTs > minIngestedTs {
			return
		}

		// Stop if an ingester hit an error (e.g. a reorg) mid-pass, so recovery
		// waiting on advanceMu is not held up by work on a DB it will rewind.
		for _, ingester := range v.chains {
			if ingester.Error() != nil {
				return
			}
		}

		// Validate all messages at this timestamp across all chains
		if err := v.validateTimestamp(nextTs); err != nil {
			v.log.Error("Cross-validation failed", "timestamp", nextTs, "err", err)
			v.setError(err.Error())
			return
		}

		// Advance
		v.storeCrossValidatedTimestamp(nextTs)
		currentTs = nextTs

		v.log.Debug("Advanced cross-validated timestamp", "timestamp", nextTs)
	}
}

// storeCrossValidatedTimestamp sets the cross-validated timestamp and reports it,
// so a filter whose validation stalls shows it in its own metrics.
func (v *LockstepCrossValidator) storeCrossValidatedTimestamp(timestamp uint64) {
	v.crossValidatedTs.Store(timestamp)
	v.metrics.RecordCrossUnsafeValidatedTimestamp(timestamp)
}

// validateTimestamp validates all executing messages with the given inclusion timestamp
// across all chains.
func (v *LockstepCrossValidator) validateTimestamp(timestamp uint64) error {
	for chainID, ingester := range v.chains {
		msgs, err := ingester.GetExecMsgsAtTimestamp(timestamp)
		if err != nil {
			return fmt.Errorf("failed to get messages at timestamp %d from chain %s: %w",
				timestamp, chainID, err)
		}

		for _, msg := range msgs {
			if err := v.validateExecutingMessage(msg.ExecutingMessage, msg.InclusionTimestamp); err != nil {
				return fmt.Errorf("validation failed on chain %s at timestamp %d, log %d: %w",
					chainID, timestamp, msg.LogIdx, err)
			}
		}
	}

	return nil
}

func (v *LockstepCrossValidator) getMinIngestedTimestamp() (uint64, bool) {
	if len(v.chains) == 0 {
		return 0, false
	}

	var minTs uint64
	first := true
	for _, ingester := range v.chains {
		if !ingester.Ready() {
			return 0, false
		}
		ts, ok := ingester.LatestTimestamp()
		if !ok {
			return 0, false
		}
		if first || ts < minTs {
			minTs = ts
			first = false
		}
	}
	return minTs, true
}

// Ensure LockstepCrossValidator implements CrossValidator
var _ CrossValidator = (*LockstepCrossValidator)(nil)

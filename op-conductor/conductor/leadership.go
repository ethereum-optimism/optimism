package conductor

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/ethereum-optimism/optimism/op-conductor/consensus"
)

// LeadershipState is the local state of a conductor evaluating a handoff.
type LeadershipState struct {
	Self        string
	Healthy     bool
	Active      bool
	LeaderEpoch uint64
	ViaTransfer bool
}

// LeadershipPolicy can request a handoff before the leader acts on sequencer state.
// An empty target list or a selection error lets the normal control loop proceed.
// Raft fallback applies after trying a non-empty target list. If selection or
// transfer fails, the policy is evaluated again after the control loop backoff.
// HandoffTargets must respect the deadline and cancellation of ctx.
type LeadershipPolicy interface {
	HandoffTargets(ctx context.Context, state LeadershipState, membership *consensus.ClusterMembership) (TransferTargets, error)

	// ReevaluateInterval is the interval between checks while leading. Zero
	// disables periodic checks.
	ReevaluateInterval() time.Duration
}

func (oc *OpConductor) leadershipStatus() consensus.LeadershipStatus {
	// Keep the Consensus interface compatible with existing implementations.
	if source, ok := oc.cons.(interface {
		LeadershipStatus() consensus.LeadershipStatus
	}); ok {
		return source.LeadershipStatus()
	}
	return consensus.LeadershipStatus{Leader: oc.leader.Load(), Epoch: oc.leaderEpoch}
}

// applyLeadershipPolicy reports whether it took over sequencing decisions for this action.
func (oc *OpConductor) applyLeadershipPolicy(status *state) (bool, error) {
	leadership := oc.leadershipStatus()
	if !leadership.Leader {
		return true, nil
	}
	targets, err := oc.selectHandoffTargets(LeadershipState{
		Self:        oc.cons.ServerID(),
		Healthy:     status.healthy,
		Active:      status.active,
		LeaderEpoch: leadership.Epoch,
		ViaTransfer: leadership.ViaTransfer,
	})
	if oc.shutdownCtx.Err() != nil || oc.leadershipStatus() != leadership {
		return true, nil
	}
	if err != nil || len(targets.Targets) == 0 {
		return false, err
	}
	var stopErr error
	// Healthy leaders keep sequencing until they lose leadership, as with a
	// manual transfer. Failed handbacks leave the sequencer running.
	if status.active && !status.healthy {
		stopErr = oc.stopSequencer()
		if oc.leadershipStatus() != leadership {
			return true, stopErr
		}
	}
	// Raft fences new payload commits after handoff. Returning a stop error
	// schedules another stop attempt when this conductor is a follower.
	err = oc.executeTransferTargets(targets, false)
	oc.metrics.RecordLeaderTransfer(err == nil)
	if err == nil {
		oc.leader.Store(false)
	}
	return true, errors.Join(stopErr, err)
}

func (oc *OpConductor) selectHandoffTargets(state LeadershipState) (TransferTargets, error) {
	membership, err := oc.cons.ClusterMembership()
	if err != nil {
		return TransferTargets{}, fmt.Errorf("failed to get cluster membership: %w", err)
	}
	ctx, cancel := context.WithTimeout(oc.shutdownCtx, transferTargetSelectionTimeout)
	defer cancel()
	targets, err := oc.leadershipPolicy.HandoffTargets(ctx, state, membership)
	if err != nil {
		return TransferTargets{}, fmt.Errorf("failed to evaluate leadership policy: %w", err)
	}
	if err := ctx.Err(); err != nil {
		return TransferTargets{}, fmt.Errorf("leadership policy evaluation canceled: %w", err)
	}
	return targets, nil
}

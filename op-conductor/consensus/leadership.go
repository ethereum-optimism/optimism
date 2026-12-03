package consensus

import (
	"context"
	"sync/atomic"
	"time"

	"github.com/hashicorp/raft"

	"github.com/ethereum-optimism/optimism/op-service/log"
)

// LeadershipStatus describes the local Raft leadership and its most recent gain.
type LeadershipStatus struct {
	Leader      bool
	Epoch       uint64
	ViaTransfer bool
	// RaftTerm is the term at the most recent leadership gain, or zero if unavailable.
	RaftTerm uint64
}

type raftLeadership struct {
	status  atomic.Pointer[LeadershipStatus]
	updates chan bool
	cancel  context.CancelFunc
	done    chan struct{}
}

func observeRaftLeadership(r *raft.Raft, logger log.Logger, notifications <-chan bool, heartbeatTimeout time.Duration) *raftLeadership {
	ctx, cancel := context.WithCancel(context.Background())
	leadership := &raftLeadership{
		updates: make(chan bool, 1),
		cancel:  cancel,
		done:    make(chan struct{}),
	}
	go func() {
		defer close(leadership.done)
		var status LeadershipStatus
		for {
			select {
			case <-ctx.Done():
				return
			case leader := <-notifications:
				status.Leader = leader
				if leader {
					status.RaftTerm = r.CurrentTerm()
					now := time.Now()
					lastContact := r.LastContact()
					gap := now.Sub(lastContact)
					status.Epoch++
					// A timeout-driven campaign waits at least one heartbeat timeout.
					// Slow transfers can also exceed that timeout.
					status.ViaTransfer = !lastContact.IsZero() && gap < heartbeatTimeout
					logger.Info("Raft leadership gained", "epoch", status.Epoch, "term", status.RaftTerm,
						"last_contact_gap", gap, "via_transfer", status.ViaTransfer)
				}

				snapshot := status
				leadership.status.Store(&snapshot)
				// Preserve the latest update even when the conductor is busy.
				select {
				case <-leadership.updates:
				default:
				}
				leadership.updates <- leader
			}
		}
	}()
	return leadership
}

func (l *raftLeadership) stop() {
	l.cancel()
	<-l.done
}

// LeadershipStatus returns the latest observed leadership state.
func (rc *RaftConsensus) LeadershipStatus() LeadershipStatus {
	if status := rc.leadership.status.Load(); status != nil {
		snapshot := *status
		// An earlier gain can still be published while a new term is being observed.
		snapshot.Leader = snapshot.Leader && rc.Leader() && snapshot.RaftTerm == rc.r.CurrentTerm()
		return snapshot
	}
	return LeadershipStatus{}
}

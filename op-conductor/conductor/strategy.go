package conductor

import (
	"context"
	"errors"
	"sort"

	"github.com/ethereum-optimism/optimism/op-conductor/consensus"
)

// TransferTargets lists handoff candidates in the order they should be tried.
type TransferTargets struct {
	Targets []consensus.ServerInfo

	// AllowRaftFallback lets Raft choose a target when no listed target accepts.
	// If no targets are returned and fallback is disabled, no transfer is attempted.
	AllowRaftFallback bool
}

// TransferStrategy decides which cluster members a departing leader should hand
// leadership to, and in what order. Implementations may perform I/O and must
// respect the deadline and cancellation of ctx. SelectTargets may be called
// concurrently by automatic handoffs and manual transfer requests. For a
// health-driven handoff, an active sequencer stays running when selection fails or
// returns an empty target list with Raft fallback disabled. The conductor may
// select candidates before stopping the local sequencer, so peer health can
// change before the transfer is attempted.
type TransferStrategy interface {
	SelectTargets(ctx context.Context, self string, membership *consensus.ClusterMembership) (TransferTargets, error)
}

// RoundRobinTransferStrategy walks the voters in sorted ServerID order, starting
// from the member after the current one. This guarantees every member gets a
// turn, so a cluster where the most up-to-date members are unhealthy still
// converges on one that can sequence.
//
// It must be used by every member of the cluster: a mixed configuration can
// bounce leadership between round-robin and log-based selection.
type RoundRobinTransferStrategy struct{}

var _ TransferStrategy = (*RoundRobinTransferStrategy)(nil)

func (RoundRobinTransferStrategy) SelectTargets(_ context.Context, self string, membership *consensus.ClusterMembership) (TransferTargets, error) {
	if membership == nil {
		return TransferTargets{}, errors.New("nil cluster membership")
	}

	var voters []consensus.ServerInfo
	for _, server := range membership.Servers {
		if server.Suffrage == consensus.Voter {
			voters = append(voters, server)
		}
	}
	if len(voters) <= 1 {
		return TransferTargets{}, nil
	}

	// Sort by ServerID so every member derives the same ring.
	sort.Slice(voters, func(i, j int) bool {
		return voters[i].ID < voters[j].ID
	})

	selfIdx := -1
	for i, server := range voters {
		if server.ID == self {
			selfIdx = i
			break
		}
	}
	if selfIdx == -1 {
		return TransferTargets{}, errors.New("current server not found in voter list")
	}

	targets := make([]consensus.ServerInfo, 0, len(voters)-1)
	for i := 1; i < len(voters); i++ {
		targets = append(targets, voters[(selfIdx+i)%len(voters)])
	}
	return TransferTargets{Targets: targets, AllowRaftFallback: true}, nil
}

package consensus

import (
	"fmt"
	"log/slog"
	"testing"
	"time"

	"github.com/hashicorp/raft"
	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/op-service/testlog"
)

func TestRaftLeadershipStatus(t *testing.T) {
	const count = 3
	logger := testlog.Logger(t, slog.LevelDebug)
	var config raft.Configuration
	var transports [count]*raft.InmemTransport
	for i := range transports {
		id := fmt.Sprintf("server-%d", i)
		addr, transport := raft.NewInmemTransport(raft.ServerAddress(id))
		transports[i] = transport
		config.Servers = append(config.Servers, raft.Server{ID: raft.ServerID(id), Address: addr, Suffrage: raft.Voter})
	}
	for i, transport := range transports {
		for j, peer := range transports {
			if i != j {
				transport.Connect(peer.LocalAddr(), peer)
			}
		}
	}

	nodes := make([]*RaftConsensus, count)
	for i, transport := range transports {
		cfg := raft.DefaultConfig()
		cfg.LocalID = config.Servers[i].ID
		cfg.HeartbeatTimeout = 300 * time.Millisecond
		cfg.ElectionTimeout = cfg.HeartbeatTimeout
		cfg.LeaderLeaseTimeout = 150 * time.Millisecond
		cfg.Logger = newRaftLogger(logger)
		notifications := make(chan bool)
		cfg.NotifyCh = notifications
		store := raft.NewInmemStore()
		snapshots := raft.NewInmemSnapshotStore()
		require.NoError(t, raft.BootstrapCluster(cfg, store, store, snapshots, transport, config))
		r, err := raft.NewRaft(cfg, NewUnsafeHeadTracker(logger), store, store, snapshots, transport)
		require.NoError(t, err)
		node := &RaftConsensus{
			log: logger, r: r, serverID: cfg.LocalID,
			leadership: observeRaftLeadership(r, logger, notifications, cfg.HeartbeatTimeout),
		}
		nodes[i] = node
		t.Cleanup(func() { require.NoError(t, node.Shutdown()) })
	}

	findLeader := func(nodes []*RaftConsensus) *RaftConsensus {
		t.Helper()
		var leader *RaftConsensus
		require.Eventually(t, func() bool {
			for _, node := range nodes {
				if node.LeadershipStatus().Leader && node.Leader() {
					leader = node
					return true
				}
			}
			return false
		}, 5*time.Second, 10*time.Millisecond)
		return leader
	}

	first := findLeader(nodes)
	firstTerm := first.r.CurrentTerm()
	require.NotZero(t, firstTerm)
	require.Equal(t, LeadershipStatus{Leader: true, Epoch: 1, RaftTerm: firstTerm}, first.LeadershipStatus())
	var otherNodes []*RaftConsensus
	for _, node := range nodes {
		if node != first {
			otherNodes = append(otherNodes, node)
		}
	}

	second := otherNodes[0]
	require.NoError(t, first.TransferLeaderTo(second.ServerID(), second.ServerID()))
	require.Same(t, second, findLeader(otherNodes))
	secondTerm := second.r.CurrentTerm()
	require.Greater(t, secondTerm, firstTerm)
	require.Equal(t, LeadershipStatus{Leader: true, Epoch: 1, ViaTransfer: true, RaftTerm: secondTerm}, second.LeadershipStatus())

	require.NoError(t, second.TransferLeaderTo(first.ServerID(), first.ServerID()))
	require.Same(t, first, findLeader([]*RaftConsensus{first}))
	handoffTerm := first.r.CurrentTerm()
	require.Greater(t, handoffTerm, secondTerm)
	require.Equal(t, LeadershipStatus{Leader: true, Epoch: 2, ViaTransfer: true, RaftTerm: handoffTerm}, first.LeadershipStatus())

	require.NoError(t, first.Shutdown())
	elected := findLeader(otherNodes)
	require.False(t, elected.LeadershipStatus().ViaTransfer)
	require.Greater(t, elected.LeadershipStatus().RaftTerm, handoffTerm)
}

package metrics

import (
	"strconv"

	"github.com/ethereum-optimism/optimism/op-service/httputil"
	opmetrics "github.com/ethereum-optimism/optimism/op-service/metrics"
	"github.com/prometheus/client_golang/prometheus"
)

const Namespace = "op_conductor"

type Metricer interface {
	RecordInfo(version string)
	RecordUp()
	RecordStateChange(leader bool, healthy bool, active bool)
	RecordLeaderTransfer(success bool)
	RecordNoTransferTargets(blocked bool)
	RecordStartSequencer(success bool)
	RecordStopSequencer(success bool)
	RecordHealthCheck(success bool, err error)
	RecordLoopExecutionTime(duration float64)
	RecordRollupBoostConnectionAttempts(success bool, source string)
	RecordWebSocketClientCount(count int)
	RecordRaftUnsafeHead(num uint64)
	RecordNodeUnsafeHead(num uint64)
}

// Metrics implementation must implement RegistryMetricer to allow the metrics server to work.
var _ opmetrics.RegistryMetricer = (*Metrics)(nil)

type Metrics struct {
	ns       string
	registry *prometheus.Registry
	factory  opmetrics.Factory

	info prometheus.GaugeVec
	up   prometheus.Gauge

	healthChecks                  *prometheus.CounterVec
	leaderTransfers               *prometheus.CounterVec
	noTransferTargets             prometheus.Gauge
	sequencerStarts               *prometheus.CounterVec
	sequencerStops                *prometheus.CounterVec
	stateChanges                  *prometheus.CounterVec
	rollupBoostConnectionAttempts *prometheus.CounterVec

	loopExecutionTime prometheus.Histogram
	webSocketClients  prometheus.Gauge

	unsafeHead *prometheus.GaugeVec
}

func (m *Metrics) Registry() *prometheus.Registry {
	return m.registry
}

var _ Metricer = (*Metrics)(nil)

func NewMetrics() *Metrics {
	registry := opmetrics.NewRegistry()
	factory := opmetrics.With(registry)

	return &Metrics{
		ns:       Namespace,
		registry: registry,
		factory:  factory,

		info: *factory.NewGaugeVec(prometheus.GaugeOpts{
			Namespace: Namespace,
			Name:      "info",
			Help:      "Pseudo-metric tracking version and config info",
		}, []string{
			"version",
		}),
		up: factory.NewGauge(prometheus.GaugeOpts{
			Namespace: Namespace,
			Name:      "up",
			Help:      "1 if the op-conductor has finished starting up",
		}),
		healthChecks: factory.NewCounterVec(prometheus.CounterOpts{
			Namespace: Namespace,
			Name:      "healthchecks_count",
			Help:      "Number of healthchecks",
		}, []string{"success", "error"}),
		leaderTransfers: factory.NewCounterVec(prometheus.CounterOpts{
			Namespace: Namespace,
			Name:      "leader_transfers_count",
			Help:      "Number of leader transfers",
		}, []string{"success"}),
		noTransferTargets: factory.NewGauge(prometheus.GaugeOpts{
			Namespace: Namespace,
			Name:      "unhealthy_leader_no_transfer_targets",
			Help:      "1 when an unhealthy Raft leader's automatic handoff is blocked by a lack of transfer targets",
		}),
		sequencerStarts: factory.NewCounterVec(prometheus.CounterOpts{
			Namespace: Namespace,
			Name:      "sequencer_starts_count",
			Help:      "Number of sequencer starts",
		}, []string{"success"}),
		sequencerStops: factory.NewCounterVec(prometheus.CounterOpts{
			Namespace: Namespace,
			Name:      "sequencer_stops_count",
			Help:      "Number of sequencer stops",
		}, []string{"success"}),
		stateChanges: factory.NewCounterVec(prometheus.CounterOpts{
			Namespace: Namespace,
			Name:      "state_changes_count",
			Help:      "Number of state changes",
		}, []string{
			"leader",
			"healthy",
			"active",
		}),
		loopExecutionTime: factory.NewHistogram(prometheus.HistogramOpts{
			Namespace: Namespace,
			Name:      "loop_execution_time",
			Help:      "Time (in seconds) to execute conductor loop iteration",
			Buckets:   []float64{.005, .01, .025, .05, .1, .25, .5, 1, 2.5, 5, 10},
		}),
		rollupBoostConnectionAttempts: factory.NewCounterVec(prometheus.CounterOpts{
			Namespace: Namespace,
			Name:      "rollup_boost_connection_attempts_count",
			Help:      "Number of rollup boost connection attempts",
		}, []string{"success", "source"}),
		webSocketClients: factory.NewGauge(prometheus.GaugeOpts{
			Namespace: Namespace,
			Name:      "websocket_clients_connected",
			Help:      "Number of WebSocket clients currently connected to the hub",
		}),
		unsafeHead: factory.NewGaugeVec(prometheus.GaugeOpts{
			Namespace: Namespace,
			Name:      "unsafe_head_number",
			Help:      "Latest unsafe block number in the local raft FSM (source=raft) and in op-node (source=node)",
		}, []string{"source"}),
	}
}

func (m *Metrics) Start(host string, port int) (*httputil.HTTPServer, error) {
	return opmetrics.StartServer(m.registry, host, port)
}

// RecordInfo sets a pseudo-metric that contains versioning and
// config info for the op-proposer.
func (m *Metrics) RecordInfo(version string) {
	m.info.WithLabelValues(version).Set(1)
}

// RecordUp sets the up metric to 1.
func (m *Metrics) RecordUp() {
	m.up.Set(1)
}

// RecordHealthCheck increments the healthChecks counter.
func (m *Metrics) RecordHealthCheck(success bool, err error) {
	errStr := ""
	if err != nil {
		errStr = err.Error()
	}
	m.healthChecks.WithLabelValues(strconv.FormatBool(success), errStr).Inc()
}

// RecordLeaderTransfer increments the leaderTransfers counter.
func (m *Metrics) RecordLeaderTransfer(success bool) {
	m.leaderTransfers.WithLabelValues(strconv.FormatBool(success)).Inc()
}

// RecordNoTransferTargets records whether the unhealthy leader lacks a handoff target.
func (m *Metrics) RecordNoTransferTargets(blocked bool) {
	if blocked {
		m.noTransferTargets.Set(1)
	} else {
		m.noTransferTargets.Set(0)
	}
}

// RecordStateChange increments the stateChanges counter.
func (m *Metrics) RecordStateChange(leader bool, healthy bool, active bool) {
	m.stateChanges.WithLabelValues(strconv.FormatBool(leader), strconv.FormatBool(healthy), strconv.FormatBool(active)).Inc()
}

// RecordStartSequencer increments the sequencerStarts counter.
func (m *Metrics) RecordStartSequencer(success bool) {
	m.sequencerStarts.WithLabelValues(strconv.FormatBool(success)).Inc()
}

// RecordStopSequencer increments the sequencerStops counter.
func (m *Metrics) RecordStopSequencer(success bool) {
	m.sequencerStops.WithLabelValues(strconv.FormatBool(success)).Inc()
}

// RecordLoopExecutionTime records the time it took to execute the conductor loop.
func (m *Metrics) RecordLoopExecutionTime(duration float64) {
	m.loopExecutionTime.Observe(duration)
}

// RecordRollupBoostConnectionAttempts increments the rollupBoostConnectionAttempts counter.
func (m *Metrics) RecordRollupBoostConnectionAttempts(success bool, source string) {
	m.rollupBoostConnectionAttempts.WithLabelValues(strconv.FormatBool(success), source).Inc()
}

// RecordWebSocketClientCount sets the current number of WebSocket clients connected.
func (m *Metrics) RecordWebSocketClientCount(count int) {
	m.webSocketClients.Set(float64(count))
}

// RecordRaftUnsafeHead sets the latest unsafe block number in the local raft FSM.
func (m *Metrics) RecordRaftUnsafeHead(num uint64) {
	m.unsafeHead.WithLabelValues("raft").Set(float64(num))
}

// RecordNodeUnsafeHead sets the latest unsafe block number reported by op-node.
func (m *Metrics) RecordNodeUnsafeHead(num uint64) {
	m.unsafeHead.WithLabelValues("node").Set(float64(num))
}

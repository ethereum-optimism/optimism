package conductor

import (
	"net/http"

	"github.com/ethereum-optimism/optimism/op-conductor/client"
	"github.com/ethereum-optimism/optimism/op-conductor/health"
	"github.com/ethereum/go-ethereum/rpc"
	"github.com/prometheus/client_golang/prometheus"
)

// Option customizes an OpConductor at construction time.
type Option func(*OpConductor)

// WithTransferStrategy overrides how transfer targets are chosen when this
// conductor gives up leadership. It takes precedence over the strategy implied
// by the configuration flags.
func WithTransferStrategy(s TransferStrategy) Option {
	return func(oc *OpConductor) {
		oc.transferStrategy = s
	}
}

// WithRPCAPIs registers additional namespaces on the conductor's RPC server,
// so embedders can expose their own endpoints on the same listener.
func WithRPCAPIs(apis ...rpc.API) Option {
	return func(oc *OpConductor) {
		oc.extraAPIs = append(oc.extraAPIs, apis...)
	}
}

// WithLeadershipPolicy configures automatic handoffs while this node leads.
func WithLeadershipPolicy(policy LeadershipPolicy) Option {
	return func(oc *OpConductor) {
		oc.leadershipPolicy = policy
	}
}

// WithSequencerControl supplies the conductor's sequencer control.
func WithSequencerControl(ctrl client.SequencerControl) Option {
	return func(oc *OpConductor) {
		oc.ctrl = ctrl
	}
}

// WithHealthMonitor supplies the conductor's health monitor.
func WithHealthMonitor(monitor health.HealthMonitor) Option {
	return func(oc *OpConductor) {
		oc.hmon = monitor
	}
}

// WithRPCMiddleware adds middleware to the conductor's HTTP JSON-RPC handler.
// The RPC server enforces its body limit downstream of middleware. Middleware
// that reads the body must enforce its own limit (for example, with
// http.MaxBytesReader) and restore the body before forwarding the request.
// For WebSocket RPC, HTTP middleware sees the upgrade request. Checks on
// individual WebSocket messages require a separate mechanism.
func WithRPCMiddleware(middleware func(http.Handler) http.Handler) Option {
	return func(oc *OpConductor) {
		if middleware != nil {
			oc.rpcMiddleware = append(oc.rpcMiddleware, middleware)
		}
	}
}

// WithMetricsCollectors registers collectors on the conductor's metrics registry.
func WithMetricsCollectors(collectors ...prometheus.Collector) Option {
	return func(oc *OpConductor) {
		oc.extraCollectors = append(oc.extraCollectors, collectors...)
	}
}

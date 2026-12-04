package app

import (
	"fmt"
	"net/http"
	"testing"

	"github.com/stretchr/testify/mock"
	"github.com/stretchr/testify/require"
	"github.com/urfave/cli/v2"

	"github.com/ethereum-optimism/optimism/op-conductor/client/mocks"
	"github.com/ethereum-optimism/optimism/op-conductor/conductor"
	healthmocks "github.com/ethereum-optimism/optimism/op-conductor/health/mocks"
	"github.com/ethereum-optimism/optimism/op-service/log"
)

func TestLifecycleSequencerDependencies(t *testing.T) {
	for _, test := range []struct {
		name           string
		injectControl  bool
		injectMonitor  bool
		enableRPCProxy bool
	}{
		{name: "stock"},
		{name: "control only", injectControl: true},
		{name: "monitor only", injectMonitor: true},
		{name: "both with proxy", injectControl: true, injectMonitor: true, enableRPCProxy: true},
		{name: "both without proxy", injectControl: true, injectMonitor: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			var opts []conductor.Option
			success := test.injectControl && test.injectMonitor && !test.enableRPCProxy
			if test.injectControl {
				control := mocks.NewSequencerControl(t)
				if success {
					control.EXPECT().SequencerActive(mock.Anything).Return(false, nil).Once()
				}
				opts = append(opts, conductor.WithSequencerControl(control))
			}
			if test.injectMonitor {
				monitor := healthmocks.NewHealthMonitor(t)
				if success {
					monitor.EXPECT().Subscribe().Return(nil).Once()
					monitor.EXPECT().Start(mock.Anything).Return(nil).Once()
					monitor.EXPECT().Stop().Return(nil).Once()
				}
				opts = append(opts, conductor.WithHealthMonitor(monitor))
			}
			opts = append(opts, conductor.WithRPCMiddleware(func(next http.Handler) http.Handler {
				return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					w.Header().Set("X-Test-Middleware", "applied")
					next.ServeHTTP(w, r)
				})
			}))

			cfg := Config{Options: func(*cli.Context, log.Logger) ([]conductor.Option, error) { return opts, nil }}
			app := NewApp(cfg)
			app.Action = func(ctx *cli.Context) error {
				lifecycle, err := Lifecycle(cfg)(ctx, nil)
				if !success {
					require.ErrorContains(t, err, "flag node.rpc is required")
					return nil
				}
				require.NoError(t, err)
				t.Cleanup(func() { require.NoError(t, lifecycle.Stop(t.Context())) })
				require.NoError(t, lifecycle.Start(t.Context()))
				rpcURL := lifecycle.(*conductor.OpConductor).HTTPEndpoint()
				req, err := http.NewRequestWithContext(t.Context(), http.MethodPost, rpcURL, nil)
				require.NoError(t, err)
				resp, err := http.DefaultClient.Do(req)
				require.NoError(t, err)
				defer resp.Body.Close()
				require.Equal(t, "applied", resp.Header.Get("X-Test-Middleware"))
				return nil
			}
			args := []string{
				"op-conductor", "--consensus.addr", "127.0.0.1", "--consensus.port", "0",
				"--raft.server.id", "test", "--raft.storage.dir", t.TempDir(),
				"--rpc.addr", "127.0.0.1", "--rpc.port", "0",
				fmt.Sprintf("--rpc.enable-proxy=%t", test.enableRPCProxy),
			}
			require.NoError(t, app.RunContext(t.Context(), args))
		})
	}
}

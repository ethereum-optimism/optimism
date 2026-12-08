package ws

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"time"

	"github.com/coder/websocket"

	"github.com/ethereum-optimism/optimism/op-conductor/metrics"
	opclient "github.com/ethereum-optimism/optimism/op-service/client"
	"github.com/ethereum-optimism/optimism/op-service/httputil"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/retry"
)

const (
	// reconnectDelay is the delay between reconnection attempts
	reconnectDelay = 5 * time.Second
	// pingInterval is how often to send pings to keep connections alive
	pingInterval = 15 * time.Second
	// pongTimeout is how long to wait for a pong response
	pongTimeout = 10 * time.Second
	// writeTimeout for all message writes
	writeTimeout = 5 * time.Second
	// send channel buffer size
	sendChannelBufferSize = 256
)

// FlashblockHandler manages WebSocket connections for flashblocks
type FlashblockHandler interface {
	// Start initializes and starts the flashblocks handler
	Start(ctx context.Context) error
	// Stop closes any open WebSocket connections
	Stop()
	// BroadcastMessage sends a message to all connected WebSocket clients
	BroadcastMessage(message []byte)
	// BoundPort returns the actual TCP port the server is bound to
	BoundPort() int
}

// Config contains configuration for the flashblocks handler
type Config struct {
	// WebsocketServerPort is the port to listen for WebSocket connections
	WebsocketServerPort int
	// UpstreamURL is the URL of the upstream WebSocket
	UpstreamURL string
}

// Handler implements the FlashblockHandler interface
type Handler struct {
	cfg            Config
	log            log.Logger
	isLeaderFn     func(context.Context) bool
	metrics        metrics.Metricer
	upstreamConn   *opclient.WSClient
	upstreamCtx    context.Context
	upstreamCancel context.CancelFunc
	httpServer     *httputil.HTTPServer
	hub            *Hub
	boundPort      int
}

// NewHandler creates a new flashblocks handler
func NewHandler(cfg Config, log log.Logger, isLeaderFn func(context.Context) bool, m metrics.Metricer) (FlashblockHandler, error) {
	// Validate configuration
	if cfg.UpstreamURL == "" {
		log.Error("upstream WebSocket URL not configured")
		return nil, errors.New("upstream WebSocket URL not configured")
	}
	if cfg.WebsocketServerPort < 0 {
		return nil, fmt.Errorf("WebSocket server port invalid: %d", cfg.WebsocketServerPort)
	}

	// Initialize the handler
	handler := &Handler{
		cfg:        cfg,
		log:        log,
		isLeaderFn: isLeaderFn,
		metrics:    m,
	}

	// Try to establish initial connection to upstream WebSocket
	maxConnectionAttempts := 5
	conn, err := opclient.DialWS(context.Background(), opclient.WSConfig{
		URL:         cfg.UpstreamURL,
		DialTimeout: 5 * time.Second,
		MaxAttempts: maxConnectionAttempts,
		Backoff:     retry.Fixed(reconnectDelay),
		Log:         log,
	})
	handler.upstreamConn = conn
	if err != nil {
		return nil, fmt.Errorf("failed to connect to upstream WebSocket: %w", err)
	}

	return handler, nil
}

// Start initializes and starts the flashblocks handler
func (h *Handler) Start(ctx context.Context) error {
	// Start the WebSocket server
	if err := h.startWebSocketServer(ctx); err != nil {
		return err
	}

	// Start the upstream listener
	h.upstreamCtx, h.upstreamCancel = context.WithCancel(ctx)
	go h.listenToUpstream(h.upstreamCtx)

	return nil
}

// Stop closes any open WebSocket connections and shuts down the server
func (h *Handler) Stop() {
	// Signal the hub to stop if it exists
	if h.hub != nil {
		select {
		case <-h.hub.done:
			// already closed
		default:
			close(h.hub.done)
		}
	}

	// Cancel the upstream context if it exists
	if h.upstreamCancel != nil {
		h.upstreamCancel()
	}

	// Close the upstream connection if it exists
	if h.upstreamConn != nil {
		h.log.Info("closing upstream WebSocket connection")
		h.upstreamConn.Close(websocket.StatusNormalClosure, "shutting down")
		h.upstreamConn = nil
	}

	// Close the HTTP server if it's running
	if h.httpServer != nil {
		h.log.Info("closing WebSocket server")
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := h.httpServer.Stop(ctx); err != nil {
			h.log.Error("Error shutting down WebSocket server", "err", err)
		}
		h.log.Info("WebSocket server closed")
	}

	// Wait for hub shutdown to complete to avoid leaking goroutines
	if h.hub != nil {
		select {
		case <-h.hub.stopped:
		case <-time.After(5 * time.Second):
			h.log.Warn("Timed out waiting for hub shutdown")
		}
	}
}

// BroadcastMessage sends a message to all connected WebSocket clients
func (h *Handler) BroadcastMessage(message []byte) {
	h.hub.broadcast <- message
}

func (h *Handler) startWebSocketServer(_ context.Context) error {
	if h.cfg.WebsocketServerPort < 0 {
		return fmt.Errorf("WebSocket server port invalid: %d", h.cfg.WebsocketServerPort)
	}
	h.hub = newHub(h.metrics)
	go h.hub.run()

	// Create HTTP server with WebSocket endpoint
	mux := http.NewServeMux()
	mux.HandleFunc("/ws", h.handleWebSocket)

	// Start HTTP server using reusable httputil server (supports port=0 and exposes Port())
	addr := fmt.Sprintf(":%d", h.cfg.WebsocketServerPort)
	srv, err := httputil.StartHTTPServer(addr, mux)
	if err != nil {
		return err
	}
	h.httpServer = srv
	// Determine bound port
	if port, err := h.httpServer.Port(); err == nil {
		h.boundPort = port
	} else {
		return fmt.Errorf("failed to determine bound port: %w", err)
	}

	h.log.Info("starting WebSocket server", "port", h.boundPort)

	return nil
}

// BoundPort returns the actual TCP port the server is bound to.
func (h *Handler) BoundPort() int {
	return h.boundPort
}

// handleWebSocket handles WebSocket upgrade requests
func (h *Handler) handleWebSocket(w http.ResponseWriter, r *http.Request) {
	h.serveWs(w, r)
}

// listenToUpstream listens for messages from the upstream WebSocket
func (h *Handler) listenToUpstream(ctx context.Context) {
	for {
		select {
		case <-ctx.Done():
			return
		default:
			// If not leader, avoid pulling messages to reduce allocation pressure
			if !h.isLeaderFn(ctx) {
				time.Sleep(500 * time.Millisecond)
				continue
			}
			// Try to connect if not connected indefinitely
			if h.upstreamConn == nil {
				h.log.Info("reconnecting to upstream WebSocket", "url", h.cfg.UpstreamURL)

				// Connect with timeout
				conn, err := opclient.DialWS(ctx, opclient.WSConfig{
					URL:         h.cfg.UpstreamURL,
					DialTimeout: 5 * time.Second,
					MaxAttempts: 1,
					Log:         h.log,
				})
				if err != nil {
					h.log.Warn("failed to connect to upstream WebSocket, will retry",
						"err", err, "retryIn", reconnectDelay)
					// add a metric for the number of times we've tried to connect
					h.metrics.RecordRollupBoostConnectionAttempts(false, h.cfg.UpstreamURL)
					time.Sleep(reconnectDelay)
					continue
				}

				h.upstreamConn = conn
				h.log.Info("successfully connected to upstream WebSocket")
				h.metrics.RecordRollupBoostConnectionAttempts(true, h.cfg.UpstreamURL)
			}

			// Read with timeout
			readCtx, cancel := context.WithTimeout(ctx, 30*time.Second)
			_, message, err := h.upstreamConn.Read(readCtx)
			cancel()

			if err != nil {
				h.log.Warn("error reading from upstream WebSocket", "err", err)
				// Close and reset for reconnection
				if h.upstreamConn != nil {
					h.upstreamConn.Close(websocket.StatusInternalError, "read error")
					h.upstreamConn = nil
				}
				continue
			}

			h.handleUpstreamMessage(ctx, message)
		}
	}
}

// handleUpstreamMessage processes a message received from upstream
func (h *Handler) handleUpstreamMessage(ctx context.Context, message []byte) {
	// Only forward messages if we're the leader - check dynamically each time
	if !h.isLeaderFn(ctx) {
		h.log.Trace("not forwarding upstream message, not the leader")
		return
	}

	// Forward the message to connected clients
	h.BroadcastMessage(message)
}

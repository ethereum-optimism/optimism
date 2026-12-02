package client

import (
	"bytes"
	"io"
	"math"
	"net/http"
	"testing"

	"github.com/stretchr/testify/require"
)

func TestLimitResponseBody(t *testing.T) {
	tests := []struct {
		name     string
		status   int
		size     int
		limit    int64
		wantSize int
		tooLarge bool
	}{
		{name: "at limit", status: http.StatusOK, size: 100, limit: 100, wantSize: 100},
		{name: "above limit", status: http.StatusOK, size: 101, limit: 100, wantSize: 100, tooLarge: true},
		{name: "max limit", status: http.StatusOK, size: 100, limit: math.MaxInt64, wantSize: 100},
		{name: "last 2xx status is limited", status: 299, size: 101, limit: 100, wantSize: 100, tooLarge: true},
		{name: "first non-2xx status is truncated", status: 300, size: 4 * maxErrorBodySize, limit: 100, wantSize: maxErrorBodySize},
		{name: "error response truncated", status: http.StatusInternalServerError, size: 4 * maxErrorBodySize, limit: 100, wantSize: maxErrorBodySize},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			resp := &http.Response{StatusCode: tt.status, Body: io.NopCloser(bytes.NewReader(make([]byte, tt.size)))}
			limitResponseBody(resp, tt.limit)
			body, err := io.ReadAll(resp.Body)
			require.Equal(t, tt.wantSize, len(body))
			if !tt.tooLarge {
				require.NoError(t, err)
				return
			}
			require.ErrorIs(t, err, ErrResponseTooLarge)
			require.ErrorContains(t, err, "exceeds 100 bytes")
			_, err = resp.Body.Read(make([]byte, 1))
			require.ErrorIs(t, err, ErrResponseTooLarge, "reads after the limit keep failing")
		})
	}
}

func TestApplyOptionsDefaultsMaxResponseSize(t *testing.T) {
	require.EqualValues(t, DefaultMaxResponseSize, applyOptions(nil).maxResponseSize)
	for _, size := range []int64{0, -1} {
		cfg := applyOptions([]RPCOption{WithMaxResponseSize(size)})
		require.EqualValues(t, DefaultMaxResponseSize, cfg.maxResponseSize)
	}
}

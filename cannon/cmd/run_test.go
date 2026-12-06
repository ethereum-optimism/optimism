package cmd

import (
	"errors"
	"testing"
	"time"

	"github.com/stretchr/testify/require"

	"github.com/ethereum-optimism/optimism/cannon/mipsevm"
	"github.com/ethereum-optimism/optimism/op-service/log"
	"github.com/ethereum-optimism/optimism/op-service/testlog"
)

func exitStatusOf(exited bool, code int) func() (bool, int) {
	return func() (bool, int) { return exited, code }
}

func TestGuard(t *testing.T) {
	stepErr := errors.New("step failed")
	failingStep := func(bool) (*mipsevm.StepWitness, error) { return nil, stepErr }
	panickingStep := func(bool) (*mipsevm.StepWitness, error) { panic("boom") }

	t.Run("success", func(t *testing.T) {
		wit := &mipsevm.StepWitness{}
		step := Guard(exitStatusOf(false, 0), func(proof bool) (*mipsevm.StepWitness, error) {
			require.True(t, proof)
			return wit, nil
		})
		got, err := step(true)
		require.NoError(t, err)
		require.Same(t, wit, got)
	})
	t.Run("error while server running", func(t *testing.T) {
		_, err := Guard(exitStatusOf(false, 0), failingStep)(false)
		require.ErrorIs(t, err, stepErr)
		require.NotContains(t, err.Error(), "exited")
	})
	t.Run("error after server exited", func(t *testing.T) {
		_, err := Guard(exitStatusOf(true, 3), failingStep)(false)
		require.ErrorIs(t, err, stepErr)
		require.ErrorContains(t, err, "pre-image server exited with code 3")
	})
	t.Run("panic while server running", func(t *testing.T) {
		_, err := Guard(exitStatusOf(false, 0), panickingStep)(false)
		require.ErrorContains(t, err, "pre-image server resulted in panic")
	})
	t.Run("panic after server exited", func(t *testing.T) {
		_, err := Guard(exitStatusOf(true, 3), panickingStep)(false)
		require.ErrorContains(t, err, "pre-image server exited with code 3, resulting in panic")
	})
}

func TestProcessPreimageOracleExitStatus(t *testing.T) {
	logger := testlog.Logger(t, log.LevelInfo)
	po, err := NewProcessPreimageOracle(logger, "sh", []string{"-c", "exit 3"}, logger, logger)
	require.NoError(t, err)

	exited, _ := po.ExitStatus()
	require.False(t, exited, "not started yet")

	require.NoError(t, po.Start())
	require.Eventually(t, func() bool {
		exited, _ := po.ExitStatus()
		return exited
	}, 10*time.Second, 10*time.Millisecond)
	_, code := po.ExitStatus()
	require.Equal(t, 3, code)

	// The guard must report the exit code of the server instead of crashing.
	_, err = Guard(po.ExitStatus, func(bool) (*mipsevm.StepWitness, error) {
		return nil, errors.New("read failed")
	})(false)
	require.ErrorContains(t, err, "pre-image server exited with code 3")

	require.ErrorContains(t, po.Close(), "exit status 3")
}

func TestProcessPreimageOracleStartFailure(t *testing.T) {
	logger := testlog.Logger(t, log.LevelInfo)
	po, err := NewProcessPreimageOracle(logger, "/nonexistent/preimage-server", nil, logger, logger)
	require.NoError(t, err)
	require.Error(t, po.Start())
	exited, _ := po.ExitStatus()
	require.False(t, exited)
}

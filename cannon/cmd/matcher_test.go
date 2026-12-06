package cmd

import (
	"testing"

	"github.com/stretchr/testify/require"
)

type stepState uint64

func (s stepState) GetStep() uint64 { return uint64(s) }

func TestStepMatcherFlag(t *testing.T) {
	tests := []struct {
		pattern string
		matches []uint64
		misses  []uint64
	}{
		{pattern: "", misses: []uint64{0, 1, 100}},
		{pattern: "never", misses: []uint64{0, 1, 100}},
		{pattern: "always", matches: []uint64{0, 1, 100}},
		{pattern: "=0", matches: []uint64{0}, misses: []uint64{1, 100}},
		{pattern: "=100", matches: []uint64{100}, misses: []uint64{0, 99, 101}},
		{pattern: "=0x10", matches: []uint64{16}, misses: []uint64{10}},
		{pattern: "%1", matches: []uint64{0, 1, 7}},
		{pattern: "%10", matches: []uint64{0, 10, 1000}, misses: []uint64{1, 9, 11}},
	}
	for _, test := range tests {
		t.Run(test.pattern, func(t *testing.T) {
			flag := MustStepMatcherFlag(test.pattern)
			require.Equal(t, test.pattern, flag.String())
			for _, matcher := range []StepMatcher{flag.Matcher(), flag.Clone().(*StepMatcherFlag).Matcher()} {
				for _, step := range test.matches {
					require.Truef(t, matcher(stepState(step)), "step %d should match", step)
				}
				for _, step := range test.misses {
					require.Falsef(t, matcher(stepState(step)), "step %d should not match", step)
				}
			}
		})
	}
}

func TestStepMatcherFlagInvalid(t *testing.T) {
	for _, pattern := range []string{"%0", "%", "=", "=-1", "%abc", "=1.5", "100", "sometimes"} {
		t.Run(pattern, func(t *testing.T) {
			var flag StepMatcherFlag
			require.Error(t, flag.Set(pattern))
		})
	}
}

func TestStepMatcherFlagUnset(t *testing.T) {
	var flag StepMatcherFlag
	require.False(t, flag.Matcher()(stepState(0)))
}

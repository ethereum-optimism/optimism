package cmd

import "testing"

func TestStepMatcherFlagRejectsZeroInterval(t *testing.T) {
	var flag StepMatcherFlag
	if err := flag.Set("%0"); err == nil {
		t.Fatal("expected error for %0 step interval, got nil")
	}
	if err := flag.Set("%10"); err != nil {
		t.Fatalf("expected valid %%10 step interval, got error: %v", err)
	}
}

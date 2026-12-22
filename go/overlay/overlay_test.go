package overlay

import (
	"os"
	"path/filepath"
	"testing"
)

func TestRealSkipsOverlay(t *testing.T) {
	tmp := t.TempDir()
	ov, sys := filepath.Join(tmp, "overlay"), filepath.Join(tmp, "sys")
	for _, d := range []string{ov, sys} {
		os.MkdirAll(d, 0o755)
		os.WriteFile(filepath.Join(d, "tool"), []byte("#!/bin/sh\n"), 0o755)
	}
	t.Setenv("OVERLAY_BIN", ov)
	t.Setenv("PATH", ov+string(os.PathListSeparator)+sys)

	if got := All("tool"); len(got) != 2 {
		t.Fatalf("All = %v, want 2 entries", got)
	}
	got, err := Real("tool")
	if err != nil || got != filepath.Join(sys, "tool") {
		t.Fatalf("Real = %q, %v; want %q", got, err, filepath.Join(sys, "tool"))
	}
}

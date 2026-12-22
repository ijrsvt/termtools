// Package overlay helps tools that shadow a system command find and run the
// original. A wrapper named "ls" in the overlay bin can do:
//
//	overlay.ExecReal("ls", os.Args[1:])
//
// and never recurse into itself.
package overlay

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

// Bin is the overlay directory ($OVERLAY_BIN or ~/.local/overlay/bin).
func Bin() string {
	if d := os.Getenv("OVERLAY_BIN"); d != "" {
		return filepath.Clean(d)
	}
	h, _ := os.UserHomeDir()
	return filepath.Join(h, ".local", "overlay", "bin")
}

// All returns every executable named name on PATH, in PATH order.
func All(name string) []string {
	var out []string
	seen := map[string]bool{}
	for _, dir := range filepath.SplitList(os.Getenv("PATH")) {
		if dir == "" {
			continue
		}
		p := filepath.Join(dir, name)
		if seen[p] {
			continue
		}
		seen[p] = true
		if fi, err := os.Stat(p); err == nil && fi.Mode().IsRegular() && fi.Mode()&0o111 != 0 {
			out = append(out, p)
		}
	}
	return out
}

// Shadowed reports whether path lives in the overlay bin.
func Shadowed(path string) bool {
	bin := Bin()
	return path == bin || strings.HasPrefix(filepath.Clean(path), bin+string(filepath.Separator))
}

// Real returns the first name on PATH that is not in the overlay.
func Real(name string) (string, error) {
	for _, p := range All(name) {
		if !Shadowed(p) {
			return p, nil
		}
	}
	return "", errors.New(name + ": no non-overlay binary on PATH")
}

// ExecReal replaces the current process with the real name, passing args.
func ExecReal(name string, args []string) error {
	p, err := Real(name)
	if err != nil {
		return err
	}
	return syscall.Exec(p, append([]string{name}, args...), os.Environ())
}

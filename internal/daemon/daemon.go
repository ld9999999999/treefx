// Package daemon finds, starts and talks to the tfx index server.
package daemon

import (
	"context"
	"fmt"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
	"time"

	"github.com/ld9999999999/treefx/internal/tfx"
)

// FindBinary locates the tfx executable: explicit path, $TREEFX_TFX, next to
// the treefx binary, then $PATH.
func FindBinary(explicit string) (string, error) {
	cands := []string{explicit, os.Getenv("TREEFX_TFX")}
	if exe, err := os.Executable(); err == nil {
		d := filepath.Dir(exe)
		cands = append(cands, filepath.Join(d, "tfx"), filepath.Join(d, "..", "idx", "target", "release", "tfx"))
	}
	for _, c := range cands {
		if c == "" {
			continue
		}
		if st, err := os.Stat(c); err == nil && !st.IsDir() {
			return c, nil
		}
	}
	if p, err := exec.LookPath("tfx"); err == nil {
		return p, nil
	}
	return "", fmt.Errorf("tfx binary not found: build it with `make tfx`, put it on PATH, or set --tfx / $TREEFX_TFX")
}

// LogPath is where a server started by treefx writes its log.
func LogPath() string {
	dir, err := os.UserCacheDir()
	if err != nil {
		dir = os.TempDir()
	}
	return filepath.Join(dir, "tfx", "server.log")
}

// Ensure makes sure a tfx server answers at the client's URL, starting a
// detached one if nothing does. The server outlives treefx, so later commands
// and other treefx processes share it. It starts in well under a second:
// indexing happens in the background after it is listening.
func Ensure(ctx context.Context, c *tfx.Client, bin string, progress func(string)) error {
	if progress == nil {
		progress = func(m string) { fmt.Fprintln(os.Stderr, "treefx: "+m) }
	}
	if c.Reachable(ctx) {
		return nil
	}
	u, err := url.Parse(c.BaseURL)
	if err != nil {
		return err
	}
	switch u.Hostname() {
	case "127.0.0.1", "localhost", "::1":
	default:
		return fmt.Errorf("tfx server at %s is not reachable (it is not local, so treefx will not start one)", c.BaseURL)
	}
	path, err := FindBinary(bin)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(LogPath()), 0o755); err != nil {
		return err
	}
	// Serialise startup across concurrent treefx processes so only one spawns tfx.
	lockPath := filepath.Join(filepath.Dir(LogPath()), "daemon.lock")
	lockFile, err := os.OpenFile(lockPath, os.O_CREATE|os.O_RDWR, 0o600)
	if err == nil {
		defer lockFile.Close()
		_ = syscall.Flock(int(lockFile.Fd()), syscall.LOCK_EX)
		defer syscall.Flock(int(lockFile.Fd()), syscall.LOCK_UN)
	}
	if c.Reachable(ctx) {
		return nil
	}
	log, err := os.OpenFile(LogPath(), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	defer log.Close()
	// Not CommandContext: cancelling treefx must not kill the shared server.
	cmd := exec.Command(path, "serve", "--addr", u.Host)
	cmd.Stdout, cmd.Stderr = log, log
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	if err := cmd.Start(); err != nil {
		return fmt.Errorf("starting tfx: %w", err)
	}
	exited := make(chan error, 1)
	go func() { exited <- cmd.Wait() }()
	progress("started tfx server (log: " + LogPath() + ")")
	deadline := time.Now().Add(15 * time.Second)
	for time.Now().Before(deadline) {
		if c.Reachable(ctx) {
			return nil
		}
		select {
		case err := <-exited:
			if c.Reachable(ctx) {
				return nil
			}
			return fmt.Errorf("tfx server exited early (%v); see %s", err, LogPath())
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(100 * time.Millisecond):
		}
	}
	return fmt.Errorf("tfx server did not come up on %s; see %s", u.Host, LogPath())
}

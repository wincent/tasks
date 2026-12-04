package main

import (
	"bytes"
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/cli"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

func TestExecutableStatusWatchLiveResize(t *testing.T) {
	t.Parallel()
	const longTitle = "Ellipsize long task titles dynamically based on live terminal width"
	root, paths := seedRepo(t)
	var out, diag bytes.Buffer
	if err := cli.Run(context.Background(), root, []string{"create", longTitle, "--body", "requirements"}, cli.IO{Out: &out, Err: &diag}); err != nil {
		t.Fatalf("create task: %v (%s)", err, diag.String())
	}
	stateDir := filepath.Join(paths.CommonDir, "tasks")
	if err := os.MkdirAll(stateDir, 0700); err != nil {
		t.Fatal(err)
	}
	lock, err := state.TryLock(filepath.Join(stateDir, "run-1.lock"))
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Close()

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	env := testutil.EnvWithOverrides(nil,
		"TASK_TEST_MAIN_HELPER=1",
		"XDG_CONFIG_HOME="+t.TempDir(),
		"TERM=xterm",
		"NO_COLOR=1",
		"TMUX",
		"TASKS_TERMINAL_STATUS",
	)
	pty := startPTYCommand(t, ctx, root, env, 45, "status", "--watch")

	// Initial frame at 45 columns must ellipsize the long title.
	// Plain prefix: "EXAMPLE-1  active  " (19 cols) -> 26 cols for title -> "Ellipsize long task title…".
	waitForBufferContains(t, pty.buf, "EXAMPLE-1  active  Ellipsize long task title…", 5*time.Second)
	if strings.Contains(pty.buf.String(), longTitle) {
		t.Fatalf("narrow initial frame unexpectedly rendered full title:\n%q", pty.buf.String())
	}

	// Widen PTY to 120 columns (triggers TIOCSWINSZ / SIGWINCH) -> full title appears.
	if err := testutil.SetPTYColumns(pty.master, 120); err != nil {
		t.Fatal(err)
	}
	waitForBufferContains(t, pty.buf, "EXAMPLE-1  active  "+longTitle, 5*time.Second)

	// Narrow PTY to 35 columns -> tighter ellipsized title appears.
	// Plain prefix: 19 cols -> 16 cols for title -> "Ellipsize long…".
	if err := testutil.SetPTYColumns(pty.master, 35); err != nil {
		t.Fatal(err)
	}
	waitForBufferContains(t, pty.buf, "EXAMPLE-1  active  Ellipsize long…", 5*time.Second)

	// Clean exit on SIGINT.
	if err := pty.cmd.Process.Signal(syscall.SIGINT); err != nil {
		t.Fatal(err)
	}
	var exitErr *exec.ExitError
	if !errors.As(pty.cmd.Wait(), &exitErr) {
		t.Fatalf("expected SIGINT exit; pty:\n%q", pty.buf.String())
	}
	status := exitErr.Sys().(syscall.WaitStatus)
	if !status.Signaled() || status.Signal() != syscall.SIGINT {
		t.Fatalf("status = %v, want SIGINT; pty:\n%q", status, pty.buf.String())
	}
	pty.waitDrain(t, 5*time.Second, "PTY remained open after SIGINT exit")
	ptyOut := pty.output()
	if !strings.HasPrefix(ptyOut, "\x1b[?1049h\x1b[?25l") || !strings.HasSuffix(ptyOut, "\x1b[?25h\x1b[?1049l") {
		t.Fatalf("missing alt-screen framing in PTY output:\n%q", ptyOut)
	}
}

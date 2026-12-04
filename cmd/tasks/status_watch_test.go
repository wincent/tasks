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

	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	master, slave, err := testutil.OpenPTYWithWidth(45)
	if err != nil {
		t.Fatal(err)
	}
	ptyBuf := &syncBuffer{}
	drainDone := make(chan struct{})
	go func() {
		defer close(drainDone)
		tmp := make([]byte, 4096)
		for {
			n, readErr := master.Read(tmp)
			if n > 0 {
				_, _ = ptyBuf.Write(tmp[:n])
			}
			if readErr != nil {
				return
			}
		}
	}()

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, executable, "status", "--watch")
	cmd.Dir = root
	cmd.Env = testutil.EnvWithOverrides(nil,
		"TASK_TEST_MAIN_HELPER=1",
		"XDG_CONFIG_HOME="+t.TempDir(),
		"TERM=xterm",
		"NO_COLOR=1",
		"TMUX",
		"TASKS_TERMINAL_STATUS",
	)
	cmd.Stdin = slave
	cmd.Stdout = slave
	cmd.Stderr = slave
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true, Setctty: true, Ctty: 0}

	if err := cmd.Start(); err != nil {
		testutil.ClosePTY(master, slave)
		t.Fatal(err)
	}
	_ = slave.Close()
	defer func() {
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		_ = master.Close()
		<-drainDone
	}()

	// Initial frame at 45 columns must ellipsize the long title.
	// Plain prefix: "EXAMPLE-1  active  " (19 cols) -> 26 cols for title -> "Ellipsize long task title…".
	waitForBufferContains(t, ptyBuf, "EXAMPLE-1  active  Ellipsize long task title…", 5*time.Second)
	if strings.Contains(ptyBuf.String(), longTitle) {
		t.Fatalf("narrow initial frame unexpectedly rendered full title:\n%q", ptyBuf.String())
	}

	// Widen PTY to 120 columns (triggers TIOCSWINSZ / SIGWINCH) -> full title appears.
	if err := testutil.SetPTYColumns(master, 120); err != nil {
		t.Fatal(err)
	}
	waitForBufferContains(t, ptyBuf, "EXAMPLE-1  active  "+longTitle, 5*time.Second)

	// Narrow PTY to 35 columns -> tighter ellipsized title appears.
	// Plain prefix: 19 cols -> 16 cols for title -> "Ellipsize long…".
	if err := testutil.SetPTYColumns(master, 35); err != nil {
		t.Fatal(err)
	}
	waitForBufferContains(t, ptyBuf, "EXAMPLE-1  active  Ellipsize long…", 5*time.Second)

	// Clean exit on SIGINT.
	if err := cmd.Process.Signal(syscall.SIGINT); err != nil {
		t.Fatal(err)
	}
	var exitErr *exec.ExitError
	if !errors.As(cmd.Wait(), &exitErr) {
		t.Fatalf("expected SIGINT exit; pty:\n%q", ptyBuf.String())
	}
	status := exitErr.Sys().(syscall.WaitStatus)
	if !status.Signaled() || status.Signal() != syscall.SIGINT {
		t.Fatalf("status = %v, want SIGINT; pty:\n%q", status, ptyBuf.String())
	}
	select {
	case <-drainDone:
	case <-time.After(5 * time.Second):
		t.Fatal("PTY remained open after SIGINT exit")
	}
	ptyOut := strings.ReplaceAll(ptyBuf.String(), "\r\n", "\n")
	if !strings.HasPrefix(ptyOut, "\x1b[?1049h\x1b[?25l") || !strings.HasSuffix(ptyOut, "\x1b[?25h\x1b[?1049l") {
		t.Fatalf("missing alt-screen framing in PTY output:\n%q", ptyOut)
	}
}

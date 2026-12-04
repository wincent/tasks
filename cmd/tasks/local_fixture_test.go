package main

import (
	"bytes"
	"context"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func seedRepo(t *testing.T) (string, git.Paths) {
	t.Helper()
	root := filepath.Join(t.TempDir(), "repository")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	gittest.SeedMain(t, repo)
	gittest.SeedLocalTasks(t, repo, "prefix: EXAMPLE\n")
	for key, value := range map[string]string{"user.name": "Fixture", "user.email": "fixture@example.invalid"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
		t.Fatal(err)
	}
	return paths.WorkDir, paths
}

func testExecutable(t *testing.T) string {
	t.Helper()
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	return executable
}

func piToolDir(t *testing.T) string {
	t.Helper()
	tools := t.TempDir()
	if err := os.Symlink(testExecutable(t), filepath.Join(tools, "pi")); err != nil {
		t.Fatal(err)
	}
	return tools
}

func waitGateOrSignal(path string) {
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, os.Interrupt, syscall.SIGTERM)
	defer signal.Stop(signals)
	done := make(chan struct{})
	go func() {
		if f, err := os.Open(path); err == nil {
			_ = f.Close()
		}
		close(done)
	}()
	select {
	case <-done:
	case <-signals:
		os.Exit(1)
	}
}

type syncBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *syncBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *syncBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

func waitForBufferContains(t *testing.T, buf *syncBuffer, substr string, timeout time.Duration) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if strings.Contains(buf.String(), substr) {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for buffer to contain %q\ngot: %q", substr, buf.String())
}

type ptyCommand struct {
	cmd       *exec.Cmd
	master    *os.File
	buf       *syncBuffer
	drainDone chan struct{}
}

func startPTYCommand(t *testing.T, ctx context.Context, dir string, env []string, columns uint16, args ...string) *ptyCommand {
	t.Helper()
	master, slave, err := testutil.OpenPTYWithWidth(columns)
	if err != nil {
		t.Fatal(err)
	}
	buf := &syncBuffer{}
	drainDone := make(chan struct{})
	go func() {
		defer close(drainDone)
		tmp := make([]byte, 4096)
		for {
			n, readErr := master.Read(tmp)
			if n > 0 {
				_, _ = buf.Write(tmp[:n])
			}
			if readErr != nil {
				return
			}
		}
	}()

	cmd := exec.CommandContext(ctx, testExecutable(t), args...)
	cmd.Dir = dir
	cmd.Env = env
	cmd.Stdin = slave
	cmd.Stdout = slave
	cmd.Stderr = slave
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true, Setctty: true, Ctty: 0}

	if err := cmd.Start(); err != nil {
		testutil.ClosePTY(master, slave)
		<-drainDone
		t.Fatal(err)
	}
	// Close parent's copy of the slave so master reaches EOF/EIO as soon as the
	// child (and any process keeping the PTY open) exits.
	_ = slave.Close()

	t.Cleanup(func() {
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		_ = master.Close()
		<-drainDone
	})

	return &ptyCommand{
		cmd:       cmd,
		master:    master,
		buf:       buf,
		drainDone: drainDone,
	}
}

func (p *ptyCommand) waitDrain(t *testing.T, timeout time.Duration, message string) {
	t.Helper()
	select {
	case <-p.drainDone:
	case <-time.After(timeout):
		t.Fatal(message)
	}
}

func (p *ptyCommand) output() string {
	return strings.ReplaceAll(p.buf.String(), "\r\n", "\n")
}

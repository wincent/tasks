package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/cli"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

func runParallelPiHelper() {
	taskID := ""
	if len(os.Args) > 0 {
		fields := strings.Fields(os.Args[len(os.Args)-1])
		if len(fields) >= 2 && fields[0] == "Read" {
			taskID = fields[1]
		}
	}
	fmt.Fprintf(os.Stderr, "pi-parallel-stderr-%s\n", taskID)
	fmt.Println(`{"type":"tool_execution_start","toolName":"parallel-tool"}`)

	if startedDir := os.Getenv("TASK_TEST_PI_STARTED_DIR"); startedDir != "" {
		name := taskID
		if name == "" {
			name = strconv.Itoa(os.Getpid())
		}
		tmp := filepath.Join(startedDir, name+".tmp")
		dst := filepath.Join(startedDir, name)
		if err := os.WriteFile(tmp, []byte(strconv.Itoa(os.Getpid())), 0600); err != nil {
			panic(err)
		}
		if err := os.Rename(tmp, dst); err != nil {
			panic(err)
		}
	}

	if gateDir := os.Getenv("TASK_TEST_PI_GATE_DIR"); gateDir != "" && taskID != "" {
		gate := filepath.Join(gateDir, taskID+".fifo")
		signals := make(chan os.Signal, 1)
		signal.Notify(signals, os.Interrupt, syscall.SIGTERM)
		done := make(chan struct{})
		go func() {
			if f, err := os.Open(gate); err == nil {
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
	fmt.Fprintf(os.Stderr, "pi-parallel-done-%s\n", taskID)
	fmt.Println(`{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Parallel task complete."}]}}`)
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

func TestExecutableParallelForegroundConcurrentLogsAndOSC7501(t *testing.T) {
	t.Parallel()
	root, paths := seedRepo(t)
	if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
		t.Fatal(err)
	}
	var createOut bytes.Buffer
	for _, title := range []string{"Parallel one", "Parallel two", "Unrelated blocked"} {
		if err := cli.Run(context.Background(), root, []string{"create", title, "--body", "fixture"}, cli.IO{In: strings.NewReader(""), Out: &createOut, Err: &createOut}); err != nil {
			t.Fatal(err)
		}
	}

	// Mark task 3 as holding an unrelated run lock so we confirm the scoped watch hides it.
	stateDir := filepath.Join(paths.CommonDir, "tasks")
	if err := os.MkdirAll(stateDir, 0700); err != nil {
		t.Fatal(err)
	}
	lock3, err := state.TryLock(filepath.Join(stateDir, "run-3.lock"))
	if err != nil {
		t.Fatal(err)
	}
	defer lock3.Close()

	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	tools := t.TempDir()
	if err := os.Symlink(executable, filepath.Join(tools, "pi")); err != nil {
		t.Fatal(err)
	}
	startedDir := filepath.Join(tools, "started")
	if err := os.MkdirAll(startedDir, 0700); err != nil {
		t.Fatal(err)
	}
	gateDir := filepath.Join(tools, "gates")
	if err := os.MkdirAll(gateDir, 0700); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"EXAMPLE-1", "EXAMPLE-2"} {
		if err := syscall.Mkfifo(filepath.Join(gateDir, id+".fifo"), 0600); err != nil {
			t.Fatal(err)
		}
	}

	master, slave, err := testutil.OpenPTYWithWidth(120)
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

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	env := testutil.EnvWithOverrides(
		nil,
		"TASK_TEST_MAIN_HELPER=1",
		"TASK_TEST_PI_MODE=parallel",
		"TASK_TEST_PI_GATE_DIR="+gateDir,
		"TASK_TEST_PI_STARTED_DIR="+startedDir,
		"PATH="+tools,
		"NO_COLOR=1",
		"TMUX=/tmp/tmux-1000/default,123,0",
		"TERM=tmux-256color",
	)
	cmd := exec.CommandContext(ctx, executable, "run", "--parallel", "1", "2")
	cmd.Dir = root
	cmd.Env = env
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

	// Wait for both real concurrent Pi helpers to reach their gates simultaneously.
	waitForFile(t, filepath.Join(startedDir, "EXAMPLE-1"), 10*time.Second)
	waitForFile(t, filepath.Join(startedDir, "EXAMPLE-2"), 10*time.Second)

	// Confirm both tasks are concurrently active (holding their run locks simultaneously).
	for _, lockName := range []string{"example-1.lock", "run-1.lock", "example-2.lock", "run-2.lock"} {
		lock, lockErr := state.TryLock(filepath.Join(stateDir, lockName))
		if !errors.Is(lockErr, state.ErrBusy) {
			if lock != nil {
				_ = lock.Close()
			}
			t.Fatalf("expected %s to be held while both workers run concurrently; got %v", lockName, lockErr)
		}
	}

	// Wait until the scoped watch view has entered alt-screen and rendered both tasks.
	waitForBufferContains(t, ptyBuf, "\x1b[?1049h\x1b[?25l", 5*time.Second)
	waitForBufferContains(t, ptyBuf, "EXAMPLE-1", 5*time.Second)
	waitForBufferContains(t, ptyBuf, "EXAMPLE-2", 5*time.Second)

	// Release both workers and wait for the foreground command to exit cleanly.
	releaseFIFO(t, filepath.Join(gateDir, "EXAMPLE-1.fifo"))
	releaseFIFO(t, filepath.Join(gateDir, "EXAMPLE-2.fifo"))

	if err := cmd.Wait(); err != nil {
		t.Fatalf("tasks run --parallel 1 2 failed: %v\npty:\n%q", err, ptyBuf.String())
	}
	select {
	case <-drainDone:
	case <-time.After(5 * time.Second):
		t.Fatal("PTY remained open after foreground parallel command exited")
	}

	ptyOut := strings.ReplaceAll(ptyBuf.String(), "\r\n", "\n")
	enterSeq := "\x1b[?1049h\x1b[?25l"
	leaveSeq := "\x1b[?25h\x1b[?1049l"
	enterIdx := strings.Index(ptyOut, enterSeq)
	leaveIdx := strings.Index(ptyOut, leaveSeq)
	if enterIdx < 0 || leaveIdx < 0 || enterIdx >= leaveIdx {
		t.Fatalf("missing or misordered alt-screen escapes: enter=%d leave=%d\n%q", enterIdx, leaveIdx, ptyOut)
	}
	watchBody := ptyOut[enterIdx+len(enterSeq) : leaveIdx]
	afterLeave := ptyOut[leaveIdx+len(leaveSeq):]

	if strings.Contains(ptyOut, "pi-parallel-stderr-") {
		t.Fatalf("worker stderr leaked onto foreground PTY:\n%q", ptyOut)
	}
	if strings.Contains(watchBody, "EXAMPLE-3") || strings.Contains(watchBody, "Unrelated blocked") {
		t.Fatalf("scoped watch leaked unrelated task 3:\n%q", watchBody)
	}
	for _, want := range []string{"EXAMPLE-1  closed  Parallel one", "EXAMPLE-2  closed  Parallel two"} {
		if !strings.Contains(afterLeave, want) {
			t.Fatalf("final summary missing %q:\n%q", want, afterLeave)
		}
	}
	testutil.AssertOSC7501States(t, ptyOut, "working", "done")

	// Verify per-task run-<N>.log permissions and isolated stderr output.
	for _, n := range []int{1, 2} {
		logPath := filepath.Join(stateDir, fmt.Sprintf("run-%d.log", n))
		info, statErr := os.Lstat(logPath)
		if statErr != nil {
			t.Fatalf("stat %s: %v", logPath, statErr)
		}
		if info.Mode().Perm() != 0600 {
			t.Fatalf("%s perm = %04o, want 0600", logPath, info.Mode().Perm())
		}
		content := string(testutil.ReadFile(t, logPath))
		wantStart := fmt.Sprintf("pi-parallel-stderr-EXAMPLE-%d\n", n)
		wantDone := fmt.Sprintf("pi-parallel-done-EXAMPLE-%d\n", n)
		other := fmt.Sprintf("pi-parallel-stderr-EXAMPLE-%d\n", 3-n)
		if !strings.Contains(content, wantStart) || !strings.Contains(content, wantDone) {
			t.Fatalf("%s missing expected task %d stderr:\n%s", logPath, n, content)
		}
		if strings.Contains(content, other) {
			t.Fatalf("%s leaked other task stderr %q:\n%s", logPath, other, content)
		}
	}
}

func TestExecutableParallelForegroundInterruptNoOrphansAndClear(t *testing.T) {
	t.Parallel()
	root, paths := seedRepo(t)
	if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
		t.Fatal(err)
	}
	var createOut bytes.Buffer
	for _, title := range []string{"Interrupt one", "Interrupt two"} {
		if err := cli.Run(context.Background(), root, []string{"create", title, "--body", "fixture"}, cli.IO{In: strings.NewReader(""), Out: &createOut, Err: &createOut}); err != nil {
			t.Fatal(err)
		}
	}

	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	tools := t.TempDir()
	if err := os.Symlink(executable, filepath.Join(tools, "pi")); err != nil {
		t.Fatal(err)
	}
	startedDir := filepath.Join(tools, "started")
	if err := os.MkdirAll(startedDir, 0700); err != nil {
		t.Fatal(err)
	}
	gateDir := filepath.Join(tools, "gates")
	if err := os.MkdirAll(gateDir, 0700); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"EXAMPLE-1", "EXAMPLE-2"} {
		if err := syscall.Mkfifo(filepath.Join(gateDir, id+".fifo"), 0600); err != nil {
			t.Fatal(err)
		}
	}

	master, slave, err := testutil.OpenPTYWithWidth(120)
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

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	env := testutil.EnvWithOverrides(
		nil,
		"TASK_TEST_MAIN_HELPER=1",
		"TASK_TEST_PI_MODE=parallel",
		"TASK_TEST_PI_GATE_DIR="+gateDir,
		"TASK_TEST_PI_STARTED_DIR="+startedDir,
		"PATH="+tools,
		"NO_COLOR=1",
		"TMUX=/tmp/tmux-1000/default,123,0",
		"TERM=tmux-256color",
	)
	cmd := exec.CommandContext(ctx, executable, "run", "--parallel", "1", "2")
	cmd.Dir = root
	cmd.Env = env
	cmd.Stdin = slave
	cmd.Stdout = slave
	cmd.Stderr = slave
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true, Setctty: true, Ctty: 0}

	if err := cmd.Start(); err != nil {
		testutil.ClosePTY(master, slave)
		t.Fatal(err)
	}
	_ = slave.Close()

	var piPIDs []int
	defer func() {
		for _, pid := range piPIDs {
			if pid > 0 {
				_ = syscall.Kill(-pid, syscall.SIGKILL)
			}
		}
		if cmd.Process != nil {
			_ = cmd.Process.Kill()
		}
		_ = master.Close()
		<-drainDone
	}()

	for _, id := range []string{"EXAMPLE-1", "EXAMPLE-2"} {
		pidText := strings.TrimSpace(waitForFile(t, filepath.Join(startedDir, id), 10*time.Second))
		pid, convErr := strconv.Atoi(pidText)
		if convErr != nil || pid <= 0 {
			t.Fatalf("invalid Pi PID %q for %s", pidText, id)
		}
		piPIDs = append(piPIDs, pid)
	}
	waitForBufferContains(t, ptyBuf, "\x1b[?1049h\x1b[?25l", 5*time.Second)

	// Send SIGINT (Ctrl-C) to the foreground tasks process.
	if err := cmd.Process.Signal(syscall.SIGINT); err != nil {
		t.Fatal(err)
	}
	waitErr := cmd.Wait()
	if waitErr == nil {
		t.Fatalf("expected SIGINT exit; pty:\n%q", ptyBuf.String())
	}
	status := cmd.ProcessState.Sys().(syscall.WaitStatus)
	if !status.Signaled() || status.Signal() != syscall.SIGINT {
		t.Fatalf("status = %v, want SIGINT; pty:\n%q", status, ptyBuf.String())
	}
	select {
	case <-drainDone:
	case <-time.After(5 * time.Second):
		t.Fatal("PTY remained open after SIGINT exit")
	}

	ptyOut := strings.ReplaceAll(ptyBuf.String(), "\r\n", "\n")
	enterIdx := strings.Index(ptyOut, "\x1b[?1049h\x1b[?25l")
	leaveIdx := strings.Index(ptyOut, "\x1b[?25h\x1b[?1049l")
	if enterIdx < 0 || leaveIdx < 0 || enterIdx >= leaveIdx {
		t.Fatalf("alt-screen not cleanly exited on SIGINT: enter=%d leave=%d\n%q", enterIdx, leaveIdx, ptyOut)
	}
	testutil.AssertOSC7501States(t, ptyOut, "working", "clear")

	// Confirm zero orphaned Pi processes or held locks remain.
	for _, pid := range piPIDs {
		if probe := syscall.Kill(pid, 0); !errors.Is(probe, syscall.ESRCH) {
			t.Fatalf("orphan Pi process %d survived SIGINT (probe=%v)", pid, probe)
		}
	}
	piPIDs = nil

	stateDir := filepath.Join(paths.CommonDir, "tasks")
	for _, lockName := range []string{"example-1.lock", "run-1.lock", "example-2.lock", "run-2.lock"} {
		lock, lockErr := state.TryLock(filepath.Join(stateDir, lockName))
		if lockErr != nil {
			t.Fatalf("orphan still holds %s after SIGINT: %v", lockName, lockErr)
		}
		_ = lock.Close()
	}
}

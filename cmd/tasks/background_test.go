package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/cli"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

func runBackgroundPiHelper() {
	var sessionPath string
	for i := 1; i+1 < len(os.Args); i++ {
		if os.Args[i] == "--session" {
			sessionPath = os.Args[i+1]
			break
		}
	}
	fmt.Fprintln(os.Stderr, "pi-background-stderr")
	fmt.Println(`{"type":"tool_execution_start","toolName":"bg-tool"}`)
	if sessionPath != "" {
		f, err := os.OpenFile(sessionPath, os.O_APPEND|os.O_WRONLY, 0600)
		if err != nil {
			panic(err)
		}
		_, err = f.WriteString(`{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"background-tail-ready"}]}}` + "\n")
		closeErr := f.Close()
		if err != nil || closeErr != nil {
			panic(fmt.Sprintf("append session: %v %v", err, closeErr))
		}
	}
	if startedPath := os.Getenv("TASK_TEST_PI_STARTED"); startedPath != "" {
		if err := os.WriteFile(startedPath, []byte(strconv.Itoa(os.Getpid())), 0600); err != nil {
			panic(err)
		}
	}
	if gate := os.Getenv("TASK_TEST_PI_GATE_FIFO"); gate != "" {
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
	fmt.Fprintln(os.Stderr, "survived-pty-close")
	fmt.Println(`{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Background task complete."}]}}`)
}

func parseFieldValue(output, key string) string {
	prefix := key + ": "
	for _, line := range strings.Split(output, "\n") {
		if value, ok := strings.CutPrefix(strings.TrimSpace(line), prefix); ok {
			return value
		}
	}
	return ""
}

func releaseFIFO(t *testing.T, path string) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for {
		f, err := os.OpenFile(path, os.O_WRONLY|syscall.O_NONBLOCK, 0)
		if err == nil {
			_ = f.Close()
			return
		}
		if !errors.Is(err, syscall.ENXIO) || time.Now().After(deadline) {
			t.Fatalf("open gate FIFO %s: %v", path, err)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

func waitForFile(t *testing.T, path string, timeout time.Duration) string {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		data, err := os.ReadFile(path)
		if err == nil && len(data) > 0 {
			return string(data)
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s", path)
	return ""
}

func waitForLockRelease(t *testing.T, path string, timeout time.Duration) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		lock, err := state.TryLock(path)
		if err == nil {
			_ = lock.Close()
			return
		}
		if !errors.Is(err, state.ErrBusy) {
			t.Fatalf("TryLock(%s): %v", path, err)
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for lock %s to be released", path)
}

func TestExecutableBackgroundDetachmentSurvivalLoggingAndVisibility(t *testing.T) {
	t.Parallel()
	root, paths := seedRepo(t)
	if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
		t.Fatal(err)
	}
	var createOut bytes.Buffer
	if err := cli.Run(context.Background(), root, []string{"create", "Background task", "--body", "fixture"}, cli.IO{In: strings.NewReader(""), Out: &createOut, Err: &createOut}); err != nil {
		t.Fatal(err)
	}

	// Pre-populate run-1.log to confirm it is truncated per run.
	stateDir := filepath.Join(paths.CommonDir, "tasks")
	if err := os.MkdirAll(stateDir, 0700); err != nil {
		t.Fatal(err)
	}
	logPath := filepath.Join(stateDir, "run-1.log")
	if err := os.WriteFile(logPath, []byte("stale log content\n"), 0600); err != nil {
		t.Fatal(err)
	}

	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	tools := t.TempDir()
	if err := os.Symlink(executable, filepath.Join(tools, "pi")); err != nil {
		t.Fatal(err)
	}
	gateFIFO := filepath.Join(tools, "pi-gate.fifo")
	if err := syscall.Mkfifo(gateFIFO, 0600); err != nil {
		t.Fatal(err)
	}
	startedPath := filepath.Join(tools, "pi-started")

	master, slave, err := testutil.OpenPTYWithWidth(120)
	if err != nil {
		t.Fatal(err)
	}
	var ptyBuf bytes.Buffer
	drainDone := make(chan struct{})
	go func() {
		defer close(drainDone)
		tmp := make([]byte, 4096)
		for {
			n, readErr := master.Read(tmp)
			if n > 0 {
				ptyBuf.Write(tmp[:n])
			}
			if readErr != nil {
				return
			}
		}
	}()

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	env := testutil.EnvWithOverrides(
		nil,
		"TASK_TEST_MAIN_HELPER=1",
		"TASK_TEST_PI_MODE=background",
		"TASK_TEST_PI_GATE_FIFO="+gateFIFO,
		"TASK_TEST_PI_STARTED="+startedPath,
		"PATH="+tools,
		"NO_COLOR=1",
		"TMUX=/tmp/tmux-1000/default,123,0",
		"TERM=tmux-256color",
	)
	cmd := exec.CommandContext(ctx, executable, "run", "--background", "1")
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
	parentPID := cmd.Process.Pid
	// Close parent's copy of the slave so master reaches EOF/EIO as soon as the
	// foreground launcher exits, proving the detached worker kept no PTY fd.
	_ = slave.Close()

	var workerPID int
	defer func() {
		if workerPID > 0 {
			_ = syscall.Kill(-workerPID, syscall.SIGKILL)
		}
		_ = master.Close()
		<-drainDone
	}()

	if err := cmd.Wait(); err != nil {
		_ = master.Close()
		<-drainDone
		t.Fatalf("tasks run --background 1 failed: %v\npty output:\n%s", err, ptyBuf.String())
	}

	// Wait for the PTY master reader to observe EOF/EIO without us closing master:
	// this verifies the detached worker and Pi do not hold the parent PTY open.
	select {
	case <-drainDone:
	case <-time.After(5 * time.Second):
		t.Fatal("parent PTY remained open after foreground launcher exited")
	}
	_ = master.Close()

	ptyOut := strings.ReplaceAll(ptyBuf.String(), "\r\n", "\n")
	testutil.AssertOSC7501States(t, ptyOut)
	if strings.Contains(ptyOut, "pi-background-stderr") || strings.Contains(ptyOut, "bg-tool") {
		t.Fatalf("detached output leaked onto parent PTY:\n%q", ptyOut)
	}
	for _, want := range []string{
		"EXAMPLE-1: Background task",
		"Topic: main",
		"Checkout: ",
		"Session: ",
		"Log: " + logPath,
		"PID: ",
	} {
		if !strings.Contains(ptyOut, want) {
			t.Fatalf("foreground output missing %q:\n%s", want, ptyOut)
		}
	}
	pidText := parseFieldValue(ptyOut, "PID")
	workerPID, err = strconv.Atoi(pidText)
	if err != nil || workerPID <= 0 {
		t.Fatalf("invalid PID %q in output:\n%s", pidText, ptyOut)
	}

	// Verify real detachment via Setsid (worker is its own session & process group leader).
	workerSID, err := testutil.ProcessSessionID(workerPID)
	if err != nil {
		t.Fatalf("getsid(%d): %v", workerPID, err)
	}
	workerPGID, err := syscall.Getpgid(workerPID)
	if err != nil {
		t.Fatalf("getpgid(%d): %v", workerPID, err)
	}
	if workerSID != workerPID || workerPGID != workerPID || workerSID == parentPID {
		t.Fatalf("worker not detached in its own session: pid=%d sid=%d pgid=%d parent=%d", workerPID, workerSID, workerPGID, parentPID)
	}

	// Immediately after foreground exit (no sleep), `tasks status` and `tasks status --json`
	// must observe the active run and worker PID.
	var statusText bytes.Buffer
	if err := cli.Run(context.Background(), root, []string{"status"}, cli.IO{Out: &statusText, Err: &statusText, Env: env}); err != nil {
		t.Fatalf("immediate status failed: %v\n%s", err, statusText.String())
	}
	wantStatusLine := fmt.Sprintf("EXAMPLE-1  active (pid %d)  Background task", workerPID)
	if !strings.Contains(statusText.String(), wantStatusLine) {
		t.Fatalf("immediate status missing %q:\n%s", wantStatusLine, statusText.String())
	}

	var statusJSON bytes.Buffer
	if err := cli.Run(context.Background(), root, []string{"status", "--json"}, cli.IO{Out: &statusJSON, Err: &statusJSON, Env: env}); err != nil {
		t.Fatalf("immediate status --json failed: %v\n%s", err, statusJSON.String())
	}
	var report struct {
		Tasks []struct {
			Number int    `json:"number"`
			Status string `json:"status"`
			PID    int    `json:"pid"`
		} `json:"tasks"`
	}
	if err := json.Unmarshal(statusJSON.Bytes(), &report); err != nil {
		t.Fatalf("unmarshal status json: %v\n%s", err, statusJSON.String())
	}
	if len(report.Tasks) != 1 || report.Tasks[0].Number != 1 || report.Tasks[0].Status != "active" || report.Tasks[0].PID != workerPID {
		t.Fatalf("unexpected immediate status json: %+v", report.Tasks)
	}

	// Send SIGHUP to the parent's process group (in addition to closing the PTY above)
	// and wait for Pi to start, proving the detached worker survives both.
	_ = syscall.Kill(-parentPID, syscall.SIGHUP)
	waitForFile(t, startedPath, 5*time.Second)

	// Immediately verify `tasks tail` (inferring the single active task) reads the live session.
	tailCtx, tailCancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer tailCancel()
	tailCmd := exec.CommandContext(tailCtx, executable, "tail")
	tailCmd.Dir = root
	tailCmd.Env = env
	tailStdout, err := tailCmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var tailErr bytes.Buffer
	tailCmd.Stderr = &tailErr
	if err := tailCmd.Start(); err != nil {
		t.Fatal(err)
	}
	scanner := bufio.NewScanner(tailStdout)
	sawTailLine := false
	for scanner.Scan() {
		if strings.Contains(scanner.Text(), "background-tail-ready") {
			sawTailLine = true
			tailCancel()
			break
		}
	}
	_ = tailCmd.Wait()
	if !sawTailLine {
		t.Fatalf("tasks tail did not observe background session output; stderr:\n%s", tailErr.String())
	}

	// Confirm the detached worker is still alive after PTY close and SIGHUP, then release Pi.
	if err := syscall.Kill(workerPID, 0); err != nil {
		t.Fatalf("detached worker did not survive PTY close / SIGHUP: %v", err)
	}
	releaseFIFO(t, gateFIFO)

	// Wait for the background worker to finish and release the task lock.
	waitForLockRelease(t, filepath.Join(stateDir, "example-1.lock"), 10*time.Second)
	workerPID = 0

	// Verify run-1.log permissions, truncation, and captured stderr.
	logInfo, err := os.Lstat(logPath)
	if err != nil {
		t.Fatalf("stat %s: %v", logPath, err)
	}
	if perm := logInfo.Mode().Perm(); perm != 0600 {
		t.Fatalf("run-1.log permissions = %04o, want 0600", perm)
	}
	logBytes, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatal(err)
	}
	logText := string(logBytes)
	if strings.Contains(logText, "stale log content") {
		t.Fatalf("run-1.log was not truncated:\n%s", logText)
	}
	if !strings.Contains(logText, "pi-background-stderr") || !strings.Contains(logText, "survived-pty-close") {
		t.Fatalf("run-1.log missing expected Pi stderr:\n%s", logText)
	}

	// Verify claim-1.json cleared pid and status has no active tasks.
	var postStatus bytes.Buffer
	if err := cli.Run(context.Background(), root, []string{"status", "--json"}, cli.IO{Out: &postStatus, Err: &postStatus, Env: env}); err != nil {
		t.Fatal(err)
	}
	if strings.Contains(postStatus.String(), `"pid"`) || strings.Contains(postStatus.String(), `"active"`) {
		t.Fatalf("post-completion status still shows active/pid:\n%s", postStatus.String())
	}
}

func TestExecutableBackgroundStartupFailureAndInterruption(t *testing.T) {
	t.Parallel()

	t.Run("startup failure before handoff writes to stderr and preserves log on ErrBusy", func(t *testing.T) {
		t.Parallel()
		root, paths := seedRepo(t)
		if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
			t.Fatal(err)
		}
		var out bytes.Buffer
		if err := cli.Run(context.Background(), root, []string{"create", "Busy task", "--body", "fixture"}, cli.IO{In: strings.NewReader(""), Out: &out, Err: &out}); err != nil {
			t.Fatal(err)
		}

		stateDir := filepath.Join(paths.CommonDir, "tasks")
		if err := os.MkdirAll(stateDir, 0700); err != nil {
			t.Fatal(err)
		}
		lock, err := state.TryLock(filepath.Join(stateDir, "example-1.lock"))
		if err != nil {
			t.Fatal(err)
		}
		defer lock.Close()
		logPath := filepath.Join(stateDir, "run-1.log")
		if err := os.WriteFile(logPath, []byte("running worker log\n"), 0600); err != nil {
			t.Fatal(err)
		}

		executable, err := os.Executable()
		if err != nil {
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, executable, "run", "--background", "1")
		cmd.Dir = root
		cmd.Env = testutil.EnvWithOverrides(nil, "TASK_TEST_MAIN_HELPER=1")
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err = cmd.Run()
		if err == nil {
			t.Fatalf("expected startup failure; stdout=%q stderr=%q", stdout.String(), stderr.String())
		}
		if stdout.Len() != 0 {
			t.Fatalf("unexpected stdout on startup failure: %q", stdout.String())
		}
		if !strings.Contains(stderr.String(), "EXAMPLE-1 already has a running agent or task operation") {
			t.Fatalf("stderr = %q, want busy error", stderr.String())
		}
		var exitErr *exec.ExitError
		if !errors.As(err, &exitErr) || exitErr.ExitCode() != 1 {
			t.Fatalf("exit error = %v, want exit code 1", err)
		}
		if got, err := os.ReadFile(logPath); err != nil || string(got) != "running worker log\n" {
			t.Fatalf("busy run modified existing run-1.log: %q, %v", got, err)
		}
	})

	t.Run("interrupt during startup handshake sends SIGTERM to child and leaves no orphan", func(t *testing.T) {
		t.Parallel()
		root, paths := seedRepo(t)
		if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
			t.Fatal(err)
		}
		var out bytes.Buffer
		if err := cli.Run(context.Background(), root, []string{"create", "Interrupted startup", "--body", "fixture"}, cli.IO{In: strings.NewReader(""), Out: &out, Err: &out}); err != nil {
			t.Fatal(err)
		}

		executable, err := os.Executable()
		if err != nil {
			t.Fatal(err)
		}
		tools := t.TempDir()
		if err := os.Symlink(executable, filepath.Join(tools, "pi")); err != nil {
			t.Fatal(err)
		}
		hooksDir := filepath.Join(paths.CommonDir, "hooks")
		if err := os.MkdirAll(hooksDir, 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(executable, filepath.Join(hooksDir, "post-checkout")); err != nil {
			t.Fatal(err)
		}
		hookReady := filepath.Join(tools, "hook-ready")
		hookGate := filepath.Join(tools, "hook-gate.fifo")
		if err := syscall.Mkfifo(hookGate, 0600); err != nil {
			t.Fatal(err)
		}

		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, executable, "run", "--background", "1")
		cmd.Dir = root
		cmd.Env = testutil.EnvWithOverrides(
			nil,
			"TASK_TEST_MAIN_HELPER=1",
			"TASK_TEST_PI_MODE=background",
			"TASK_TEST_HOOK_READY="+hookReady,
			"TASK_TEST_HOOK_GATE_FIFO="+hookGate,
			"PATH="+tools,
		)
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		defer func() {
			_ = cmd.Process.Kill()
		}()

		// Wait until the detached child is mid-startup inside post-checkout (before handoff).
		waitForFile(t, hookReady, 5*time.Second)

		if err := cmd.Process.Signal(syscall.SIGTERM); err != nil {
			t.Fatal(err)
		}
		err = cmd.Wait()
		if err == nil {
			t.Fatalf("expected signal exit; stdout=%q stderr=%q", stdout.String(), stderr.String())
		}
		status := cmd.ProcessState.Sys().(syscall.WaitStatus)
		if !status.Signaled() || status.Signal() != syscall.SIGTERM {
			t.Fatalf("status = %v, want SIGTERM; stderr=%q", status, stderr.String())
		}
		if stdout.Len() != 0 {
			t.Fatalf("unexpected stdout on interrupted handoff: %q", stdout.String())
		}

		// No orphan child may still hold task or run locks.
		stateDir := filepath.Join(paths.CommonDir, "tasks")
		for _, lockPath := range []string{
			filepath.Join(stateDir, "example-1.lock"),
			filepath.Join(stateDir, "run-1.lock"),
		} {
			lock, err := state.TryLock(lockPath)
			if err != nil {
				t.Fatalf("orphan still holds %s after interrupted handshake: %v", lockPath, err)
			}
			_ = lock.Close()
		}
	})
}

func TestExecutableGoBackgroundAndParallelPartialFailure(t *testing.T) {
	t.Parallel()

	t.Run("go --background", func(t *testing.T) {
		t.Parallel()
		root, paths := seedRepo(t)
		if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
			t.Fatal(err)
		}
		executable, err := os.Executable()
		if err != nil {
			t.Fatal(err)
		}
		tools := t.TempDir()
		if err := os.Symlink(executable, filepath.Join(tools, "pi")); err != nil {
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, executable, "go", "--background", "Created in background")
		cmd.Dir = root
		cmd.Env = testutil.EnvWithOverrides(nil, "TASK_TEST_MAIN_HELPER=1", "TASK_TEST_PI_MODE=background", "PATH="+tools)
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		if err := cmd.Run(); err != nil {
			t.Fatalf("tasks go --background failed: %v\nstdout:\n%s\nstderr:\n%s", err, stdout.String(), stderr.String())
		}
		if stderr.Len() != 0 {
			t.Fatalf("unexpected stderr: %q", stderr.String())
		}
		if !strings.Contains(stdout.String(), "EXAMPLE-1 Created in background.md\n") || !strings.Contains(stdout.String(), "PID: ") {
			t.Fatalf("unexpected stdout:\n%s", stdout.String())
		}
		stateDir := filepath.Join(paths.CommonDir, "tasks")
		waitForLockRelease(t, filepath.Join(stateDir, "example-1.lock"), 10*time.Second)

		logPath := filepath.Join(stateDir, "run-1.log")
		if info, err := os.Lstat(logPath); err != nil || info.Mode().Perm() != 0600 {
			t.Fatalf("run-1.log stat = %v, %v", info, err)
		}
	})

	t.Run("parallel partial failure keeps healthy worker running", func(t *testing.T) {
		t.Parallel()
		root, paths := seedRepo(t)
		if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("/tasks/\n/.agent-worktrees/\n"), 0600); err != nil {
			t.Fatal(err)
		}
		var out bytes.Buffer
		if err := cli.Run(context.Background(), root, []string{"create", "Healthy", "--body", "1"}, cli.IO{In: strings.NewReader(""), Out: &out, Err: &out}); err != nil {
			t.Fatal(err)
		}
		if err := cli.Run(context.Background(), root, []string{"create", "Busy", "--body", "2"}, cli.IO{In: strings.NewReader(""), Out: &out, Err: &out}); err != nil {
			t.Fatal(err)
		}
		stateDir := filepath.Join(paths.CommonDir, "tasks")
		if err := os.MkdirAll(stateDir, 0700); err != nil {
			t.Fatal(err)
		}
		lock2, err := state.TryLock(filepath.Join(stateDir, "example-2.lock"))
		if err != nil {
			t.Fatal(err)
		}
		defer lock2.Close()

		executable, err := os.Executable()
		if err != nil {
			t.Fatal(err)
		}
		tools := t.TempDir()
		if err := os.Symlink(executable, filepath.Join(tools, "pi")); err != nil {
			t.Fatal(err)
		}
		gateFIFO := filepath.Join(tools, "gate.fifo")
		if err := syscall.Mkfifo(gateFIFO, 0600); err != nil {
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		cmd := exec.CommandContext(ctx, executable, "run", "--background", "--parallel", "1", "2")
		cmd.Dir = root
		cmd.Env = testutil.EnvWithOverrides(nil, "TASK_TEST_MAIN_HELPER=1", "TASK_TEST_PI_MODE=background", "TASK_TEST_PI_GATE_FIFO="+gateFIFO, "PATH="+tools)
		var stdout, stderr bytes.Buffer
		cmd.Stdout = &stdout
		cmd.Stderr = &stderr
		err = cmd.Run()
		if err == nil {
			t.Fatalf("expected non-zero exit for partial parallel failure; stdout=%q", stdout.String())
		}
		pid1, convErr := strconv.Atoi(parseFieldValue(stdout.String(), "PID"))
		if convErr != nil || pid1 <= 0 {
			t.Fatalf("missing healthy task 1 PID in stdout:\n%s\nstderr:\n%s", stdout.String(), stderr.String())
		}
		defer func() {
			if pid1 > 0 {
				_ = syscall.Kill(-pid1, syscall.SIGKILL)
			}
		}()
		if !strings.Contains(stdout.String(), "EXAMPLE-1: Healthy") {
			t.Fatalf("stdout missing launched task 1:\n%s", stdout.String())
		}
		if !strings.Contains(stderr.String(), "EXAMPLE-2 already has a running agent or task operation") {
			t.Fatalf("stderr missing task 2 busy error:\n%s", stderr.String())
		}
		// Healthy worker 1 is still running!
		if err := syscall.Kill(pid1, 0); err != nil {
			t.Fatalf("healthy worker 1 did not stay alive: %v", err)
		}
		releaseFIFO(t, gateFIFO)
		waitForLockRelease(t, filepath.Join(stateDir, "example-1.lock"), 10*time.Second)
		pid1 = 0
	})
}

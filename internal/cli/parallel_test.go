package cli

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

type stubParallelWorker struct {
	launch     detachedLaunch
	done       chan struct{}
	once       sync.Once
	mu         sync.Mutex
	waitErr    error
	terminated bool
	termGrace  time.Duration
	onTerm     func()
}

func newStubParallelWorker(launch detachedLaunch) *stubParallelWorker {
	return &stubParallelWorker{
		launch: launch,
		done:   make(chan struct{}),
	}
}

func newImmediateParallelWorker(launch detachedLaunch, err error) *stubParallelWorker {
	w := newStubParallelWorker(launch)
	w.finish(err)
	return w
}

func (w *stubParallelWorker) finish(err error) {
	w.once.Do(func() {
		w.mu.Lock()
		w.waitErr = err
		w.mu.Unlock()
		close(w.done)
	})
}

func (w *stubParallelWorker) Launch() detachedLaunch {
	return w.launch
}

func (w *stubParallelWorker) Wait() error {
	<-w.done
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.waitErr
}

func (w *stubParallelWorker) Terminate(grace time.Duration) error {
	w.mu.Lock()
	w.terminated = true
	w.termGrace = grace
	onTerm := w.onTerm
	w.mu.Unlock()
	if onTerm != nil {
		onTerm()
	}
	w.finish(&exitError{Code: 143, Err: errors.New("terminated")})
	return w.Wait()
}

func (w *stubParallelWorker) wasTerminated() bool {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.terminated
}

func TestParallelForegroundSuccessAndNoMerge(t *testing.T) {
	t.Parallel()

	t.Run("concurrent multi-task success in CLI order", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "First", "--body", "1")
		run(t, wf.root, "create", "Second", "--body", "2")
		run(t, wf.root, "create", "Third", "--body", "3")

		var arrived atomic.Int32
		allStarted := make(chan struct{})
		var out, errBuf bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "3", "EXAMPLE-1", "2"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				if arrived.Add(1) == 3 {
					close(allStarted)
				}
				select {
				case <-allStarted:
				case <-time.After(5 * time.Second):
					return nil, errors.New("workers were not launched concurrently")
				}
				n, convErr := strconv.Atoi(req.Args[len(req.Args)-1])
				if convErr != nil {
					return nil, convErr
				}
				status := "merged"
				if n == 2 {
					status = "closed"
				}
				if setErr := setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", n, status, ""); setErr != nil {
					return nil, setErr
				}
				return newImmediateParallelWorker(detachedLaunch{
					TaskID: fmt.Sprintf("EXAMPLE-%d", n),
					Log:    fmt.Sprintf("/log/run-%d.log", n),
					PID:    7000 + n,
				}, nil), nil
			},
		})
		if err != nil {
			t.Fatalf("run --parallel failed: %v\nstderr: %s", err, errBuf.String())
		}
		if errBuf.Len() != 0 {
			t.Fatalf("unexpected stderr: %q", errBuf.String())
		}
		got := out.String()
		if strings.Contains(got, watchEnter) || strings.Contains(got, watchLeave) {
			t.Fatalf("non-TTY output contained alt-screen escapes: %q", got)
		}
		want := "EXAMPLE-3  merged  Third\nEXAMPLE-1  merged  First\nEXAMPLE-2  closed  Second\n"
		if got != want {
			t.Fatalf("stdout =\n%q\nwant:\n%q", got, want)
		}
	})

	t.Run("--no-merge forwarded and tasks report done", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Alpha", "--body", "1")
		run(t, wf.root, "create", "Beta", "--body", "2")

		var mu sync.Mutex
		var seenArgs [][]string
		var out, errBuf bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "--no-merge", "1", "2"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				mu.Lock()
				seenArgs = append(seenArgs, req.Args)
				mu.Unlock()
				n, _ := strconv.Atoi(req.Args[len(req.Args)-1])
				if setErr := setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", n, "done", ""); setErr != nil {
					return nil, setErr
				}
				return newImmediateParallelWorker(detachedLaunch{
					TaskID: fmt.Sprintf("EXAMPLE-%d", n),
					Log:    fmt.Sprintf("/log/run-%d.log", n),
					PID:    7100 + n,
				}, nil), nil
			},
		})
		if err != nil {
			t.Fatalf("run --parallel --no-merge failed: %v", err)
		}
		if len(seenArgs) != 2 {
			t.Fatalf("got %d launches, want 2", len(seenArgs))
		}
		for _, args := range seenArgs {
			if !slices.Contains(args, "--no-merge") {
				t.Fatalf("worker args missing --no-merge: %q", args)
			}
		}
		want := "EXAMPLE-1  done  Alpha\nEXAMPLE-2  done  Beta\n"
		if out.String() != want {
			t.Fatalf("stdout =\n%q\nwant:\n%q", out.String(), want)
		}
	})
}

func TestParallelForegroundPartialAndAllStartupFailure(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	t.Run("partial startup failure monitors healthy workers and exits non-zero with error status", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "First", "--body", "1")
		run(t, wf.root, "create", "Busy", "--body", "2")
		run(t, wf.root, "create", "Third", "--body", "3")

		w1 := newStubParallelWorker(detachedLaunch{TaskID: "EXAMPLE-1", Title: "First", Log: "/log/run-1.log", PID: 8001})
		w3 := newStubParallelWorker(detachedLaunch{TaskID: "EXAMPLE-3", Title: "Third", Log: "/log/run-3.log", PID: 8003})
		var waited atomic.Int32

		slave, readOut := testutil.CapturePTY(t, 120)
		var errBuf bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1")

		go func() {
			// Complete healthy workers asynchronously after startup.
			_ = setResult(context.Background(), wf.repo, store.Prefix("EXAMPLE"), "main", 1, "merged", "")
			waited.Add(1)
			w1.finish(nil)
			_ = setResult(context.Background(), wf.repo, store.Prefix("EXAMPLE"), "main", 3, "merged", "")
			waited.Add(1)
			w3.finish(nil)
		}()

		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2", "3"}, IO{
			In:  strings.NewReader(""), // non-TTY stdin so summary is plain while PTY stdout emits OSC 7501
			Out: slave,
			Err: &errBuf,
			Env: env,
			launchParallel: func(_ context.Context, req detachedRequest) (parallelWorker, error) {
				switch req.Args[len(req.Args)-1] {
				case "1":
					return w1, nil
				case "2":
					return nil, &exitError{Code: 1, Err: errors.New("EXAMPLE-2 already has a running agent or task operation")}
				case "3":
					return w3, nil
				default:
					return nil, fmt.Errorf("unexpected args: %q", req.Args)
				}
			},
		})
		gotOut := readOut()
		if err == nil || ExitCode(err) != 1 {
			t.Fatalf("err = %v (code %d), want exit 1", err, ExitCode(err))
		}
		if waited.Load() != 2 {
			t.Fatalf("healthy workers were not waited to completion: waited=%d", waited.Load())
		}
		if !strings.Contains(err.Error(), "EXAMPLE-2 already has a running agent or task operation") {
			t.Fatalf("error missing startup failure detail: %v", err)
		}
		for _, want := range []string{
			"EXAMPLE-1  merged  First",
			"EXAMPLE-2  failed  Busy",
			"  EXAMPLE-2 already has a running agent or task operation",
			"EXAMPLE-3  merged  Third",
		} {
			if !strings.Contains(gotOut, want) {
				t.Fatalf("stdout missing %q:\n%q", want, gotOut)
			}
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("all tasks fail startup exits immediately without entering watch view", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Busy one", "--body", "1")
		run(t, wf.root, "create", "Busy two", "--body", "2")

		slave, readOut := testutil.CapturePTY(t, 120)
		var errBuf bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1")

		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  slave,
			Out: slave,
			Err: &errBuf,
			Env: env,
			launchParallel: func(_ context.Context, req detachedRequest) (parallelWorker, error) {
				n := req.Args[len(req.Args)-1]
				return nil, &exitError{Code: 1, Err: fmt.Errorf("EXAMPLE-%s already has a running agent or task operation", n)}
			},
		})
		gotOut := readOut()
		if err == nil || ExitCode(err) != 1 {
			t.Fatalf("err = %v (code %d), want exit 1", err, ExitCode(err))
		}
		if strings.Contains(gotOut, watchEnter) || strings.Contains(gotOut, watchLeave) {
			t.Fatalf("entered watch view even though all workers failed startup: %q", gotOut)
		}
		if !strings.Contains(err.Error(), "EXAMPLE-1 already has a running agent") || !strings.Contains(err.Error(), "EXAMPLE-2 already has a running agent") {
			t.Fatalf("error missing startup failures: %v", err)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})
}

func TestParallelForegroundWorkerFailureAndBlockedExitCodes(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	t.Run("worker non-zero exit with blocked status preserves exit code and prints log and reason", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Healthy", "--body", "1")
		run(t, wf.root, "create", "Blocked", "--body", "2")

		paths, err := wf.repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		directory := stateDirectory(paths)
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}

		slave, readOut := testutil.CapturePTY(t, 120)
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1")
		err = Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  strings.NewReader(""),
			Out: slave,
			Env: env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				n := req.Args[len(req.Args)-1]
				if n == "1" {
					_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", 1, "merged", "")
					return newImmediateParallelWorker(detachedLaunch{
						TaskID: "EXAMPLE-1",
						Title:  "Healthy",
						Log:    runLogPath(directory, 1),
					}, nil), nil
				}
				_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", 2, "blocked", "")
				_ = writeTaskSession(directory, 2, taskSession{
					Worktree: "/wt/2",
					Reason:   "Needs attention: tests failed",
				})
				return newImmediateParallelWorker(detachedLaunch{
					TaskID: "EXAMPLE-2",
					Title:  "Blocked",
					Log:    runLogPath(directory, 2),
				}, &exitError{Code: 3, Err: errors.New("exit status 3")}), nil
			},
		})
		gotOut := readOut()
		if err == nil || ExitCode(err) != 3 {
			t.Fatalf("err = %v (code %d), want exit 3", err, ExitCode(err))
		}
		for _, want := range []string{
			"EXAMPLE-1  merged  Healthy",
			"EXAMPLE-2  blocked  Blocked",
			"  Log: " + runLogPath(directory, 2),
			"  Needs attention: tests failed",
		} {
			if !strings.Contains(gotOut, want) {
				t.Fatalf("stdout missing %q:\n%q", want, gotOut)
			}
		}
		if strings.Contains(gotOut, runLogPath(directory, 1)) {
			t.Fatalf("stdout should not include log path for succeeded task 1:\n%q", gotOut)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("worker exits 0 but task ended up blocked still exits non-zero and emits error", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Healthy", "--body", "1")
		run(t, wf.root, "create", "Silently blocked", "--body", "2")

		slave, readOut := testutil.CapturePTY(t, 120)
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1")
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  strings.NewReader(""),
			Out: slave,
			Env: env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				n := req.Args[len(req.Args)-1]
				if n == "1" {
					_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", 1, "merged", "")
					return newImmediateParallelWorker(detachedLaunch{TaskID: "EXAMPLE-1", Title: "Healthy", Log: "/log/run-1.log"}, nil), nil
				}
				_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", 2, "blocked", "")
				return newImmediateParallelWorker(detachedLaunch{TaskID: "EXAMPLE-2", Title: "Silently blocked", Log: "/log/run-2.log"}, nil), nil
			},
		})
		gotOut := readOut()
		if err == nil || ExitCode(err) != 1 {
			t.Fatalf("err = %v (code %d), want exit 1", err, ExitCode(err))
		}
		if !strings.Contains(gotOut, "EXAMPLE-2  blocked  Silently blocked") || !strings.Contains(gotOut, "  Log: /log/run-2.log") {
			t.Fatalf("stdout missing blocked details:\n%q", gotOut)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("worker crashes non-zero without setting blocked reports failed with log", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Healthy", "--body", "1")
		run(t, wf.root, "create", "Crashed", "--body", "2")

		var out bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			Out: &out,
			Env: wf.env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				n := req.Args[len(req.Args)-1]
				if n == "1" {
					_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", 1, "merged", "")
					return newImmediateParallelWorker(detachedLaunch{TaskID: "EXAMPLE-1", Title: "Healthy", Log: "/log/run-1.log"}, nil), nil
				}
				return newImmediateParallelWorker(detachedLaunch{TaskID: "EXAMPLE-2", Title: "Crashed", Log: "/log/run-2.log"}, &exitError{Code: 137, Err: errors.New("signal: killed")}), nil
			},
		})
		if err == nil || ExitCode(err) != 137 {
			t.Fatalf("err = %v (code %d), want exit 137", err, ExitCode(err))
		}
		if !strings.Contains(out.String(), "EXAMPLE-2  failed  Crashed\n  Log: /log/run-2.log\n") {
			t.Fatalf("stdout =\n%q", out.String())
		}
	})
}

func TestParallelForegroundScopedWatchView(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	wf := taskWorkflowFixture(t)
	run(t, wf.root, "create", "Launched one", "--body", "1")
	run(t, wf.root, "create", "Launched two", "--body", "2")
	run(t, wf.root, "create", "Unrelated active task", "--body", "3")

	paths, err := wf.repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	directory := stateDirectory(paths)
	if err := os.MkdirAll(directory, 0700); err != nil {
		t.Fatal(err)
	}

	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)

	// Set up an unrelated active task 3 that must NOT appear in the scoped watch view.
	session3 := filepath.Join(t.TempDir(), "s3.jsonl")
	testutil.WriteFile(t, session3, []byte(`{"type":"session","id":"s3","cwd":"/wt/3"}`+"\n"))
	rec3 := taskSession{Worktree: "/wt/3", Branch: "refs/heads/task/example-3-c", SessionFile: session3, StartedAt: t0.Format(time.RFC3339Nano), PID: 9999}
	if err := writeTaskSession(directory, 3, rec3); err != nil {
		t.Fatal(err)
	}
	lock3, err := state.TryLock(runLockPath(directory, 3))
	if err != nil {
		t.Fatal(err)
	}
	defer lock3.Close()

	// Set up active state for launched tasks 1 and 2.
	session1 := filepath.Join(t.TempDir(), "s1.jsonl")
	testutil.WriteFile(t, session1, []byte(`{"type":"session","id":"s1","cwd":"/wt/1"}`+"\n"+
		`{"type":"message","timestamp":"2026-04-01T10:00:05Z","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"go test"}}]}}`+"\n"))
	rec1 := taskSession{Worktree: "/wt/1", Branch: "refs/heads/task/example-1-a", SessionFile: session1, StartedAt: t0.Format(time.RFC3339Nano), PID: 4101}
	if err := writeTaskSession(directory, 1, rec1); err != nil {
		t.Fatal(err)
	}
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if lock1 != nil {
			lock1.Close()
		}
	}()

	session2 := filepath.Join(t.TempDir(), "s2.jsonl")
	testutil.WriteFile(t, session2, []byte(`{"type":"session","id":"s2","cwd":"/wt/2"}`+"\n"))
	rec2 := taskSession{Worktree: "/wt/2", Branch: "refs/heads/task/example-2-b", SessionFile: session2, StartedAt: t0.Format(time.RFC3339Nano), PID: 4102}
	if err := writeTaskSession(directory, 2, rec2); err != nil {
		t.Fatal(err)
	}
	lock2, err := state.TryLock(runLockPath(directory, 2))
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if lock2 != nil {
			lock2.Close()
		}
	}()

	w1 := newStubParallelWorker(detachedLaunch{TaskID: "EXAMPLE-1", Title: "Launched one", Log: runLogPath(directory, 1), PID: 4101})
	w2 := newStubParallelWorker(detachedLaunch{TaskID: "EXAMPLE-2", Title: "Launched two", Log: runLogPath(directory, 2), PID: 4102})

	now := t0.Add(6 * time.Second)
	step := 0
	clock := watchClock{
		now: func() time.Time { return now },
		after: func(d time.Duration) (<-chan time.Time, func()) {
			step++
			ch := make(chan time.Time, 1)
			switch step {
			case 1:
				// Task 1 finishes while task 2 stays active; watch view must stay open and hold working.
				rec1.finishRun(now)
				_ = writeTaskSession(directory, 1, rec1)
				lock1.Close()
				lock1 = nil
				_ = setResult(context.Background(), wf.repo, store.Prefix("EXAMPLE"), "main", 1, "merged", "")
				w1.finish(nil)
				now = now.Add(watchPollInterval)
				ch <- now
			case 2:
				// Task 2 finishes; watch view must exit automatically via opts.done without needing another tick!
				rec2.finishRun(now)
				_ = writeTaskSession(directory, 2, rec2)
				lock2.Close()
				lock2 = nil
				_ = setResult(context.Background(), wf.repo, store.Prefix("EXAMPLE"), "main", 2, "merged", "")
				w2.finish(nil)
				// Leave ch pending so exit MUST happen via workersDone channel!
			}
			return ch, func() {}
		},
	}

	slave, readOut := testutil.CapturePTY(t, 120)
	var errBuf bytes.Buffer
	env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1")
	err = Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
		In:         slave,
		Out:        slave,
		Err:        &errBuf,
		Env:        env,
		watchClock: &clock,
		launchParallel: func(_ context.Context, req detachedRequest) (parallelWorker, error) {
			if req.Args[len(req.Args)-1] == "1" {
				return w1, nil
			}
			return w2, nil
		},
	})
	gotOut := readOut()
	if err != nil {
		t.Fatalf("run --parallel 1 2 failed: %v\nstderr: %s", err, errBuf.String())
	}

	// Verify alt-screen entered and exited cleanly, and summary appears AFTER watchLeave.
	enterIdx := strings.Index(gotOut, watchEnter)
	leaveIdx := strings.Index(gotOut, watchLeave)
	if enterIdx < 0 || leaveIdx < 0 || enterIdx >= leaveIdx {
		t.Fatalf("missing or misordered alt-screen framing: enter=%d leave=%d\n%q", enterIdx, leaveIdx, gotOut)
	}
	watchBody := gotOut[enterIdx+len(watchEnter) : leaveIdx]
	afterLeave := gotOut[leaveIdx+len(watchLeave):]

	for _, want := range []string{
		"EXAMPLE-1  active (6s, pid 4101)  Launched one",
		"EXAMPLE-2  active (6s, pid 4102)  Launched two",
		"Last activity (1.0s): Running bash...",
		"EXAMPLE-1  merged (6s)  Launched one",
	} {
		if !strings.Contains(watchBody, want) {
			t.Fatalf("watch body missing %q:\n%q", want, watchBody)
		}
	}
	if strings.Contains(watchBody, "EXAMPLE-3") || strings.Contains(watchBody, "Unrelated active task") {
		t.Fatalf("scoped watch leaked unrelated task 3:\n%q", watchBody)
	}
	for _, want := range []string{
		"EXAMPLE-1  merged  Launched one",
		"EXAMPLE-2  merged  Launched two",
	} {
		if !strings.Contains(afterLeave, want) {
			t.Fatalf("post-watch summary missing %q:\n%q", want, afterLeave)
		}
	}
	// Single working -> done sequence (never prematurely transitioned to done when task 1 finished).
	testutil.AssertOSC7501States(t, gotOut, "working", "done")
}

func TestParallelForegroundNonTTYAndDumbTermFallback(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	t.Run("non-TTY stdin and stdout", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "1")
		run(t, wf.root, "create", "Two", "--body", "2")

		var out, errBuf bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  strings.NewReader(""),
			Out: &out,
			Err: &errBuf,
			Env: env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				n, _ := strconv.Atoi(req.Args[len(req.Args)-1])
				_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", n, "merged", "")
				return newImmediateParallelWorker(detachedLaunch{TaskID: fmt.Sprintf("EXAMPLE-%d", n)}, nil), nil
			},
		})
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		got := out.String()
		for _, forbidden := range []string{watchEnter, watchLeave, "\x1b[?2026h", "7501;"} {
			if strings.Contains(got, forbidden) {
				t.Fatalf("non-TTY output contained %q:\n%q", forbidden, got)
			}
		}
		if got != "EXAMPLE-1  merged  One\nEXAMPLE-2  merged  Two\n" {
			t.Fatalf("stdout = %q", got)
		}
	})

	t.Run("PTY with TERM=dumb skips alt-screen and OSC 7501", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "1")
		run(t, wf.root, "create", "Two", "--body", "2")

		slave, readOut := testutil.CapturePTY(t, 120)
		var errBuf bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=dumb")
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  slave,
			Out: slave,
			Err: &errBuf,
			Env: env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				n, _ := strconv.Atoi(req.Args[len(req.Args)-1])
				_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", n, "merged", "")
				return newImmediateParallelWorker(detachedLaunch{TaskID: fmt.Sprintf("EXAMPLE-%d", n)}, nil), nil
			},
		})
		got := readOut()
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		for _, forbidden := range []string{watchEnter, watchLeave, "\x1b[?2026h"} {
			if strings.Contains(got, forbidden) {
				t.Fatalf("TERM=dumb output contained %q:\n%q", forbidden, got)
			}
		}
		testutil.AssertOSC7501States(t, got)
		if !strings.Contains(got, "EXAMPLE-1  merged  One") || !strings.Contains(got, "EXAMPLE-2  merged  Two") {
			t.Fatalf("TERM=dumb output missing summary:\n%q", got)
		}
	})
}

func TestParallelForegroundCancellation(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	t.Run("cancel while monitoring leaves alt-screen terminates workers and emits clear", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Running one", "--body", "1")
		run(t, wf.root, "create", "Running two", "--body", "2")

		w1 := newStubParallelWorker(detachedLaunch{TaskID: "EXAMPLE-1", Title: "Running one", PID: 5101})
		w2 := newStubParallelWorker(detachedLaunch{TaskID: "EXAMPLE-2", Title: "Running two", PID: 5102})

		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		clock := watchClock{
			now: func() time.Time { return time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC) },
			after: func(time.Duration) (<-chan time.Time, func()) {
				// First frame has been written; now simulate Ctrl-C.
				cancel()
				return make(chan time.Time), func() {}
			},
		}

		slave, readOut := testutil.CapturePTY(t, 120)
		var errBuf bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1")
		err := Run(ctx, wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:         slave,
			Out:        slave,
			Err:        &errBuf,
			Env:        env,
			watchClock: &clock,
			launchParallel: func(_ context.Context, req detachedRequest) (parallelWorker, error) {
				if req.Args[len(req.Args)-1] == "1" {
					return w1, nil
				}
				return w2, nil
			},
		})
		gotOut := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("err = %v, want context.Canceled", err)
		}
		if !w1.wasTerminated() || !w2.wasTerminated() {
			t.Fatalf("workers not terminated on cancel: w1=%v w2=%v", w1.wasTerminated(), w2.wasTerminated())
		}
		enterIdx := strings.Index(gotOut, watchEnter)
		leaveIdx := strings.Index(gotOut, watchLeave)
		if enterIdx < 0 || leaveIdx < 0 || enterIdx >= leaveIdx {
			t.Fatalf("alt-screen not cleanly left on cancel: enter=%d leave=%d\n%q", enterIdx, leaveIdx, gotOut)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "clear")
	})

	t.Run("cancel during startup terminates already-started worker and emits clear", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Fast start", "--body", "1")
		run(t, wf.root, "create", "Slow start", "--body", "2")

		w1 := newStubParallelWorker(detachedLaunch{TaskID: "EXAMPLE-1", Title: "Fast start", PID: 5201})
		w1Started := make(chan struct{})

		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		slave, readOut := testutil.CapturePTY(t, 120)
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "NO_COLOR=1")
		err := Run(ctx, wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  slave,
			Out: slave,
			Env: env,
			launchParallel: func(launchCtx context.Context, req detachedRequest) (parallelWorker, error) {
				if req.Args[len(req.Args)-1] == "1" {
					close(w1Started)
					return w1, nil
				}
				// Wait for worker 1 to finish startup, then cancel while worker 2 is still starting.
				<-w1Started
				cancel()
				<-launchCtx.Done()
				return nil, launchCtx.Err()
			},
		})
		gotOut := readOut()
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("err = %v, want context.Canceled", err)
		}
		if !w1.wasTerminated() {
			t.Fatal("already-started worker 1 was not terminated when startup was cancelled")
		}
		if strings.Contains(gotOut, watchEnter) || strings.Contains(gotOut, watchLeave) {
			t.Fatalf("should not enter watch view when cancelled during startup: %q", gotOut)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "clear")
	})
}

func TestParallelForegroundProgramStatusGatingAndPreflight(t *testing.T) {
	t.Parallel()
	const tmuxEnv = "/tmp/tmux-1000/default,123,0"

	t.Run("TASKS_TERMINAL_STATUS=0 suppresses OSC 7501", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "1")
		run(t, wf.root, "create", "Two", "--body", "2")

		slave, readOut := testutil.CapturePTY(t, 120)
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color", "TASKS_TERMINAL_STATUS=0")
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  strings.NewReader(""),
			Out: slave,
			Env: env,
			launchParallel: func(ctx context.Context, req detachedRequest) (parallelWorker, error) {
				n, _ := strconv.Atoi(req.Args[len(req.Args)-1])
				_ = setResult(ctx, wf.repo, store.Prefix("EXAMPLE"), "main", n, "merged", "")
				return newImmediateParallelWorker(detachedLaunch{TaskID: fmt.Sprintf("EXAMPLE-%d", n)}, nil), nil
			},
		})
		gotOut := readOut()
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		testutil.AssertOSC7501States(t, gotOut)
	})

	t.Run("preflight errors fail fast without spawning or emitting OSC 7501", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Exists", "--body", "1")
		run(t, wf.root, "create", "Two", "--body", "2")

		// Missing task number.
		slave1, readOut1 := testutil.CapturePTY(t, 120)
		env := testutil.EnvWithOverrides(wf.env, "TMUX="+tmuxEnv, "TERM=tmux-256color")
		calls := 0
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "999"}, IO{
			In:  slave1,
			Out: slave1,
			Env: env,
			launchParallel: func(context.Context, detachedRequest) (parallelWorker, error) {
				calls++
				return nil, nil
			},
		})
		gotOut1 := readOut1()
		if err == nil || calls != 0 {
			t.Fatalf("missing task: err=%v calls=%d, want error and 0 calls", err, calls)
		}
		testutil.AssertOSC7501States(t, gotOut1)

		// Missing pi executable.
		slave2, readOut2 := testutil.CapturePTY(t, 120)
		emptyBin := t.TempDir()
		envNoPi := testutil.EnvWithOverrides(env, "PATH="+emptyBin)
		err = Run(context.Background(), wf.root, []string{"run", "--parallel", "1", "2"}, IO{
			In:  slave2,
			Out: slave2,
			Env: envNoPi,
			launchParallel: func(context.Context, detachedRequest) (parallelWorker, error) {
				calls++
				return nil, nil
			},
		})
		gotOut2 := readOut2()
		if err == nil || !strings.Contains(err.Error(), "pi executable not found on PATH") || calls != 0 {
			t.Fatalf("missing pi: err=%v calls=%d, want pi not found and 0 calls", err, calls)
		}
		testutil.AssertOSC7501States(t, gotOut2)
	})
}

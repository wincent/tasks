package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestBackgroundAndParallelFlagMatrix(t *testing.T) {
	t.Parallel()

	t.Run("run --parallel multiple tasks without --background launches foreground parallel workers", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "requirements 1")
		run(t, wf.root, "create", "Two", "--body", "requirements 2")

		for _, tc := range []struct {
			args        []string
			wantNoMerge bool
		}{
			{[]string{"run", "--parallel", "1", "2"}, false},
			{[]string{"run", "--parallel", "--no-merge", "1", "2"}, true},
		} {
			var out, errBuf bytes.Buffer
			var mu sync.Mutex
			var seen [][]string
			err := Run(context.Background(), wf.root, tc.args, IO{
				Out: &out,
				Err: &errBuf,
				Env: wf.env,
				Runner: piFixture(func(context.Context, process.Command) process.Result {
					t.Fatalf("serial Pi runner called for %v", tc.args)
					return process.Result{}
				}),
				launchDetached: func(context.Context, detachedRequest) (detachedLaunch, error) {
					t.Fatalf("detached launcher called for foreground %v", tc.args)
					return detachedLaunch{}, nil
				},
				launchParallel: func(_ context.Context, req detachedRequest) (parallelWorker, error) {
					mu.Lock()
					seen = append(seen, req.Args)
					mu.Unlock()
					n := req.Args[len(req.Args)-1]
					return newImmediateParallelWorker(detachedLaunch{
						TaskID: "EXAMPLE-" + n,
						Title:  "Task " + n,
						Log:    "/log/run-" + n + ".log",
						PID:    4000,
					}, nil), nil
				},
			})
			if err != nil {
				t.Fatalf("%v failed: %v\nstderr: %s", tc.args, err, errBuf.String())
			}
			if len(seen) != 2 {
				t.Fatalf("%v: got %d launches, want 2: %v", tc.args, len(seen), seen)
			}
			for _, workerArgs := range seen {
				if slices.Contains(workerArgs, "--no-merge") != tc.wantNoMerge {
					t.Fatalf("%v: worker args %q has --no-merge=%v, want %v", tc.args, workerArgs, slices.Contains(workerArgs, "--no-merge"), tc.wantNoMerge)
				}
			}
			if errBuf.Len() != 0 {
				t.Fatalf("%v: unexpected stderr: %q", tc.args, errBuf.String())
			}
		}
	})

	t.Run("run --parallel single task without --background runs foreground without warning", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Single", "--body", "requirements")

		var out, errBuf bytes.Buffer
		piCalls := 0
		err := Run(context.Background(), wf.root, []string{"run", "--parallel", "1"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				piCalls++
				commitImplementation(t, piWorktree(t, child), "single.txt", "ok\n")
				return process.Result{}
			}),
			launchDetached: func(context.Context, detachedRequest) (detachedLaunch, error) {
				t.Fatal("detached launcher should not be called for foreground single-task --parallel")
				return detachedLaunch{}, nil
			},
			launchParallel: func(context.Context, detachedRequest) (parallelWorker, error) {
				t.Fatal("parallel worker launcher should not be called for single-task --parallel")
				return nil, nil
			},
		})
		if err != nil {
			t.Fatalf("run --parallel 1 failed: %v\nstderr: %s", err, errBuf.String())
		}
		if piCalls != 1 {
			t.Fatalf("piCalls = %d, want 1", piCalls)
		}
		if strings.Contains(errBuf.String(), "warning:") {
			t.Fatalf("unexpected warning in stderr: %q", errBuf.String())
		}
		assertTaskStatus(t, wf.root, 1, "merged")
	})

	t.Run("run --background --parallel single task has no warning", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Single bg", "--body", "requirements")

		var out, errBuf bytes.Buffer
		var gotReq detachedRequest
		calls := 0
		err := Run(context.Background(), wf.root, []string{"run", "--background", "--parallel", "1"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			launchDetached: func(_ context.Context, req detachedRequest) (detachedLaunch, error) {
				calls++
				gotReq = req
				return detachedLaunch{
					TaskID:   "EXAMPLE-1",
					Title:    "Single bg",
					Topic:    "main",
					Checkout: "/repo/.agent-worktrees/example-1-abc",
					Session:  "/sessions/1.jsonl",
					Log:      "/repo/.git/tasks/run-1.log",
					PID:      4242,
				}, nil
			},
		})
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if calls != 1 {
			t.Fatalf("calls = %d, want 1", calls)
		}
		if errBuf.Len() != 0 {
			t.Fatalf("unexpected stderr warning: %q", errBuf.String())
		}
		if !slices.Equal(gotReq.Args, []string{detachedCommandName, "1"}) {
			t.Fatalf("Args = %q, want [__run-detached 1]", gotReq.Args)
		}
		for _, want := range []string{
			"EXAMPLE-1: Single bg",
			"Topic: main",
			"Checkout: /repo/.agent-worktrees/example-1-abc",
			"Session: /sessions/1.jsonl",
			"Log: /repo/.git/tasks/run-1.log",
			"PID: 4242",
		} {
			if !strings.Contains(out.String(), want) {
				t.Fatalf("stdout missing %q:\n%s", want, out.String())
			}
		}
	})

	t.Run("run --background multiple tasks serial single worker and no OSC 7501", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "1")
		run(t, wf.root, "create", "Two", "--body", "2")
		run(t, wf.root, "create", "Three", "--body", "3")

		out, readOut := testutil.CapturePTY(t, 120)
		var errBuf bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		var calls []detachedRequest
		err := Run(context.Background(), wf.root, []string{"run", "--background", "3", "EXAMPLE-1", "2"}, IO{
			Out: out,
			Err: &errBuf,
			Env: env,
			launchDetached: func(_ context.Context, req detachedRequest) (detachedLaunch, error) {
				calls = append(calls, req)
				return detachedLaunch{
					TaskID:   "EXAMPLE-3",
					Title:    "Three",
					Topic:    "main",
					Checkout: "/wt/3",
					Session:  "/sess/3.jsonl",
					Log:      "/log/run-3.log",
					PID:      5555,
				}, nil
			},
		})
		gotOut := readOut()
		if err != nil {
			t.Fatalf("unexpected error: %v", err)
		}
		if len(calls) != 1 {
			t.Fatalf("calls = %d, want 1", len(calls))
		}
		if !slices.Equal(calls[0].Args, []string{detachedCommandName, "3", "1", "2"}) {
			t.Fatalf("Args = %q, want [__run-detached 3 1 2]", calls[0].Args)
		}
		if errBuf.Len() != 0 {
			t.Fatalf("unexpected stderr: %q", errBuf.String())
		}
		testutil.AssertOSC7501States(t, gotOut)
	})

	t.Run("run --no-merge and --worktree multi-task rules", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "1")
		run(t, wf.root, "create", "Two", "--body", "2")

		// --no-merge disallowed for serial background multi-task.
		for _, tc := range []struct {
			args []string
			want string
		}{
			{[]string{"run", "--background", "--no-merge", "1", "2"}, "--no-merge cannot be used with multiple task numbers"},
			{[]string{"run", "--background", "--worktree", wf.root, "1", "2"}, "--worktree cannot be used with multiple task numbers"},
			{[]string{"run", "--background", "--parallel", "--worktree", wf.root, "1", "2"}, "--worktree cannot be used with multiple task numbers"},
			{[]string{"run", "--parallel", "--worktree", wf.root, "1", "2"}, "--worktree cannot be used with multiple task numbers"},
		} {
			var out, errBuf bytes.Buffer
			err := Run(context.Background(), wf.root, tc.args, IO{
				Out: &out,
				Err: &errBuf,
				Env: wf.env,
				launchDetached: func(context.Context, detachedRequest) (detachedLaunch, error) {
					t.Fatalf("launcher called for invalid args %v", tc.args)
					return detachedLaunch{}, nil
				},
				launchParallel: func(context.Context, detachedRequest) (parallelWorker, error) {
					t.Fatalf("parallel launcher called for invalid args %v", tc.args)
					return nil, nil
				},
			})
			if err == nil || ExitCode(err) != 2 || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("%v: err = %v (code %d), want exit 2 containing %q", tc.args, err, ExitCode(err), tc.want)
			}
		}

		// --no-merge ALLOWED with --background --parallel across multiple tasks.
		var mu sync.Mutex
		var seen [][]string
		var out, errBuf bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"run", "--background", "--parallel", "--no-merge", "1", "2"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			launchDetached: func(_ context.Context, req detachedRequest) (detachedLaunch, error) {
				mu.Lock()
				seen = append(seen, req.Args)
				mu.Unlock()
				n := req.Args[len(req.Args)-1]
				return detachedLaunch{
					TaskID:   "EXAMPLE-" + n,
					Title:    "Task " + n,
					Topic:    "main",
					Checkout: "/wt/" + n,
					Session:  "/sess/" + n + ".jsonl",
					Log:      "/log/run-" + n + ".log",
					PID:      6000,
				}, nil
			},
		})
		if err != nil {
			t.Fatalf("run --background --parallel --no-merge 1 2 failed: %v", err)
		}
		if len(seen) != 2 {
			t.Fatalf("got %d launches, want 2: %v", len(seen), seen)
		}
		for _, args := range seen {
			if !slices.Contains(args, "--no-merge") {
				t.Fatalf("worker args missing --no-merge: %q", args)
			}
		}
	})

	t.Run("go --parallel rejected and pi rejects --background and --parallel", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		before := fixtureRevision(t, wf.repo, store.Branch)

		for _, args := range [][]string{
			{"go", "--parallel", "Title"},
			{"go", "--background", "--parallel", "Title"},
		} {
			out, _, err := invoke(wf.root, "", args...)
			if err == nil || ExitCode(err) != 2 || err.Error() != "--parallel cannot be used with `tasks go`" || out != "" {
				t.Fatalf("%v: out=%q err=%v (code %d)", args, out, err, ExitCode(err))
			}
		}
		if after := fixtureRevision(t, wf.repo, store.Branch); after != before {
			t.Fatal("go --parallel modified task history")
		}

		// `tasks go -- --parallel` treats --parallel as the title, not a flag.
		var launched []string
		var out, errBuf bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"go", "--background", "--", "--parallel"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			launchDetached: func(_ context.Context, req detachedRequest) (detachedLaunch, error) {
				launched = req.Args
				return detachedLaunch{TaskID: "EXAMPLE-1", Title: "--parallel", Topic: "main", Checkout: "/wt", Session: "/s", Log: "/l", PID: 10}, nil
			},
		})
		if err != nil || !slices.Equal(launched, []string{detachedCommandName, "1"}) {
			t.Fatalf("go --background -- --parallel: err=%v launched=%q", err, launched)
		}

		// `tasks pi` rejects both --background and --parallel.
		for _, flag := range []string{"--background", "--parallel"} {
			out, _, err := invoke(wf.root, "", "pi", flag, "1")
			if err == nil || ExitCode(err) != 2 || !strings.Contains(err.Error(), "unrecognized argument: "+flag) || out != "" {
				t.Fatalf("pi %s 1: out=%q err=%v (code %d)", flag, out, err, ExitCode(err))
			}
		}
	})
}

func TestGoBackgroundCreatesSynchronouslyBeforeDetach(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)

	var out, errBuf bytes.Buffer
	var gotReq detachedRequest
	err := Run(context.Background(), wf.root, []string{
		"go", "--background", "Ship async launch",
		"--topic", "feature/bg",
		"--model", "sol:high",
		"--prompt=--dash-hint",
	}, IO{
		Out: &out,
		Err: &errBuf,
		Env: wf.env,
		launchDetached: func(_ context.Context, req detachedRequest) (detachedLaunch, error) {
			gotReq = req
			// Verify the task is ALREADY committed on refs/heads/tasks before detach!
			raw := run(t, wf.root, "show", "1", "--raw")
			want := "# EXAMPLE-1: Ship async launch\n\nStatus: open\nTopic: feature/bg\n\n## Description\n\nNone provided.\n"
			if raw != want {
				t.Fatalf("task before detach =\n%q\nwant:\n%q", raw, want)
			}
			return detachedLaunch{
				TaskID:   "EXAMPLE-1",
				Title:    "Ship async launch",
				Topic:    "feature/bg",
				Checkout: "/wt/1",
				Session:  "/sess/1.jsonl",
				Log:      "/log/run-1.log",
				PID:      7777,
			}, nil
		},
	})
	if err != nil {
		t.Fatalf("go --background failed: %v\nstderr: %s", err, errBuf.String())
	}
	if gotReq.Directory != wf.root {
		t.Fatalf("Directory = %q, want %q", gotReq.Directory, wf.root)
	}
	wantArgs := []string{detachedCommandName, "--model=sol:high", "--prompt=--dash-hint", "1"}
	if !slices.Equal(gotReq.Args, wantArgs) {
		t.Fatalf("Args = %q, want %q", gotReq.Args, wantArgs)
	}
	if !strings.Contains(out.String(), "EXAMPLE-1 Ship async launch.md\n") {
		t.Fatalf("stdout missing created task path:\n%s", out.String())
	}
	if !strings.Contains(out.String(), "PID: 7777\n") || !strings.Contains(out.String(), "Log: /log/run-1.log\n") {
		t.Fatalf("stdout missing detached launch details:\n%s", out.String())
	}
}

func TestDetachedFlagForwardingAndParsing(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	run(t, wf.root, "create", "Forwarding", "--body", "requirements")

	var gotReq detachedRequest
	var out, errBuf bytes.Buffer
	customEnv := testutil.EnvWithOverrides(wf.env, "TASKS_CUSTOM_MARKER=yes")
	err := Run(context.Background(), wf.root, []string{
		"run", "--background", "1",
		"--no-merge",
		"--model=-dash-model",
		"--prompt=--topic",
		"--worktree", "./sub/-wt",
	}, IO{
		Out: &out,
		Err: &errBuf,
		Env: customEnv,
		launchDetached: func(_ context.Context, req detachedRequest) (detachedLaunch, error) {
			gotReq = req
			return detachedLaunch{TaskID: "EXAMPLE-1", Title: "Forwarding", Topic: "main", Checkout: "/wt", Session: "/s", Log: "/l", PID: 1234}, nil
		},
	})
	if err != nil {
		t.Fatalf("run --background failed: %v", err)
	}
	wantWT := filepath.Join(wf.root, "sub", "-wt")
	wantArgs := []string{
		detachedCommandName,
		"--no-merge",
		"--model=-dash-model",
		"--prompt=--topic",
		"--worktree=" + wantWT,
		"1",
	}
	if !slices.Equal(gotReq.Args, wantArgs) {
		t.Fatalf("Args = %q, want %q", gotReq.Args, wantArgs)
	}
	if gotReq.Directory != wf.root {
		t.Fatalf("Directory = %q, want %q", gotReq.Directory, wf.root)
	}
	if !slices.Contains(gotReq.Environment, "TASKS_CUSTOM_MARKER=yes") {
		t.Fatalf("Environment missing custom marker: %v", gotReq.Environment)
	}

	// Verify the child parser accepts all forwarded --flag=value arguments without tripping looksLikeOption.
	childArgv := append([]string{gotReq.Args[0], "--ready-fd=3"}, gotReq.Args[1:]...)
	parsed, err := parse(childArgv)
	if err != nil {
		t.Fatalf("parse(%q) failed: %v", childArgv, err)
	}
	if !parsed.flags["--no-merge"] || parsed.value("--model") != "-dash-model" || parsed.value("--prompt") != "--topic" || parsed.value("--worktree") != wantWT {
		t.Fatalf("parsed mismatch: flags=%v values=%v", parsed.flags, parsed.values)
	}
	if !slices.Equal(parsed.numbers(), []int{1}) {
		t.Fatalf("parsed numbers = %v, want [1]", parsed.numbers())
	}
}

func TestParallelPrevalidationFailsFastWithoutSpawning(t *testing.T) {
	t.Parallel()

	t.Run("missing task", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Exists", "--body", "requirements")

		calls := 0
		err := Run(context.Background(), wf.root, []string{"run", "--background", "--parallel", "1", "999"}, IO{
			Env: wf.env,
			launchDetached: func(context.Context, detachedRequest) (detachedLaunch, error) {
				calls++
				return detachedLaunch{}, nil
			},
		})
		if err == nil || calls != 0 {
			t.Fatalf("err=%v calls=%d, want error and 0 launcher calls", err, calls)
		}
	})

	t.Run("missing pi on PATH", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "1")
		run(t, wf.root, "create", "Two", "--body", "2")

		emptyBin := t.TempDir()
		env := testutil.EnvWithOverrides(wf.env, "PATH="+emptyBin)
		calls := 0
		err := Run(context.Background(), wf.root, []string{"run", "--background", "--parallel", "1", "2"}, IO{
			Env: env,
			launchDetached: func(context.Context, detachedRequest) (detachedLaunch, error) {
				calls++
				return detachedLaunch{}, nil
			},
		})
		if err == nil || !strings.Contains(err.Error(), "pi executable not found on PATH") || calls != 0 {
			t.Fatalf("err=%v calls=%d, want pi not found and 0 launcher calls", err, calls)
		}
	})
}

func TestParallelLaunchConcurrentAndPartialStartupFailure(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	run(t, wf.root, "create", "First", "--body", "1")
	run(t, wf.root, "create", "Second", "--body", "2")
	run(t, wf.root, "create", "Third", "--body", "3")

	// Use a barrier to verify all 3 workers are launched concurrently.
	var arrived atomic.Int32
	allStarted := make(chan struct{})
	var out, errBuf bytes.Buffer
	err := Run(context.Background(), wf.root, []string{"run", "--background", "--parallel", "1", "2", "3"}, IO{
		Out: &out,
		Err: &errBuf,
		Env: wf.env,
		launchDetached: func(_ context.Context, req detachedRequest) (detachedLaunch, error) {
			if arrived.Add(1) == 3 {
				close(allStarted)
			}
			select {
			case <-allStarted:
			case <-time.After(5 * time.Second):
				return detachedLaunch{}, errors.New("workers were not launched concurrently")
			}
			n := req.Args[len(req.Args)-1]
			if n == "2" {
				return detachedLaunch{}, &exitError{Code: 1, Err: errors.New("EXAMPLE-2 already has a running agent or task operation: /wt/2")}
			}
			pid, _ := strconv.Atoi(n)
			return detachedLaunch{
				TaskID:   "EXAMPLE-" + n,
				Title:    "Task " + n,
				Topic:    "main",
				Checkout: "/wt/" + n,
				Session:  "/sess/" + n + ".jsonl",
				Log:      "/log/run-" + n + ".log",
				PID:      8000 + pid,
			}, nil
		},
	})
	if err == nil {
		t.Fatal("expected error for partial startup failure")
	}
	if ExitCode(err) != 1 {
		t.Fatalf("ExitCode(err) = %d, want 1", ExitCode(err))
	}
	if !strings.Contains(err.Error(), "EXAMPLE-2 already has a running agent or task operation") {
		t.Fatalf("error missing busy task 2 detail: %v", err)
	}
	gotOut := out.String()
	idx1 := strings.Index(gotOut, "EXAMPLE-1: Task 1")
	idx3 := strings.Index(gotOut, "EXAMPLE-3: Task 3")
	if idx1 < 0 || idx3 < 0 || idx1 >= idx3 {
		t.Fatalf("stdout did not list healthy launched tasks in CLI order:\n%s", gotOut)
	}
	if strings.Contains(gotOut, "EXAMPLE-2") {
		t.Fatalf("stdout should not list failed task 2:\n%s", gotOut)
	}
}

func TestStatusPIDVisibilityAndCrashGating(t *testing.T) {
	t.Parallel()
	_, root := fixture(t)
	run(t, root, "create", "Live task", "--body", "live")
	run(t, root, "create", "Crashed task", "--body", "crashed")
	run(t, root, "create", "Legacy live task", "--body", "legacy")

	directory := filepath.Join(root, ".git", "tasks")
	if err := os.MkdirAll(directory, 0700); err != nil {
		t.Fatal(err)
	}
	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)

	// Task 1: live with PID recorded via startRun.
	rec1 := taskSession{Worktree: filepath.Join(root, "wt-1"), Branch: "refs/heads/task/example-1-a", SessionFile: filepath.Join(root, "s1.jsonl")}
	rec1.startRun(t0)
	if rec1.PID != os.Getpid() {
		t.Fatalf("startRun PID = %d, want %d", rec1.PID, os.Getpid())
	}
	if err := writeTaskSession(directory, 1, rec1); err != nil {
		t.Fatal(err)
	}
	lock1, err := state.TryLock(runLockPath(directory, 1))
	if err != nil {
		t.Fatal(err)
	}
	defer lock1.Close()

	// Task 2: crashed (status=active on branch, stale PID in claim-2.json, NO run-2.lock).
	repo := openFixtureRepo(t, root)
	if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 2, "active", ""); err != nil {
		t.Fatal(err)
	}
	rec2 := taskSession{Worktree: filepath.Join(root, "wt-2"), Branch: "refs/heads/task/example-2-b", SessionFile: filepath.Join(root, "s2.jsonl"), PID: 99999}
	rec2.StartedAt = t0.Format(time.RFC3339Nano)
	if err := writeTaskSession(directory, 2, rec2); err != nil {
		t.Fatal(err)
	}

	// Task 3: live legacy session without PID.
	rec3 := taskSession{Worktree: filepath.Join(root, "wt-3"), Branch: "refs/heads/task/example-3-c", SessionFile: filepath.Join(root, "s3.jsonl")}
	if err := writeTaskSession(directory, 3, rec3); err != nil {
		t.Fatal(err)
	}
	lock3, err := state.TryLock(runLockPath(directory, 3))
	if err != nil {
		t.Fatal(err)
	}
	defer lock3.Close()

	// Check plain `tasks status`.
	statusOut := run(t, root, "status")
	wantLive := fmt.Sprintf("EXAMPLE-1  active (pid %d)  Live task", os.Getpid())
	if !strings.Contains(statusOut, wantLive) {
		t.Fatalf("status missing %q:\n%s", wantLive, statusOut)
	}
	if !strings.Contains(statusOut, "EXAMPLE-2  blocked  Crashed task") || strings.Contains(statusOut, "99999") {
		t.Fatalf("status leaked stale PID for crashed task:\n%s", statusOut)
	}
	if !strings.Contains(statusOut, "EXAMPLE-3  active  Legacy live task") {
		t.Fatalf("status altered legacy active task:\n%s", statusOut)
	}

	// Check `tasks status --json`.
	jsonOut := run(t, root, "status", "--json")
	var report struct {
		Tasks []taskActivity `json:"tasks"`
	}
	if err := json.Unmarshal([]byte(jsonOut), &report); err != nil {
		t.Fatalf("unmarshal status json: %v\n%s", err, jsonOut)
	}
	if len(report.Tasks) != 3 {
		t.Fatalf("got %d tasks, want 3: %+v", len(report.Tasks), report.Tasks)
	}
	if report.Tasks[0].PID != os.Getpid() {
		t.Fatalf("task 1 JSON PID = %d, want %d", report.Tasks[0].PID, os.Getpid())
	}
	if report.Tasks[1].PID != 0 || report.Tasks[2].PID != 0 {
		t.Fatalf("unexpected PID on crashed/legacy tasks: %+v", report.Tasks)
	}
	if strings.Contains(jsonOut, "99999") {
		t.Fatalf("JSON leaked stale PID:\n%s", jsonOut)
	}

	// Check renderWatchLines with PID only vs elapsed+PID vs no PID.
	lines := renderWatchLines(presentation{}, homeAbbreviator{}, store.Prefix("EXAMPLE"), 120, watchSnapshot{
		tasks: []watchedTask{
			{info: taskActivity{Number: 1, Title: "Elapsed and PID", Status: "active", PID: 12345}, elapsed: 12 * time.Second, hasElapsed: true},
			{info: taskActivity{Number: 2, Title: "PID only", Status: "active", PID: 67890}},
			{info: taskActivity{Number: 3, Title: "Blocked elapsed", Status: "blocked"}, elapsed: 45 * time.Second, hasElapsed: true},
		},
	}, t0)
	wantLines := []string{
		"EXAMPLE-1  active (12s, pid 12345)  Elapsed and PID",
		"EXAMPLE-2  active (pid 67890)  PID only",
		"EXAMPLE-3  blocked (45s)  Blocked elapsed",
	}
	if !slices.Equal(lines, wantLines) {
		t.Fatalf("renderWatchLines =\n%q\nwant:\n%q", lines, wantLines)
	}

	// Verify finishRun clears PID and omits it from JSON.
	rec1.finishRun(t0.Add(5 * time.Second))
	if rec1.PID != 0 {
		t.Fatalf("finishRun left PID = %d, want 0", rec1.PID)
	}
	raw, err := json.Marshal(rec1)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(raw), `"pid"`) {
		t.Fatalf("marshaled finished taskSession still contains pid: %s", raw)
	}
}

func dupReadyPipe(t *testing.T) (*os.File, int) {
	t.Helper()
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	syscall.ForkLock.RLock()
	fd, err := syscall.Dup(int(w.Fd()))
	if err == nil {
		syscall.CloseOnExec(fd)
	}
	syscall.ForkLock.RUnlock()
	_ = w.Close()
	if err != nil {
		_ = r.Close()
		t.Fatal(err)
	}
	return r, fd
}

func TestDetachedWorkerSerialLogSwitchingAndErrorLogging(t *testing.T) {
	t.Parallel()

	t.Run("serial multi-task switches stderr log per task", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "First", "--body", "1")
		run(t, wf.root, "create", "Second", "--body", "2")

		readyR, readyFD := dupReadyPipe(t)
		defer readyR.Close()

		var readyData []byte
		readyDone := make(chan error, 1)
		go func() {
			var readErr error
			readyData, readErr = io.ReadAll(readyR)
			readyDone <- readErr
		}()

		var out, errBuf bytes.Buffer
		runErr := Run(context.Background(), wf.root, []string{detachedCommandName, fmt.Sprintf("--ready-fd=%d", readyFD), "1", "2"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				wt := piWorktree(t, child)
				n := taskBranchNumber("EXAMPLE", fixtureHead(t, openFixtureRepo(t, wt)).Branch)
				fmt.Fprintf(child.Err, "pi-stderr-task-%d\n", n)
				commitImplementation(t, wt, fmt.Sprintf("f%d.txt", n), "ok\n")
				return process.Result{}
			}),
		})
		if runErr != nil {
			t.Fatalf("detached worker failed: %v", runErr)
		}
		if err := <-readyDone; err != nil {
			t.Fatalf("reading readiness pipe: %v", err)
		}

		var msg detachedReady
		if err := json.Unmarshal(readyData, &msg); err != nil {
			t.Fatalf("unmarshal ready: %v (%q)", err, readyData)
		}
		directory := filepath.Join(wf.root, ".git", "tasks")
		if !msg.OK || msg.Launch.TaskID != "EXAMPLE-1" || msg.Launch.PID != os.Getpid() || msg.Launch.Log != runLogPath(directory, 1) {
			t.Fatalf("unexpected ready payload: %+v", msg)
		}

		for _, n := range []int{1, 2} {
			logPath := runLogPath(directory, n)
			info, err := os.Lstat(logPath)
			if err != nil {
				t.Fatalf("stat %s: %v", logPath, err)
			}
			if info.Mode().Perm() != 0600 {
				t.Fatalf("%s perm = %04o, want 0600", logPath, info.Mode().Perm())
			}
			content := string(testutil.ReadFile(t, logPath))
			wantLine := fmt.Sprintf("pi-stderr-task-%d\n", n)
			if !strings.Contains(content, wantLine) {
				t.Fatalf("%s missing %q:\n%s", logPath, wantLine, content)
			}
			otherLine := fmt.Sprintf("pi-stderr-task-%d\n", 3-n)
			if strings.Contains(content, otherLine) {
				t.Fatalf("%s leaked other task output %q:\n%s", logPath, otherLine, content)
			}
		}
		assertTaskStatus(t, wf.root, 1, "merged")
		assertTaskStatus(t, wf.root, 2, "merged")
	})

	t.Run("busy second task preserves its log and logs queue error to previous log", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "First", "--body", "1")
		run(t, wf.root, "create", "Second", "--body", "2")

		directory := filepath.Join(wf.root, ".git", "tasks")
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		// Hold task 2's lock and pre-populate run-2.log to ensure it is NOT truncated.
		lock2, err := taskLock(directory, store.Prefix("EXAMPLE"), 2)
		if err != nil {
			t.Fatal(err)
		}
		defer lock2.Close()
		testutil.WriteFile(t, runLogPath(directory, 2), []byte("active task 2 log\n"))

		readyR, readyFD := dupReadyPipe(t)
		defer readyR.Close()
		readyDone := make(chan []byte, 1)
		go func() {
			data, _ := io.ReadAll(readyR)
			readyDone <- data
		}()

		var out, errBuf bytes.Buffer
		runErr := Run(context.Background(), wf.root, []string{detachedCommandName, fmt.Sprintf("--ready-fd=%d", readyFD), "1", "2"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				commitImplementation(t, piWorktree(t, child), "f1.txt", "ok\n")
				return process.Result{}
			}),
		})
		if runErr == nil {
			t.Fatal("expected error when task 2 is busy")
		}
		var msg detachedReady
		if err := json.Unmarshal(<-readyDone, &msg); err != nil || !msg.OK {
			t.Fatalf("expected task 1 handoff success before task 2 failure: %+v, %v", msg, err)
		}
		if got := string(testutil.ReadFile(t, runLogPath(directory, 2))); got != "active task 2 log\n" {
			t.Fatalf("run-2.log was modified while task 2 was busy: %q", got)
		}
		log1 := string(testutil.ReadFile(t, runLogPath(directory, 1)))
		if !strings.Contains(log1, "EXAMPLE-2 already has a running agent or task operation") {
			t.Fatalf("run-1.log missing queue error for task 2:\n%s", log1)
		}
	})

	t.Run("symlink log path rejected before handoff per ADR-0008", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Symlink log", "--body", "1")

		directory := filepath.Join(wf.root, ".git", "tasks")
		if err := os.MkdirAll(directory, 0700); err != nil {
			t.Fatal(err)
		}
		target := filepath.Join(t.TempDir(), "precious.txt")
		testutil.WriteFile(t, target, []byte("keep me\n"))
		if err := os.Symlink(target, runLogPath(directory, 1)); err != nil {
			t.Fatal(err)
		}

		readyR, readyFD := dupReadyPipe(t)
		defer readyR.Close()
		readyDone := make(chan []byte, 1)
		go func() {
			data, _ := io.ReadAll(readyR)
			readyDone <- data
		}()

		var out, errBuf bytes.Buffer
		runErr := Run(context.Background(), wf.root, []string{detachedCommandName, fmt.Sprintf("--ready-fd=%d", readyFD), "1"}, IO{
			Out: &out,
			Err: &errBuf,
			Env: wf.env,
			Runner: piFixture(func(context.Context, process.Command) process.Result {
				t.Fatal("Pi should not start when log path is a symlink")
				return process.Result{}
			}),
		})
		if runErr == nil {
			t.Fatal("expected error for symlink log file")
		}
		var msg detachedReady
		if err := json.Unmarshal(<-readyDone, &msg); err != nil || msg.OK || !strings.Contains(msg.Error, state.ErrNotRegularFile.Error()) {
			t.Fatalf("unexpected ready message: %+v, err=%v", msg, err)
		}
		if got := string(testutil.ReadFile(t, target)); got != "keep me\n" {
			t.Fatalf("symlink target modified: %q", got)
		}
	})
}

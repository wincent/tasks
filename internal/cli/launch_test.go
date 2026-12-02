package cli

import (
	"context"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestLaunchModelOverride(t *testing.T) {
	t.Parallel()
	const model = "openai-codex/gpt-6.2-sol:high"
	for _, command := range []string{"run", "go", "pi"} {
		t.Run(command, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			root := wf.root
			models := []string{model, "openai-codex/gpt-6.2-sol:low", ""}
			if command == "go" {
				models = []string{model, ""} // Each launch creates a new task.
			} else {
				run(t, root, "create", "Model override", "--body", "requirements")
			}
			streams := IO{Env: wf.env}
			if command == "pi" {
				slave, _ := testutil.CapturePTY(t, 0)
				streams.In, streams.Out = slave, slave
			}
			var session string
			for i, override := range models {
				target := "1"
				if command == "go" {
					target = fmt.Sprintf("Model override %d", i+1)
				}
				args := []string{command, target}
				if override != "" {
					args = append(args, "--model", override)
				}
				streams.Runner = piFixture(func(_ context.Context, child process.Command) process.Result {
					piWorktree(t, child)
					if i == 0 || command == "go" {
						session = child.Args[2]
					}
					want := []string{"--session", session}
					if command != "pi" {
						want = append(want, "--mode", "json")
					}
					if override != "" {
						want = append(want, "--model", override)
					}
					want = append(want, "--")
					if got := child.Args[1 : len(child.Args)-1]; !slices.Equal(got, want) {
						t.Fatalf("%q: Pi options = %q, want %q", args, got, want)
					}
					return process.Result{Code: 17}
				})
				if err := Run(context.Background(), root, args, streams); err == nil || ExitCode(err) != 17 {
					t.Fatalf("%q: expected Pi exit status 17, got %v", args, err)
				}
			}
		})
	}
}

func TestLaunchModelAliases(t *testing.T) {
	t.Parallel()
	const configYAML = `models:
  aliases:
    sol: openai-codex/gpt-6.2-sol
`
	cases := []struct {
		flag string
		want string
	}{
		{"sol:high", "openai-codex/gpt-6.2-sol:high"},
		{"openai-codex/gpt-6.2-sol:medium", "openai-codex/gpt-6.2-sol:medium"},
	}

	for _, command := range []string{"run", "pi", "go"} {
		t.Run(command, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			root := wf.root
			xdg := t.TempDir()
			cfgPath := filepath.Join(xdg, "tasks", "config.yml")
			if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, cfgPath, []byte(configYAML))
			env := testutil.EnvWithOverrides(wf.env, "XDG_CONFIG_HOME="+xdg)

			if command != "go" {
				run(t, root, "create", "Model aliases", "--body", "requirements")
			}

			streams := IO{Env: env}
			if command == "pi" {
				slave, _ := testutil.CapturePTY(t, 0)
				streams.In, streams.Out = slave, slave
			}

			for i, tc := range cases {
				target := "1"
				if command == "go" {
					target = fmt.Sprintf("Model alias %d", i+1)
				}
				args := []string{command, target, "--model", tc.flag}
				var gotModel string
				streams.Runner = piFixture(func(_ context.Context, child process.Command) process.Result {
					piWorktree(t, child)
					idx := slices.Index(child.Args, "--model")
					if idx < 0 || idx+1 >= len(child.Args) {
						t.Fatalf("%q: missing --model in Pi args %q", args, child.Args)
					}
					gotModel = child.Args[idx+1]
					return process.Result{Code: 17}
				})
				if err := Run(context.Background(), root, args, streams); err == nil || ExitCode(err) != 17 {
					t.Fatalf("%q: expected Pi exit status 17, got %v", args, err)
				}
				if gotModel != tc.want {
					t.Fatalf("%q: Pi received --model %q, want %q", args, gotModel, tc.want)
				}
			}
		})
	}
}

func TestNonLaunchCommandsIgnoreInvalidConfig(t *testing.T) {
	t.Parallel()
	const invalidYAML = "models:\n\taliases:\n    sol: bad\n"

	wf := taskWorkflowFixture(t)
	root := wf.root
	cfgPath := filepath.Join(wf.home, ".config", "tasks", "config.yml")
	if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, cfgPath, []byte(invalidYAML))

	run(t, root, "create", "Non-launch config", "--body", "requirements")
	env := testutil.EnvWithOverrides(wf.env, "TASKS_TERMINAL_STATUS=bogus")

	for _, cmd := range [][]string{
		{"list"},
		{"check"},
		{"show", "1"},
		{"comment", "1", "--body", "note"},
	} {
		if err := Run(context.Background(), root, cmd, IO{Env: env}); err != nil {
			t.Fatalf("%q failed with invalid config.yml / TASKS_TERMINAL_STATUS: %v", cmd, err)
		}
	}
}

func TestLaunchInvalidConfigOrEnvFailsBeforeMutatingState(t *testing.T) {
	t.Parallel()
	const invalidYAML = "models:\n  unknown: bad\n"

	cases := []struct {
		name       string
		configYAML string
		envUpdates []string
		extraArgs  []string
		wantErrs   []string
	}{
		{
			name:       "invalid-config",
			configYAML: invalidYAML,
			wantErrs:   []string{"invalid config", "line 2:"},
		},
		{
			name:       "invalid-config-with-model",
			configYAML: invalidYAML,
			extraArgs:  []string{"--model", "sol"},
			wantErrs:   []string{"invalid config", "line 2:"},
		},
		{
			name:       "invalid-terminal-status-env",
			envUpdates: []string{"TASKS_TERMINAL_STATUS=flase"},
			wantErrs:   []string{"TASKS_TERMINAL_STATUS", `"flase"`},
		},
	}

	for _, command := range []string{"run", "pi", "go"} {
		for _, tc := range cases {
			t.Run(command+"/"+tc.name, func(t *testing.T) {
				t.Parallel()
				wf := taskWorkflowFixture(t)
				repo, root := wf.repo, wf.root
				if tc.configYAML != "" {
					cfgPath := filepath.Join(wf.home, ".config", "tasks", "config.yml")
					if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, cfgPath, []byte(tc.configYAML))
				}

				if command != "go" {
					run(t, root, "create", "No mutation", "--body", "requirements")
				}
				beforeTasks := fixtureRevision(t, repo, store.Branch)

				streams := IO{
					Env: testutil.EnvWithOverrides(wf.env, tc.envUpdates...),
					Runner: piFixture(func(context.Context, process.Command) process.Result {
						t.Fatalf("Pi should not be launched for %s", tc.name)
						return process.Result{}
					}),
				}
				if command == "pi" {
					slave, _ := testutil.CapturePTY(t, 0)
					streams.In, streams.Out = slave, slave
				}

				target := "1"
				if command == "go" {
					target = "Should not be created"
				}
				args := append([]string{command, target}, tc.extraArgs...)
				err := Run(context.Background(), root, args, streams)
				if err == nil || ExitCode(err) != 1 {
					t.Fatalf("%v (%s): got error %v (exit %d), want exit 1 error", args, tc.name, err, ExitCode(err))
				}
				for _, want := range tc.wantErrs {
					if !strings.Contains(err.Error(), want) {
						t.Fatalf("%v (%s): got error %q, want substring %q", args, tc.name, err.Error(), want)
					}
				}

				if afterTasks := fixtureRevision(t, repo, store.Branch); afterTasks != beforeTasks {
					t.Fatalf("%s mutated task history despite %s", command, tc.name)
				}
				if command != "go" {
					assertTaskStatus(t, root, 1, "open")
				}
				if _, err := os.Stat(filepath.Join(root, ".agent-worktrees")); !os.IsNotExist(err) {
					t.Fatalf("%s created worktree directory despite %s: %v", command, tc.name, err)
				}
				if command == "go" {
					if _, err := os.Stat(filepath.Join(root, ".git", "tasks")); !os.IsNotExist(err) {
						t.Fatalf("%s created task state directory despite %s: %v", command, tc.name, err)
					}
				} else {
					if record, err := readTaskSession(filepath.Join(root, ".git", "tasks"), 1); err != nil || record != nil {
						t.Fatalf("%s wrote task session despite %s: %+v, %v", command, tc.name, record, err)
					}
				}
				if _, err := os.Stat(filepath.Join(wf.home, ".pi")); !os.IsNotExist(err) {
					t.Fatalf("%s created Pi session directory despite %s: %v", command, tc.name, err)
				}
			})
		}
	}
}

func readCheckoutSession(t *testing.T, directory, worktree, branch string) taskSession {
	t.Helper()
	data, err := os.ReadFile(checkoutSessionPath(directory, worktree, branch))
	if err != nil {
		t.Fatalf("read checkout session: %v", err)
	}
	var record taskSession
	if err := json.Unmarshal(data, &record); err != nil {
		t.Fatalf("unmarshal checkout session: %v", err)
	}
	return record
}

func TestLaunchTracksCumulativeExecutionTime(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	directory := filepath.Join(root, ".git", "tasks")
	run(t, root, "create", "Track execution time", "--body", "requirements")

	now := time.Date(2026, 4, 1, 10, 0, 0, 123000000, time.UTC)
	clock := func() time.Time { return now }

	assertSession := func(t *testing.T, label string, wantElapsedMS *int64, wantStartedAt string) *taskSession {
		t.Helper()
		rec, err := readTaskSession(directory, 1)
		if err != nil || rec == nil {
			t.Fatalf("%s: readTaskSession = (%+v, %v)", label, rec, err)
		}
		checkoutRec := readCheckoutSession(t, directory, rec.Worktree, rec.Branch)
		for _, pair := range []struct {
			where string
			s     taskSession
		}{{"claim", *rec}, {"checkout", checkoutRec}} {
			if pair.s.StartedAt != wantStartedAt {
				t.Fatalf("%s (%s): started_at = %q, want %q", label, pair.where, pair.s.StartedAt, wantStartedAt)
			}
			switch {
			case wantElapsedMS == nil && pair.s.ElapsedMS != nil:
				t.Fatalf("%s (%s): elapsed_ms = %d, want nil", label, pair.where, *pair.s.ElapsedMS)
			case wantElapsedMS != nil && (pair.s.ElapsedMS == nil || *pair.s.ElapsedMS != *wantElapsedMS):
				t.Fatalf("%s (%s): elapsed_ms = %v, want %d", label, pair.where, pair.s.ElapsedMS, *wantElapsedMS)
			}
		}
		return rec
	}

	int64Ptr := func(v int64) *int64 { return &v }

	// Run 1: exits with error after 45s.
	tRun1Start := now
	err := Run(context.Background(), root, []string{"run", "1"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			assertSession(t, "during run 1", nil, tRun1Start.UTC().Format(time.RFC3339Nano))
			now = now.Add(45 * time.Second)
			return process.Result{Code: 17}
		}),
	})
	if err == nil || ExitCode(err) != 17 {
		t.Fatalf("run 1 err = %v (code %d), want exit 17", err, ExitCode(err))
	}
	assertSession(t, "after run 1 (error)", int64Ptr(45000), "")

	// Run 2: resumes after a 10m wall-clock gap (must not be counted) and emits Needs attention after 30s.
	now = now.Add(10 * time.Minute)
	tRun2Start := now
	err = Run(context.Background(), root, []string{"run", "1"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			assertSession(t, "during run 2", int64Ptr(45000), tRun2Start.UTC().Format(time.RFC3339Nano))
			now = now.Add(30 * time.Second)
			fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: waiting on decision"}]}}`)
			return process.Result{}
		}),
	})
	if err == nil || !strings.Contains(err.Error(), "Needs attention: waiting on decision") {
		t.Fatalf("run 2 err = %v, want Needs attention", err)
	}
	assertSession(t, "after run 2 (needs attention)", int64Ptr(75000), "")

	// Run 3: resumes and is interrupted via context cancellation after 12.5s.
	now = now.Add(5 * time.Minute)
	tRun3Start := now
	run3Ctx, cancelRun3 := context.WithCancel(context.Background())
	err = Run(run3Ctx, root, []string{"run", "1"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			assertSession(t, "during run 3", int64Ptr(75000), tRun3Start.UTC().Format(time.RFC3339Nano))
			now = now.Add(12500 * time.Millisecond)
			cancelRun3()
			return process.Result{Code: 130}
		}),
	})
	if err == nil || !strings.Contains(err.Error(), "Pi interrupted") {
		t.Fatalf("run 3 err = %v, want Pi interrupted", err)
	}
	assertSession(t, "after run 3 (interrupted)", int64Ptr(87500), "")

	// Run 4: resumes with backwards clock skew (-5s) and commits cleanly (--no-merge).
	now = now.Add(2 * time.Minute)
	tRun4Start := now
	err = Run(context.Background(), root, []string{"run", "1", "--no-merge"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			wt := piWorktree(t, child)
			assertSession(t, "during run 4", int64Ptr(87500), tRun4Start.UTC().Format(time.RFC3339Nano))
			now = now.Add(-5 * time.Second)
			commitImplementation(t, wt, "impl", "done\n")
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("run 4 err = %v", err)
	}
	rec := assertSession(t, "after run 4 (clock skew clamped)", int64Ptr(87500), "")

	// Run 5: resumes cleanly for 40s.
	now = now.Add(3 * time.Minute)
	tRun5Start := now
	err = Run(context.Background(), root, []string{"run", "1", "--no-merge"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			assertSession(t, "during run 5", int64Ptr(87500), tRun5Start.UTC().Format(time.RFC3339Nano))
			now = now.Add(40 * time.Second)
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("run 5 err = %v", err)
	}
	rec = assertSession(t, "after run 5 (success)", int64Ptr(127500), "")

	// Run 6: delete claim-1.json so prepareSession must recover accumulated elapsed time from checkout-<hash>.json.
	if err := os.Remove(taskSessionPath(directory, 1)); err != nil {
		t.Fatal(err)
	}
	now = now.Add(time.Minute)
	tRun6Start := now
	err = Run(context.Background(), root, []string{"run", "1", "--worktree", rec.Worktree, "--no-merge"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			assertSession(t, "during run 6 (from checkout-<hash>.json)", int64Ptr(127500), tRun6Start.UTC().Format(time.RFC3339Nano))
			now = now.Add(10 * time.Second)
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("run 6 err = %v", err)
	}
	assertSession(t, "after run 6", int64Ptr(137500), "")
}

func TestLaunchResumesCrashedClaimCappingAtLatestActivity(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	directory := filepath.Join(root, ".git", "tasks")
	run(t, root, "create", "Crashed run recovery", "--body", "requirements")

	now := time.Date(2026, 4, 1, 12, 0, 0, 0, time.UTC)
	clock := func() time.Time { return now }

	// First run establishes worktree + session with 20s elapsed.
	err := Run(context.Background(), root, []string{"run", "1"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			wt := piWorktree(t, child)
			commitImplementation(t, wt, "step1", "v1\n")
			now = now.Add(20 * time.Second)
			return process.Result{Code: 1}
		}),
	})
	if err == nil {
		t.Fatalf("expected run 1 to fail")
	}
	rec, err := readTaskSession(directory, 1)
	if err != nil || rec == nil {
		t.Fatalf("readTaskSession: %v %+v", err, rec)
	}

	// Simulate hard crash (SIGKILL): leave started_at set 1 hour in the past,
	// with latest activity timestamp 37s after crashed start.
	crashedStart := now.Add(time.Minute)
	lastActivity := crashedStart.Add(37 * time.Second)
	appendWatchSessionEntry(t, rec.SessionFile, `{"type":"message","timestamp":"`+lastActivity.Format(time.RFC3339Nano)+`","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash"}]}}`)
	rec.startRun(crashedStart)
	if err := writeTaskSession(directory, 1, *rec); err != nil {
		t.Fatal(err)
	}

	// Resume 1 hour later and run for 15s: must fold 37s (not 1h!) -> 20s + 37s = 57s during run, 72s after.
	now = crashedStart.Add(time.Hour)
	resumeStart := now
	err = Run(context.Background(), root, []string{"run", "1", "--no-merge"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			during, err := readTaskSession(directory, 1)
			if err != nil || during == nil {
				t.Fatalf("during resume readTaskSession: %v %+v", err, during)
			}
			if during.ElapsedMS == nil || *during.ElapsedMS != 57000 {
				t.Fatalf("during resume elapsed_ms = %v, want 57000", during.ElapsedMS)
			}
			if during.StartedAt != resumeStart.UTC().Format(time.RFC3339Nano) {
				t.Fatalf("during resume started_at = %q, want %q", during.StartedAt, resumeStart.UTC().Format(time.RFC3339Nano))
			}
			now = now.Add(15 * time.Second)
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("resume after crash err = %v", err)
	}
	after, err := readTaskSession(directory, 1)
	if err != nil || after == nil {
		t.Fatalf("after resume readTaskSession: %v %+v", err, after)
	}
	if after.ElapsedMS == nil || *after.ElapsedMS != 72000 || after.StartedAt != "" {
		t.Fatalf("after resume = (elapsed=%v, started_at=%q), want (72000, \"\")", after.ElapsedMS, after.StartedAt)
	}

	// Simulate another hard crash where latest activity precedes crashedStart (0s added).
	crashedStart2 := now.Add(10 * time.Minute)
	after.startRun(crashedStart2)
	if err := writeTaskSession(directory, 1, *after); err != nil {
		t.Fatal(err)
	}
	now = crashedStart2.Add(30 * time.Minute)
	err = Run(context.Background(), root, []string{"run", "1", "--no-merge"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			during, err := readTaskSession(directory, 1)
			if err != nil || during == nil {
				t.Fatalf("during resume 2 readTaskSession: %v %+v", err, during)
			}
			if during.ElapsedMS == nil || *during.ElapsedMS != 72000 {
				t.Fatalf("during resume 2 elapsed_ms = %v, want 72000 (clamped 0s crashed segment)", during.ElapsedMS)
			}
			now = now.Add(5 * time.Second)
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("resume 2 err = %v", err)
	}
	final, err := readTaskSession(directory, 1)
	if err != nil || final == nil || final.ElapsedMS == nil || *final.ElapsedMS != 77000 || final.StartedAt != "" {
		t.Fatalf("final = %+v (err %v), want elapsed=77000 started_at=\"\"", final, err)
	}

	// Simulate hard crash where the session file is missing on disk: crashed segment is 0 and prior elapsed is preserved.
	if err := os.Remove(final.SessionFile); err != nil {
		t.Fatal(err)
	}
	crashedStart3 := now.Add(5 * time.Minute)
	final.startRun(crashedStart3)
	if err := writeTaskSession(directory, 1, *final); err != nil {
		t.Fatal(err)
	}
	now = crashedStart3.Add(20 * time.Minute)
	err = Run(context.Background(), root, []string{"run", "1", "--no-merge"}, IO{
		Env: wf.env,
		now: clock,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			during, err := readTaskSession(directory, 1)
			if err != nil || during == nil {
				t.Fatalf("during resume 3 readTaskSession: %v %+v", err, during)
			}
			if during.ElapsedMS == nil || *during.ElapsedMS != 77000 {
				t.Fatalf("during resume 3 elapsed_ms = %v, want 77000 (missing session -> 0s crashed segment)", during.ElapsedMS)
			}
			now = now.Add(3 * time.Second)
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("resume 3 err = %v", err)
	}
	afterMissing, err := readTaskSession(directory, 1)
	if err != nil || afterMissing == nil || afterMissing.ElapsedMS == nil || *afterMissing.ElapsedMS != 80000 || afterMissing.StartedAt != "" {
		t.Fatalf("afterMissing = %+v (err %v), want elapsed=80000 started_at=\"\"", afterMissing, err)
	}
}

func TestTaskSessionElapsedDurationClamping(t *testing.T) {
	t.Parallel()
	int64Ptr := func(v int64) *int64 { return &v }
	maxDur := time.Duration(maxElapsedMS) * time.Millisecond

	var nilSession *taskSession
	if got := nilSession.elapsedDuration(); got != 0 {
		t.Fatalf("nil.elapsedDuration() = %v, want 0", got)
	}

	cases := []struct {
		name      string
		elapsedMS *int64
		want      time.Duration
	}{
		{name: "nil", elapsedMS: nil, want: 0},
		{name: "min-int64", elapsedMS: int64Ptr(math.MinInt64), want: 0},
		{name: "negative", elapsedMS: int64Ptr(-1), want: 0},
		{name: "zero", elapsedMS: int64Ptr(0), want: 0},
		{name: "positive", elapsedMS: int64Ptr(1234), want: 1234 * time.Millisecond},
		{name: "max-minus-one", elapsedMS: int64Ptr(maxElapsedMS - 1), want: time.Duration(maxElapsedMS-1) * time.Millisecond},
		{name: "exact-max-boundary", elapsedMS: int64Ptr(maxElapsedMS), want: maxDur},
		{name: "max-plus-one", elapsedMS: int64Ptr(maxElapsedMS + 1), want: maxDur},
		{name: "max-int64", elapsedMS: int64Ptr(math.MaxInt64), want: maxDur},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			rec := &taskSession{ElapsedMS: tc.elapsedMS}
			if got := rec.elapsedDuration(); got != tc.want {
				t.Fatalf("elapsedDuration(%v) = %v, want %v", tc.elapsedMS, got, tc.want)
			}
		})
	}
}

func TestTaskSessionFinishRunClamping(t *testing.T) {
	t.Parallel()
	int64Ptr := func(v int64) *int64 { return &v }
	t0 := time.Date(2026, 4, 1, 10, 0, 0, 0, time.UTC)

	cases := []struct {
		name      string
		elapsedMS *int64
		finishAt  time.Time
		wantMS    int64
	}{
		{
			name:      "max-minus-one-plus-1ms-reaches-max",
			elapsedMS: int64Ptr(maxElapsedMS - 1),
			finishAt:  t0.Add(time.Millisecond),
			wantMS:    maxElapsedMS,
		},
		{
			name:      "max-minus-one-plus-10s-clamps",
			elapsedMS: int64Ptr(maxElapsedMS - 1),
			finishAt:  t0.Add(10 * time.Second),
			wantMS:    maxElapsedMS,
		},
		{
			name:      "exact-max-plus-5s-clamps",
			elapsedMS: int64Ptr(maxElapsedMS),
			finishAt:  t0.Add(5 * time.Second),
			wantMS:    maxElapsedMS,
		},
		{
			name:      "max-plus-one-plus-5s-clamps",
			elapsedMS: int64Ptr(maxElapsedMS + 1),
			finishAt:  t0.Add(5 * time.Second),
			wantMS:    maxElapsedMS,
		},
		{
			name:      "max-int64-plus-5s-clamps",
			elapsedMS: int64Ptr(math.MaxInt64),
			finishAt:  t0.Add(5 * time.Second),
			wantMS:    maxElapsedMS,
		},
		{
			name:      "max-int64-with-backwards-clock-preserves-clamped-max",
			elapsedMS: int64Ptr(math.MaxInt64),
			finishAt:  t0.Add(-5 * time.Second),
			wantMS:    maxElapsedMS,
		},
		{
			name:      "zero-plus-saturated-delta-clamps",
			elapsedMS: int64Ptr(0),
			finishAt:  t0.AddDate(400, 0, 0),
			wantMS:    maxElapsedMS,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			rec := &taskSession{ElapsedMS: tc.elapsedMS}
			rec.startRun(t0)
			rec.finishRun(tc.finishAt)
			if rec.StartedAt != "" {
				t.Fatalf("StartedAt = %q, want empty", rec.StartedAt)
			}
			if rec.ElapsedMS == nil || *rec.ElapsedMS != tc.wantMS {
				t.Fatalf("ElapsedMS = %v, want %d", rec.ElapsedMS, tc.wantMS)
			}
		})
	}
}

func TestPiWithoutNewCommitsPreservesMergedAndDoneStatus(t *testing.T) {
	t.Parallel()

	t.Run("merged", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		repo, root := wf.repo, wf.root
		run(t, root, "create", "Merged task", "--body", "requirements")
		if out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			commitImplementation(t, piWorktree(t, child), "feature.txt", "implemented\n")
			return process.Result{}
		}, "run", "1"); err != nil {
			t.Fatalf("initial run: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "merged")

		// Advance main so rerunning starts a fresh worktree at the current destination tip.
		mainTip := commitImplementation(t, root, "later.txt", "main moved\n")
		before := run(t, root, "show", "1", "--raw")

		slave, readOut := testutil.CapturePTY(t, 120)
		var worktree, session string
		err := Run(context.Background(), root, []string{"pi", "1"}, IO{
			In:  slave,
			Out: slave,
			Env: testutil.EnvWithOverrides(wf.env, "NO_COLOR=1"),
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				worktree, session = piWorktree(t, child), child.Args[2]
				if got := fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD"); got != mainTip {
					t.Fatalf("fresh worktree HEAD = %s, want current main %s", got, mainTip)
				}
				assertTaskStatus(t, root, 1, "active")
				return process.Result{}
			}),
		})
		out := readOut()
		if err != nil {
			t.Fatalf("tasks pi 1 on merged task failed: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "merged")
		if after := run(t, root, "show", "1", "--raw"); after != before {
			t.Fatalf("task content changed:\nbefore:\n%s\nafter:\n%s", before, after)
		}
		if got := fixtureRevision(t, repo, mainRef); got != mainTip {
			t.Fatalf("main moved from %s to %s", mainTip, got)
		}
		wantHeadline := "EXAMPLE-1 (Merged task) remains merged without new changes.\n"
		wantCheckout := fmt.Sprintf("Checkout: %s; session: %s\n", worktree, session)
		if !strings.Contains(out, wantHeadline) || !strings.Contains(out, wantCheckout) {
			t.Fatalf("output = %q, want %q and %q", out, wantHeadline, wantCheckout)
		}
		if strings.Contains(out, "closed without changes") {
			t.Fatalf("unexpected close output: %q", out)
		}
	})

	t.Run("merged-with-new-commit-marks-done", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		repo, root := wf.repo, wf.root
		run(t, root, "create", "Merged follow-up", "--body", "requirements")
		if out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			commitImplementation(t, piWorktree(t, child), "feature.txt", "v1\n")
			return process.Result{}
		}, "run", "1"); err != nil {
			t.Fatalf("initial run: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "merged")
		mainTip := fixtureRevision(t, repo, mainRef)

		slave, readOut := testutil.CapturePTY(t, 120)
		err := Run(context.Background(), root, []string{"pi", "1"}, IO{
			In:  slave,
			Out: slave,
			Env: testutil.EnvWithOverrides(wf.env, "NO_COLOR=1"),
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				commitImplementation(t, piWorktree(t, child), "followup.txt", "v2\n")
				return process.Result{}
			}),
		})
		out := readOut()
		if err != nil {
			t.Fatalf("tasks pi 1 with new commit failed: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "done")
		if !strings.Contains(out, "EXAMPLE-1 (Merged follow-up) ready for review.\n") {
			t.Fatalf("output = %q, want ready for review", out)
		}
		if got := fixtureRevision(t, repo, mainRef); got != mainTip {
			t.Fatalf("interactive pi merged into main: %s != %s", got, mainTip)
		}
	})

	t.Run("done-already-included", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		repo, root := wf.repo, wf.root
		base := fixtureRevision(t, repo, mainRef)
		run(t, root, "create", "Done task", "--body", "requirements")
		var impl git.ID
		var worktree string
		if out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			worktree = piWorktree(t, child)
			impl = commitImplementation(t, worktree, "done.txt", "implemented\n")
			return process.Result{}
		}, "run", "1", "--no-merge"); err != nil {
			t.Fatalf("initial run --no-merge: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "done")

		// Include the committed work in main without changing task status.
		gittest.PublishRef(t, repo, mainRef, impl, base)
		before := run(t, root, "show", "1", "--raw")

		slave, readOut := testutil.CapturePTY(t, 120)
		var session string
		err := Run(context.Background(), root, []string{"pi", "1"}, IO{
			In:  slave,
			Out: slave,
			Env: testutil.EnvWithOverrides(wf.env, "NO_COLOR=1"),
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				if got := piWorktree(t, child); got != worktree {
					t.Fatalf("resumed worktree = %q, want %q", got, worktree)
				}
				session = child.Args[2]
				assertTaskStatus(t, root, 1, "active")
				return process.Result{}
			}),
		})
		out := readOut()
		if err != nil {
			t.Fatalf("tasks pi 1 on included done task failed: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "done")
		if after := run(t, root, "show", "1", "--raw"); after != before {
			t.Fatalf("task content changed:\nbefore:\n%s\nafter:\n%s", before, after)
		}
		wantHeadline := "EXAMPLE-1 (Done task) remains done without new changes.\n"
		wantCheckout := fmt.Sprintf("Checkout: %s; session: %s\n", worktree, session)
		if !strings.Contains(out, wantHeadline) || !strings.Contains(out, wantCheckout) {
			t.Fatalf("output = %q, want %q and %q", out, wantHeadline, wantCheckout)
		}
		if strings.Contains(out, "closed without changes") {
			t.Fatalf("unexpected close output: %q", out)
		}
	})

	for _, initial := range []string{"open", "blocked", "active"} {
		t.Run("interactive-"+initial+"-blocks", func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			repo, root := wf.repo, wf.root
			run(t, root, "create", "Incomplete "+initial, "--body", "requirements")
			if initial != "open" {
				if err := setResult(context.Background(), repo, store.Prefix("EXAMPLE"), "main", 1, initial, ""); err != nil {
					t.Fatal(err)
				}
			}

			slave, _ := testutil.CapturePTY(t, 120)
			err := Run(context.Background(), root, []string{"pi", "1"}, IO{
				In:  slave,
				Out: slave,
				Env: testutil.EnvWithOverrides(wf.env, "NO_COLOR=1"),
				Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
					piWorktree(t, child)
					return process.Result{}
				}),
			})
			if err == nil || !strings.Contains(err.Error(), "Pi exited without implementation commits") {
				t.Fatalf("tasks pi 1 on %s task: got %v, want no-commits error", initial, err)
			}
			assertTaskStatus(t, root, 1, "blocked")
		})
	}

	t.Run("interactive-closed-stays-closed", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		root := wf.root
		run(t, root, "create", "Already closed", "--body", "requirements")
		run(t, root, "close", "1", "--body", "wontfix")

		slave, readOut := testutil.CapturePTY(t, 120)
		err := Run(context.Background(), root, []string{"pi", "1"}, IO{
			In:  slave,
			Out: slave,
			Env: testutil.EnvWithOverrides(wf.env, "NO_COLOR=1"),
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				piWorktree(t, child)
				return process.Result{}
			}),
		})
		out := readOut()
		if err != nil {
			t.Fatalf("tasks pi 1 on closed task failed: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "closed")
		if !strings.Contains(out, "EXAMPLE-1 (Already closed) closed without changes.\n") {
			t.Fatalf("output = %q, want closed without changes", out)
		}
		if raw := run(t, root, "show", "1", "--raw"); !strings.Contains(raw, "Pi exited successfully without new implementation changes.") {
			t.Fatalf("expected default close note in task content:\n%s", raw)
		}
	})

	t.Run("noninteractive-run-on-merged-still-closes", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		root := wf.root
		run(t, root, "create", "Merged headless", "--body", "requirements")
		if out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			commitImplementation(t, piWorktree(t, child), "feature.txt", "implemented\n")
			return process.Result{}
		}, "run", "1"); err != nil {
			t.Fatalf("initial run: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "merged")

		out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			return process.Result{}
		}, "run", "1")
		if err != nil {
			t.Fatalf("tasks run 1 on merged task failed: %v\n%s", err, out)
		}
		assertTaskStatus(t, root, 1, "closed")
		if !strings.Contains(out, "EXAMPLE-1 (Merged headless) closed without changes.\n") {
			t.Fatalf("output = %q, want closed without changes", out)
		}
		if raw := run(t, root, "show", "1", "--raw"); !strings.Contains(raw, "Pi exited successfully without new implementation changes.") {
			t.Fatalf("expected default close note in task content:\n%s", raw)
		}
	})
}

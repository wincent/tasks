package cli

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/testutil"
)

func TestProgramStatusRunAndGoSuccess(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name      string
		args      []string
		setupTask bool
		commit    bool
	}{
		{name: "run merged", args: []string{"run", "1"}, setupTask: true, commit: true},
		{name: "run no-merge", args: []string{"run", "1", "--no-merge"}, setupTask: true, commit: true},
		{name: "run closed without changes", args: []string{"run", "1"}, setupTask: true, commit: false},
		{name: "go merged", args: []string{"go", "Ship status"}, setupTask: false, commit: true},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			if tc.setupTask {
				run(t, wf.root, "create", "Status test", "--body", "requirements")
			}

			out, readOut := testutil.CapturePTY(t, 120)
			var diag bytes.Buffer
			env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
			err := Run(context.Background(), wf.root, tc.args, IO{
				Out: out,
				Err: &diag,
				Env: env,
				Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
					if tc.commit {
						commitImplementation(t, piWorktree(t, child), "status.txt", "ok\n")
					}
					return process.Result{}
				}),
			})
			gotOut := readOut()
			if err != nil {
				t.Fatalf("%v failed: %v\nstderr: %s", tc.args, err, diag.String())
			}
			testutil.AssertOSC7501States(t, gotOut, "working", "done")
			if strings.Contains(diag.String(), "7501;") {
				t.Fatalf("unexpected OSC 7501 sequence on stderr: %q", diag.String())
			}
		})
	}
}

func TestProgramStatusFailuresEmitError(t *testing.T) {
	t.Parallel()
	t.Run("pi exit non-zero", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Failing run", "--body", "requirements")
		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"run", "1"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				piWorktree(t, child)
				return process.Result{Code: 17}
			}),
		})
		gotOut := readOut()
		if err == nil || ExitCode(err) != 17 {
			t.Fatalf("got error %v, want exit 17", err)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("pi needs attention", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Attention run", "--body", "requirements")
		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"run", "1"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				piWorktree(t, child)
				_, _ = fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: clarify requirement."}]}}`)
				return process.Result{}
			}),
		})
		gotOut := readOut()
		if err == nil {
			t.Fatal("expected error for Needs attention response")
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("merge conflict", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		commitImplementation(t, wf.root, "conflict.txt", "base\n")
		run(t, wf.root, "create", "Merge conflict", "--body", "requirements")
		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"run", "1"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				commitImplementation(t, piWorktree(t, child), "conflict.txt", "task\n")
				commitImplementation(t, wf.root, "conflict.txt", "main\n")
				return process.Result{}
			}),
		})
		gotOut := readOut()
		if err == nil {
			t.Fatal("expected merge conflict error")
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("post-checkout hook failure", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Hook failure", "--body", "requirements")
		hookPath := filepath.Join(wf.root, ".git", "hooks", "post-checkout")
		if err := os.MkdirAll(filepath.Dir(hookPath), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(hookPath, []byte("#!/bin/sh\nexit 1\n"), 0700); err != nil {
			t.Fatal(err)
		}

		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"run", "1"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				if filepath.Base(child.Args[0]) == "post-checkout" {
					return process.Result{Code: 1}
				}
				t.Fatalf("unexpected command after hook failure: %v", child.Args)
				return process.Result{}
			}),
		})
		gotOut := readOut()
		if err == nil {
			t.Fatal("expected post-checkout hook error")
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("go failure emits error", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"go", "Failing go"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				piWorktree(t, child)
				return process.Result{Code: 17}
			}),
		})
		gotOut := readOut()
		if err == nil || ExitCode(err) != 17 {
			t.Fatalf("got error %v, want exit 17", err)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("resumed checkout emits working and done with distinct id", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "Resume status", "--body", "requirements")
		env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")

		out1, readOut1 := testutil.CapturePTY(t, 120)
		var diag1 bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"run", "1"}, IO{
			Out: out1,
			Err: &diag1,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				piWorktree(t, child)
				return process.Result{Code: 17}
			}),
		})
		got1 := readOut1()
		if err == nil || ExitCode(err) != 17 {
			t.Fatalf("first run: got error %v, want exit 17", err)
		}
		testutil.AssertOSC7501States(t, got1, "working", "error")

		out2, readOut2 := testutil.CapturePTY(t, 120)
		var diag2 bytes.Buffer
		err = Run(context.Background(), wf.root, []string{"run", "1"}, IO{
			Out: out2,
			Err: &diag2,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				commitImplementation(t, piWorktree(t, child), "resumed.txt", "ok\n")
				return process.Result{}
			}),
		})
		got2 := readOut2()
		if err != nil {
			t.Fatalf("second run failed: %v\nstderr: %s", err, diag2.String())
		}
		testutil.AssertOSC7501States(t, got2, "working", "done")
		id1 := testutil.ParseTmuxOSC7501(t, got1)[0].ID
		id2 := testutil.ParseTmuxOSC7501(t, got2)[0].ID
		if id1 == id2 {
			t.Fatalf("expected distinct OSC 7501 ids across runs, both were %q", id1)
		}
	})
}

func TestProgramStatusCancellationClearsRecord(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	run(t, wf.root, "create", "Cancelled run", "--body", "requirements")

	ctx, cancel := context.WithCancel(context.Background())
	out, readOut := testutil.CapturePTY(t, 120)
	var diag bytes.Buffer
	env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
	err := Run(ctx, wf.root, []string{"run", "1"}, IO{
		Out: out,
		Err: &diag,
		Env: env,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			piWorktree(t, child)
			cancel()
			return process.Result{Code: -2}
		}),
	})
	gotOut := readOut()
	if err == nil || !errors.Is(err, context.Canceled) {
		t.Fatalf("got error %v, want context.Canceled", err)
	}
	testutil.AssertOSC7501States(t, gotOut, "working", "clear")
}

func TestProgramStatusLaunchWiring(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name       string
		args       []string
		setupTask  bool
		commit     bool
		configYAML string
		envUpdates []string
		wantStates []string
	}{
		{
			name:       "run disabled via config",
			args:       []string{"run", "1"},
			setupTask:  true,
			configYAML: "terminal:\n  status: false\n",
			envUpdates: []string{"TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color"},
			wantStates: nil,
		},
		{
			name:       "go disabled via env",
			args:       []string{"go", "Disabled status"},
			setupTask:  false,
			envUpdates: []string{"TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color", "TASKS_TERMINAL_STATUS=0"},
			wantStates: nil,
		},
		{
			name:       "env enable still respects outside tmux gating",
			args:       []string{"run", "1"},
			setupTask:  true,
			envUpdates: []string{"TMUX", "TERM=xterm-256color", "TASKS_TERMINAL_STATUS=1"},
			wantStates: nil,
		},
		{
			name:       "no color still emits program status",
			args:       []string{"run", "1"},
			setupTask:  true,
			envUpdates: []string{"TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color", "NO_COLOR=1"},
			wantStates: []string{"working", "done"},
		},
		{
			name:       "tasks pi does not emit",
			args:       []string{"pi", "1"},
			setupTask:  true,
			commit:     true,
			envUpdates: []string{"TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color"},
			wantStates: nil,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			if tc.setupTask {
				run(t, wf.root, "create", "Status wiring test", "--body", "requirements")
			}

			env := testutil.EnvWithOverrides(wf.env, tc.envUpdates...)
			if tc.configYAML != "" {
				xdg := t.TempDir()
				cfgPath := filepath.Join(xdg, "tasks", "config.yml")
				if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
					t.Fatal(err)
				}
				writeSafetyFile(t, cfgPath, tc.configYAML)
				env = testutil.EnvWithOverrides(env, "XDG_CONFIG_HOME="+xdg)
			}

			slave, readOut := testutil.CapturePTY(t, 120)
			var diag bytes.Buffer
			err := Run(context.Background(), wf.root, tc.args, IO{
				In:  slave,
				Out: slave,
				Err: &diag,
				Env: env,
				Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
					if tc.commit {
						commitImplementation(t, piWorktree(t, child), "ok.txt", "done\n")
					} else {
						piWorktree(t, child)
					}
					return process.Result{}
				}),
			})
			gotOut := readOut()
			if err != nil {
				t.Fatalf("%v failed: %v\nstderr: %s", tc.args, err, diag.String())
			}
			testutil.AssertOSC7501States(t, gotOut, tc.wantStates...)
		})
	}
}

func TestProgramStatusReadOnlyAndPreflight(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	env := testutil.EnvWithOverrides(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")

	t.Run("preflight error emits nothing", func(t *testing.T) {
		slave, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"run", "999"}, IO{
			In:  slave,
			Out: slave,
			Err: &diag,
			Env: env,
		})
		gotOut := readOut()
		if err == nil {
			t.Fatal("expected preflight error for nonexistent task")
		}
		testutil.AssertOSC7501States(t, gotOut)
	})

	t.Run("non-launch command emits nothing", func(t *testing.T) {
		slave, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		err := Run(context.Background(), wf.root, []string{"list"}, IO{
			In:  slave,
			Out: slave,
			Err: &diag,
			Env: env,
		})
		gotOut := readOut()
		if err != nil {
			t.Fatalf("list failed: %v\nstderr: %s", err, diag.String())
		}
		testutil.AssertOSC7501States(t, gotOut)
	})
}

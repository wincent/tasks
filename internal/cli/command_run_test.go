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
	"testing"

	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func assertTaskStatus(t *testing.T, root string, n int, want string) {
	t.Helper()
	actual, err := store.Status(run(t, root, "show", strconv.Itoa(n), "--raw"))
	if err != nil || actual != want {
		t.Fatalf("task %d status = %q, want %q: %v", n, actual, want, err)
	}
}

func TestRunMultipleTasksInOrder(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	run(t, root, "create", "First", "--body", "requirements 1")
	run(t, root, "create", "Second", "--body", "requirements 2")
	run(t, root, "create", "Third", "--body", "requirements 3")

	var ranOrder []int
	sessions := map[string]bool{}
	worktrees := map[string]bool{}

	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree, session := piWorktree(t, child), child.Args[2]
		if sessions[session] {
			t.Fatalf("reused session %s across tasks", session)
		}
		sessions[session] = true
		if worktrees[worktree] {
			t.Fatalf("reused worktree %s across tasks", worktree)
		}
		worktrees[worktree] = true

		head := fixtureHead(t, openFixtureRepo(t, worktree))
		n := taskBranchNumber("EXAMPLE", head.Branch)
		if n == 0 {
			t.Fatalf("unexpected task branch %q", head.Branch)
		}
		ranOrder = append(ranOrder, n)

		// Each task starts from the merged result of earlier tasks in the run.
		switch n {
		case 3:
			commitImplementation(t, worktree, "step3.txt", "three\n")
		case 1:
			if got := string(uiBytes(t, filepath.Join(worktree, "step3.txt"))); got != "three\n" {
				t.Fatalf("task 1 did not see merged task 3 work: %q", got)
			}
			commitImplementation(t, worktree, "step1.txt", "one\n")
		case 2:
			if got := string(uiBytes(t, filepath.Join(worktree, "step3.txt"))); got != "three\n" {
				t.Fatalf("task 2 did not see merged task 3 work: %q", got)
			}
			if got := string(uiBytes(t, filepath.Join(worktree, "step1.txt"))); got != "one\n" {
				t.Fatalf("task 2 did not see merged task 1 work: %q", got)
			}
			commitImplementation(t, worktree, "step2.txt", "two\n")
		default:
			t.Fatalf("unexpected task number %d", n)
		}
		return process.Result{}
	}, "run", "3", "EXAMPLE-1", "2")
	if err != nil {
		t.Fatalf("multi-task run failed: %v\n%s", err, out)
	}
	if !slices.Equal(ranOrder, []int{3, 1, 2}) {
		t.Fatalf("ran order = %v, want [3 1 2]", ranOrder)
	}
	for _, n := range []int{1, 2, 3} {
		assertTaskStatus(t, root, n, "merged")
	}
	for wt := range worktrees {
		if _, err := os.Stat(wt); !os.IsNotExist(err) {
			t.Fatalf("merged worktree %s was not cleaned up: %v", wt, err)
		}
	}
	for name, want := range map[string]string{"step1.txt": "one\n", "step2.txt": "two\n", "step3.txt": "three\n"} {
		if got := string(uiBytes(t, filepath.Join(root, name))); got != want {
			t.Fatalf("main %s = %q, want %q", name, got, want)
		}
	}
}

func TestRunMultipleTasksSharedTopic(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	mainBefore := fixtureRevision(t, repo, mainRef)
	run(t, root, "create", "Topic step 1", "--topic", "feature", "--body", "requirements 1")
	run(t, root, "create", "Topic step 2", "--topic", "feature", "--body", "requirements 2")

	var ran []int
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree := piWorktree(t, child)
		n := taskBranchNumber("EXAMPLE", fixtureHead(t, openFixtureRepo(t, worktree)).Branch)
		ran = append(ran, n)
		if n == 1 {
			commitImplementation(t, worktree, "topic1.txt", "first\n")
		} else {
			if got := string(uiBytes(t, filepath.Join(worktree, "topic1.txt"))); got != "first\n" {
				t.Fatalf("task 2 did not see task 1 on feature topic: %q", got)
			}
			commitImplementation(t, worktree, "topic2.txt", "second\n")
		}
		return process.Result{}
	}, "run", "1", "2")
	if err != nil {
		t.Fatalf("topic multi-task run failed: %v\n%s", err, out)
	}
	if !slices.Equal(ran, []int{1, 2}) {
		t.Fatalf("ran = %v, want [1 2]", ran)
	}
	if got := fixtureRevision(t, repo, mainRef); got != mainBefore {
		t.Fatalf("main changed during topic run: %s != %s", got, mainBefore)
	}
	assertTaskStatus(t, root, 1, "merged")
	assertTaskStatus(t, root, 2, "merged")

	fixtureSwitchBranch(t, repo, "feature")
	if got := string(uiBytes(t, filepath.Join(root, "topic1.txt"))); got != "first\n" {
		t.Fatalf("feature topic1.txt = %q", got)
	}
	if got := string(uiBytes(t, filepath.Join(root, "topic2.txt"))); got != "second\n" {
		t.Fatalf("feature topic2.txt = %q", got)
	}
}

func TestRunMultipleTasksContinuesAfterClosedWithoutChanges(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	run(t, root, "create", "No-op task", "--body", "requirements 1")
	run(t, root, "create", "Real task", "--body", "requirements 2")

	var ran []int
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree := piWorktree(t, child)
		n := taskBranchNumber("EXAMPLE", fixtureHead(t, openFixtureRepo(t, worktree)).Branch)
		ran = append(ran, n)
		if n == 2 {
			commitImplementation(t, worktree, "real.txt", "done\n")
		}
		return process.Result{}
	}, "run", "1", "2")
	if err != nil {
		t.Fatalf("run failed: %v\n%s", err, out)
	}
	if !slices.Equal(ran, []int{1, 2}) {
		t.Fatalf("ran = %v, want [1 2]", ran)
	}
	assertTaskStatus(t, root, 1, "closed")
	assertTaskStatus(t, root, 2, "merged")
	if got := string(uiBytes(t, filepath.Join(root, "real.txt"))); got != "done\n" {
		t.Fatalf("main real.txt = %q", got)
	}
}

func TestRunMultipleTasksStopsOnBlocker(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name     string
		args     []string
		wantCode int
	}{
		{name: "merge-conflict", args: []string{"run", "1", "2", "3"}, wantCode: 1},
		{name: "needs-attention", args: []string{"run", "1", "2", "3"}, wantCode: 1},
		{name: "nonzero-exit", args: []string{"run", "1", "2", "3"}, wantCode: 17},
		{name: "dirty-worktree", args: []string{"run", "1", "2", "3"}, wantCode: 1},
		{name: "missing-task", args: []string{"run", "1", "999", "3"}, wantCode: 1},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			root := wf.root
			commitImplementation(t, root, "conflict.txt", "base\n")
			run(t, root, "create", "Task 1", "--body", "requirements 1")
			run(t, root, "create", "Task 2", "--body", "requirements 2")
			run(t, root, "create", "Task 3", "--body", "requirements 3")

			var ran []int
			out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
				worktree := piWorktree(t, child)
				n := taskBranchNumber("EXAMPLE", fixtureHead(t, openFixtureRepo(t, worktree)).Branch)
				ran = append(ran, n)
				if n == 1 {
					commitImplementation(t, worktree, "one.txt", "ok\n")
					return process.Result{}
				}
				if n == 3 {
					t.Fatal("task 3 should not run after task 2 blocked")
				}
				switch tc.name {
				case "merge-conflict":
					commitImplementation(t, worktree, "conflict.txt", "task 2\n")
					commitImplementation(t, root, "conflict.txt", "main\n")
				case "needs-attention":
					fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: blocked on decision."}]}}`)
				case "nonzero-exit":
					return process.Result{Code: 17}
				case "dirty-worktree":
					writeSafetyFile(t, filepath.Join(worktree, "uncommitted.txt"), "dirty\n")
				}
				return process.Result{}
			}, tc.args...)
			if err == nil {
				t.Fatalf("expected error for %s, got nil\n%s", tc.name, out)
			}
			if got := ExitCode(err); got != tc.wantCode {
				t.Fatalf("ExitCode(%v) = %d, want %d", err, got, tc.wantCode)
			}

			assertTaskStatus(t, root, 1, "merged")
			if tc.name == "missing-task" {
				if !slices.Equal(ran, []int{1}) {
					t.Fatalf("ran = %v, want [1]", ran)
				}
				assertTaskStatus(t, root, 2, "open")
			} else {
				if !slices.Equal(ran, []int{1, 2}) {
					t.Fatalf("ran = %v, want [1 2]", ran)
				}
				assertTaskStatus(t, root, 2, "blocked")
			}
			assertTaskStatus(t, root, 3, "open")
			directory := filepath.Join(root, ".git", "tasks")
			if saved, err := readTaskSession(directory, 3); err != nil || saved != nil {
				t.Fatalf("task 3 should not have a session: %+v, %v", saved, err)
			}
		})
	}
}

func TestRunMultipleTasksModelAndPrompt(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	xdg := t.TempDir()
	cfgPath := filepath.Join(xdg, "tasks", "config.yml")
	if err := os.MkdirAll(filepath.Dir(cfgPath), 0700); err != nil {
		t.Fatal(err)
	}
	writeSafetyFile(t, cfgPath, "models:\n  aliases:\n    sol: openai-codex/gpt-6.2-sol\n")
	wf.env = withEnv(wf.env, "XDG_CONFIG_HOME="+xdg)

	path1 := strings.TrimSpace(run(t, root, "create", "First", "--body", "requirements 1"))
	path2 := strings.TrimSpace(run(t, root, "create", "Second", "--body", "requirements 2"))

	const hint = "Run go test before committing."
	var seen []int
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		worktree := piWorktree(t, child)
		n := taskBranchNumber("EXAMPLE", fixtureHead(t, openFixtureRepo(t, worktree)).Branch)
		seen = append(seen, n)

		idx := slices.Index(child.Args, "--model")
		if idx < 0 || idx+1 >= len(child.Args) || child.Args[idx+1] != "openai-codex/gpt-6.2-sol:high" {
			t.Fatalf("task %d: unexpected --model in %q", n, child.Args)
		}
		prompt := child.Args[len(child.Args)-1]
		wantPath := path1
		if n == 2 {
			wantPath = path2
		}
		if !strings.Contains(prompt, fmt.Sprintf("Read EXAMPLE-%d at %q.", n, wantPath)) {
			t.Fatalf("task %d: prompt missing task reference: %q", n, prompt)
		}
		if !strings.HasSuffix(prompt, "\n\nAdditional instructions for this run:\n"+hint) {
			t.Fatalf("task %d: prompt missing extra instructions: %q", n, prompt)
		}

		commitImplementation(t, worktree, fmt.Sprintf("task%d.txt", n), "ok\n")
		return process.Result{}
	}, "run", "1", "2", "--model", "sol:high", "--prompt", hint)
	if err != nil {
		t.Fatalf("multi-task run with --model and --prompt failed: %v\n%s", err, out)
	}
	if !slices.Equal(seen, []int{1, 2}) {
		t.Fatalf("seen = %v, want [1 2]", seen)
	}
}

func TestRunMultipleTasksUsageErrorsBeforeStartingPi(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	run(t, root, "create", "First", "--body", "requirements 1")
	run(t, root, "create", "Second", "--body", "requirements 2")

	for _, tc := range []struct {
		args []string
		want string
	}{
		{[]string{"run", "1", "2", "--no-merge"}, "--no-merge"},
		{[]string{"run", "1", "2", "--worktree", root}, "--worktree"},
		{[]string{"run", "1", "1"}, "duplicate task number: EXAMPLE-1"},
		{[]string{"run", "EXAMPLE-1", "1"}, "duplicate task number: EXAMPLE-1"},
		{[]string{"run", "1", "OTHER-2"}, "unexpected task prefix OTHER"},
	} {
		out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			t.Fatalf("Pi started for invalid args %v: %v", tc.args, child.Args)
			return process.Result{}
		}, tc.args...)
		if err == nil || ExitCode(err) != 2 || !strings.Contains(err.Error(), tc.want) || out != "" {
			t.Fatalf("%v: got err=%v (code %d) out=%q; want exit 2 containing %q", tc.args, err, ExitCode(err), out, tc.want)
		}
	}
	assertTaskStatus(t, root, 1, "open")
	assertTaskStatus(t, root, 2, "open")
}

func TestRunMultipleTasksProgramStatus(t *testing.T) {
	t.Parallel()
	t.Run("all succeed", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "requirements 1")
		run(t, wf.root, "create", "Two", "--body", "requirements 2")

		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := withEnv(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"run", "1", "2"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				worktree := piWorktree(t, child)
				n := taskBranchNumber("EXAMPLE", fixtureHead(t, openFixtureRepo(t, worktree)).Branch)
				commitImplementation(t, worktree, fmt.Sprintf("s%d.txt", n), "ok\n")
				return process.Result{}
			}),
		})
		gotOut := readOut()
		if err != nil {
			t.Fatalf("run 1 2 failed: %v\nstderr: %s", err, diag.String())
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "done")
	})

	t.Run("second task fails preflight", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "requirements 1")

		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := withEnv(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(context.Background(), wf.root, []string{"run", "1", "999"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				commitImplementation(t, piWorktree(t, child), "s1.txt", "ok\n")
				return process.Result{}
			}),
		})
		gotOut := readOut()
		if err == nil {
			t.Fatal("expected error for missing second task")
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "error")
	})

	t.Run("cancelled during second task", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		run(t, wf.root, "create", "One", "--body", "requirements 1")
		run(t, wf.root, "create", "Two", "--body", "requirements 2")

		ctx, cancel := context.WithCancel(context.Background())
		out, readOut := testutil.CapturePTY(t, 120)
		var diag bytes.Buffer
		env := withEnv(wf.env, "TMUX=/tmp/tmux-1000/default,123,0", "TERM=tmux-256color")
		err := Run(ctx, wf.root, []string{"run", "1", "2"}, IO{
			Out: out,
			Err: &diag,
			Env: env,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				worktree := piWorktree(t, child)
				n := taskBranchNumber("EXAMPLE", fixtureHead(t, openFixtureRepo(t, worktree)).Branch)
				if n == 1 {
					commitImplementation(t, worktree, "s1.txt", "ok\n")
					return process.Result{}
				}
				cancel()
				return process.Result{Code: -2}
			}),
		})
		gotOut := readOut()
		if err == nil || !errors.Is(err, context.Canceled) {
			t.Fatalf("got err %v, want context.Canceled", err)
		}
		testutil.AssertOSC7501States(t, gotOut, "working", "clear")
	})
}

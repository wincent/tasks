package cli

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/testutil"
)

type piFixture func(context.Context, process.Command) process.Result

func (f piFixture) Run(ctx context.Context, cmd process.Command) process.Result { return f(ctx, cmd) }

type workflowFixture struct {
	repo *git.Repository
	root string
	home string
	env  []string
}

var (
	piStubOnce sync.Once
	piStubDir  string
	piStubErr  error
)

func sharedPiStubDir(t *testing.T) string {
	t.Helper()
	piStubOnce.Do(func() {
		dir, err := os.MkdirTemp("", "tasks-test-pi-stub-")
		if err != nil {
			piStubErr = err
			return
		}
		if err := os.WriteFile(filepath.Join(dir, "pi"), []byte("#!/bin/sh\nexit 99\n"), 0500); err != nil {
			_ = os.RemoveAll(dir)
			piStubErr = err
			return
		}
		piStubDir = dir
	})
	if piStubErr != nil {
		t.Fatal(piStubErr)
	}
	return piStubDir
}

func cleanupSharedPiStub() {
	if piStubDir != "" {
		_ = os.RemoveAll(piStubDir)
	}
}

func taskWorkflowFixture(t *testing.T) workflowFixture {
	t.Helper()
	return taskWorkflowFixtureWith(t, "main", "prefix: EXAMPLE\n")
}

func taskWorkflowFixtureWith(t *testing.T, branch, config string) workflowFixture {
	t.Helper()
	path := sharedPiStubDir(t)
	home := t.TempDir()
	env := testutil.EnvWithOverrides(nil,
		"PATH="+path+string(os.PathListSeparator)+os.Getenv("PATH"),
		"PI_CODING_AGENT_DIR=",
		"HOME="+home,
		"XDG_CONFIG_HOME",
		"TASKS_TERMINAL_STATUS",
	)
	repo, root := initFixtureRepo(t, branch)
	gittest.SeedLocalTasks(t, repo, config)
	// Keep task worktrees out of main's status without relying on a global ignore.
	info := filepath.Join(root, ".git", "info")
	if err := os.MkdirAll(info, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(info, "exclude"), []byte("/.agent-worktrees/\n"))
	return workflowFixture{repo: repo, root: root, home: home, env: env}
}

func (w workflowFixture) invokePi(ctx context.Context, root string, f piFixture, args ...string) (string, error) {
	var out bytes.Buffer
	err := Run(ctx, root, args, IO{Out: &out, Err: &out, Runner: f, Env: w.env})
	return out.String(), err
}

// Like Pi, the fixture gets its work directory from the selected transcript,
// not from the launch directory used by the sandbox wrapper.
func piWorktree(t *testing.T, child process.Command) string {
	t.Helper()
	if len(child.Args) < 3 || child.Args[1] != "--session" {
		t.Fatalf("expected an explicit Pi session: %v", child.Args)
	}
	f, err := os.Open(child.Args[2])
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	var header struct {
		Cwd string `json:"cwd"`
	}
	if err := json.NewDecoder(f).Decode(&header); err != nil {
		t.Fatal(err)
	}
	if !filepath.IsAbs(header.Cwd) || !inside(header.Cwd, child.Directory) || header.Cwd == child.Directory {
		t.Fatalf("Pi worktree %q should be inside launch directory %q", header.Cwd, child.Directory)
	}
	return header.Cwd
}

type cancelOnOutput struct {
	bytes.Buffer
	cancel context.CancelFunc
}

func (w *cancelOnOutput) Write(p []byte) (int, error) {
	w.cancel()
	return w.Buffer.Write(p)
}

func assertTail(t *testing.T, root, want string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	transcript := &cancelOnOutput{cancel: cancel}
	err := Run(ctx, root, []string{"tail", "1"}, IO{Out: transcript})
	if !errors.Is(err, context.Canceled) || !strings.Contains(transcript.String(), want) {
		t.Fatalf("expected to tail %q: %v\n%s", want, err, transcript)
	}
}

func TestTaskRunStartsAtMainAndMergesWithoutChecks(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	main := commitImplementation(t, root, "base.txt", "from main\n")
	fixtureCreateAndSwitchBranch(t, repo, "other", "HEAD")
	other := commitImplementation(t, root, "other.txt", "unrelated\n")
	testutil.WriteFile(t, filepath.Join(root, "unsaved.txt"), []byte("preserve\n"))
	path := strings.TrimSpace(run(t, root, "create", "Ship something", "--body", "requirements"))
	run(t, root, "comment", "1", "--body", "Also cover this.\n\nStatus: example in a note")
	var checkoutPath, sessionPath string
	var delivered git.ID
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		checkoutPath, sessionPath = piWorktree(t, child), child.Args[2]
		if child.Directory != root || filepath.Dir(sessionPath) != filepath.Join(wf.home, ".pi", "agent", "sessions", "dev.wincent.tasks") {
			t.Fatalf("unexpected Pi launch directory %q or session path %q", child.Directory, sessionPath)
		}
		if head := fixtureRevision(t, openFixtureRepo(t, checkoutPath), "HEAD"); head != main {
			t.Fatalf("started at %s, main %s", head, main)
		}
		if prompt := child.Args[len(child.Args)-1]; !strings.Contains(prompt, path) || strings.Contains(prompt, "task complete") {
			t.Fatal(prompt)
		}
		if out := run(t, root, "status", "--json"); !strings.Contains(out, `"status": "active"`) {
			t.Fatal(out)
		}
		fmt.Fprintln(child.Out, `{"type":"tool_execution_start","toolName":"bash"}`)
		delivered = commitImplementation(t, checkoutPath, ".gitignore", "ignored.log\n")
		testutil.WriteFile(t, filepath.Join(checkoutPath, "ignored.log"), []byte("discard only ignored content"))
		f, err := os.OpenFile(sessionPath, os.O_APPEND|os.O_WRONLY, 0600)
		if err != nil {
			t.Fatal(err)
		}
		fmt.Fprintln(f, `{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}`)
		if err := f.Close(); err != nil {
			t.Fatal(err)
		}
		assertTail(t, root, "Done.") // The task runner still holds the run lock.
		return process.Result{}
	}, "run", "1")
	if err != nil || !strings.Contains(out, "Running bash") ||
		!strings.Contains(out, "Merging EXAMPLE-1 (Ship something) into local main...\n") ||
		!strings.Contains(out, "EXAMPLE-1 (Ship something) merged into local main.\n") {
		t.Fatalf("%v\n%s", err, out)
	}
	assertTaskStatus(t, root, 1, "merged")
	if head := fixtureHead(t, repo); head.ID != other {
		t.Fatal("unrelated checkout moved")
	}
	if got := fixtureRevision(t, repo, mainRef); got != delivered {
		t.Fatal("implementation not in main")
	}
	if _, err := os.Stat(checkoutPath); !os.IsNotExist(err) {
		t.Fatalf("checkout retained: %v", err)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "unsaved.txt"))); got != "preserve\n" {
		t.Fatal(got)
	}
	directory := filepath.Join(root, ".git", "tasks")
	if record, err := readTaskSession(directory, 1); err != nil || record == nil || record.SessionFile != sessionPath || record.SessionID == nil || filepath.Base(sessionPath) != *record.SessionID+".jsonl" || record.Worktree != checkoutPath || record.Branch == "" {
		t.Fatalf("lost session association: %+v, %v", record, err)
	}
	if _, err := os.Stat(filepath.Join(directory, "sessions")); !os.IsNotExist(err) {
		t.Fatalf("unexpected local transcript store: %v", err)
	}
	assertTail(t, root, "Done.")
	// Reconcile via the retained branch, without a checkout or a progress line.
	if out, diagnostic, err := invoke(root, "", "merge", "1"); err != nil || diagnostic != "" ||
		out != "EXAMPLE-1 (Ship something) merged into local main.\n" {
		t.Fatalf("merge retry = %q, %q, %v", out, diagnostic, err)
	}
}

func TestRunReviewThenMergeAmendedBranch(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	run(t, root, "create", "Review", "--body-file", "-", "--help") // Help is side-effect free.
	run(t, root, "create", "Review", "--body", "requirements")
	base := fixtureRevision(t, repo, mainRef)
	var checkoutPath string
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		checkoutPath = piWorktree(t, child)
		commitImplementation(t, checkoutPath, "one.txt", "first\n")
		return process.Result{}
	}, "run", "1", "--no-merge")
	if err != nil || !strings.Contains(out, "ready for review") {
		t.Fatalf("%v\n%s", err, out)
	}
	assertTaskStatus(t, root, 1, "done")
	if got := fixtureRevision(t, repo, mainRef); got != base {
		t.Fatal("review run merged")
	}
	if got := strings.TrimSpace(run(t, root, "worktree", "1")); filepath.Join(root, got) != checkoutPath {
		t.Fatal(got)
	}
	commitImplementation(t, checkoutPath, "two.txt", "amendment\n")
	commitImplementation(t, root, "meanwhile.txt", "main advanced\n")
	run(t, checkoutPath, "merge") // Infer the task from the checked-out branch.
	assertTaskStatus(t, root, 1, "merged")
	for _, name := range []string{"one.txt", "two.txt", "meanwhile.txt"} {
		testutil.ReadFile(t, filepath.Join(root, name))
	}
	branch := strings.TrimPrefix(fixtureHead(t, openFixtureRepo(t, checkoutPath)).Branch, "refs/heads/")
	testutil.WriteFile(t, filepath.Join(checkoutPath, "unfinished.txt"), []byte("keep\n"))
	if out := run(t, root, "cleanup", "1", "--apply"); !strings.Contains(out, "Keep branch "+branch+": still checked out") {
		t.Fatal(out)
	}
	testutil.ReadFile(t, filepath.Join(checkoutPath, "unfinished.txt"))
	if err := os.Remove(filepath.Join(checkoutPath, "unfinished.txt")); err != nil {
		t.Fatal(err)
	}
	if out := run(t, checkoutPath, "cleanup", "1"); !strings.Contains(out, "current directory is inside") || !strings.Contains(out, "Keep branch "+branch+": still checked out") {
		t.Fatal(out)
	}
	if out := run(t, root, "cleanup", "1"); !strings.Contains(out, "Would remove "+checkoutPath) || !strings.Contains(out, "Would remove branch "+branch) {
		t.Fatal(out)
	}
	if out := run(t, root, "cleanup", "1", "--apply"); !strings.Contains(out, "Removed "+checkoutPath) || !strings.Contains(out, "Removed branch "+branch) {
		t.Fatal(out)
	}
	if _, err := os.Stat(checkoutPath); !os.IsNotExist(err) {
		t.Fatalf("checkout not removed: %v", err)
	}
	if fixtureHasBranch(t, repo, branch) {
		t.Fatalf("branch not removed: %s", branch)
	}
}

func TestRunKeepsWorkOnFailureOrInterruption(t *testing.T) {
	t.Parallel()
	// All four committed-failure modes leave identical on-disk state after the
	// first run, so only run the second resume-and-merge cycle on the two
	// distinct post-failure states (uncommitted dirty worktree and committed).
	for _, tc := range []struct {
		mode   string
		resume bool
	}{
		{mode: "dirty", resume: true},
		{mode: "nonzero", resume: true},
		{mode: "interrupt"},
		{mode: "question"},
		{mode: "pi-error"},
	} {
		t.Run(tc.mode, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			repo, root := wf.repo, wf.root
			base := fixtureRevision(t, repo, mainRef)
			run(t, root, "create", "Continuation", "--body", "requirements")
			var worktree, session string
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			out, err := wf.invokePi(ctx, root, func(_ context.Context, child process.Command) process.Result {
				worktree, session = piWorktree(t, child), child.Args[2]
				fails(t, root, "already has a running agent", "run", "1")
				if tc.mode == "dirty" {
					testutil.WriteFile(t, filepath.Join(worktree, "partial"), []byte("keep\n"))
					return process.Result{}
				}
				commitImplementation(t, worktree, "partial", "keep\n")
				switch tc.mode {
				case "nonzero":
					return process.Result{Code: 7}
				case "interrupt":
					cancel()
				case "question":
					fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: a question"}]}}`)
				case "pi-error":
					fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"provider failed"}}`)
				}
				return process.Result{}
			}, "run", "1")
			if err == nil || !strings.Contains(err.Error(), "needs attention") {
				t.Fatalf("%v\n%s", err, out)
			}
			assertTaskStatus(t, root, 1, "blocked")
			if got := fixtureRevision(t, repo, mainRef); got != base {
				t.Fatal("failed run merged")
			}
			testutil.ReadFile(t, filepath.Join(worktree, "partial"))
			if record, err := readTaskSession(filepath.Join(root, ".git", "tasks"), 1); err != nil || record == nil || record.Worktree != worktree || record.SessionFile != session {
				t.Fatalf("lost session association: %+v, %v", record, err)
			}
			if !tc.resume {
				return
			}
			out, err = wf.invokePi(context.Background(), worktree, func(_ context.Context, child process.Command) process.Result {
				if child.Directory != root || piWorktree(t, child) != worktree || child.Args[2] != session {
					t.Fatalf("did not continue %s %s: %+v", worktree, session, child)
				}
				commitImplementation(t, worktree, "partial", "finish\n")
				return process.Result{}
			}, "run", "1")
			if err != nil {
				t.Fatalf("%v\n%s", err, out)
			}
			assertTaskStatus(t, root, 1, "merged")
		})
	}
}

func TestRunRejectsMissingPromptBeforeStartingPi(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	run(t, root, "create", "Missing prompt", "--body", "requirements")

	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		t.Fatalf("Pi started with invalid arguments: %v", child.Args)
		return process.Result{}
	}, "run", "1", "--prompt", "--no-merge")
	if err == nil || err.Error() != "--prompt requires a value" || ExitCode(err) != 2 || out != "" {
		t.Fatalf("expected a usage error with no launch output, got %v\n%s", err, out)
	}
	assertTaskStatus(t, root, 1, "open")
}

func TestRunPromptIsPerInvocation(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	path := strings.TrimSpace(run(t, root, "create", "Per-run instructions", "--body", "requirements"))
	base := fixtureRevision(t, repo, mainRef)
	const first = "Run the unit tests first."
	const retry = "- Don't run Chrome tests.\n- Run the worker suite."
	var worktree, session, standard string
	for i, hint := range []string{first, retry, ""} {
		args := []string{"run", "1", "--no-merge"}
		if hint != "" {
			args = append(args, "--prompt", hint)
		}
		out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			checkout := piWorktree(t, child)
			if i == 0 {
				worktree, session = checkout, child.Args[2]
			} else if checkout != worktree || child.Args[2] != session {
				t.Fatalf("did not resume checkout %q and session %q: %v", worktree, session, child.Args)
			}
			if len(child.Args) != 7 || child.Args[5] != "--" {
				t.Fatalf("expected a single prompt argument after --: %v", child.Args)
			}
			prompt := child.Args[6]
			if hint != "" {
				var ok bool
				prompt, ok = strings.CutSuffix(prompt, "\n\nAdditional instructions for this run:\n"+hint)
				if !ok {
					t.Fatalf("expected hint appended verbatim, got %q", child.Args[6])
				}
			}
			if i == 0 {
				standard = prompt
				want := fmt.Sprintf("Read EXAMPLE-1 at %q. Work only in this checkout on the current task branch, and do not edit the task file directly. Implement the task, run proportionate checks, commit your changes, and summarize what changed and which checks ran. If no changes are needed, explain why. If you cannot finish, start your final response with 'Needs attention:' and explain what remains. Do not merge; `tasks` handles task status and merging.", path)
				if standard != want {
					t.Fatalf("standard prompt = %q, want %q", standard, want)
				}
			} else if prompt != standard {
				t.Fatalf("standard prompt changed: got %q, want %q", prompt, standard)
			}
			if i == 0 {
				fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Needs attention: which checks should I run?"}]}}`)
			} else if i == 1 {
				commitImplementation(t, worktree, "implementation", "keep\n")
			}
			return process.Result{}
		}, args...)
		if i == 0 {
			if err == nil || !strings.Contains(err.Error(), "needs attention") {
				t.Fatalf("%v\n%s", err, out)
			}
			assertTaskStatus(t, root, 1, "blocked")
		} else {
			if err != nil || !strings.Contains(out, "ready for review") {
				t.Fatalf("%v\n%s", err, out)
			}
			assertTaskStatus(t, root, 1, "done")
		}
		if task := run(t, root, "show", "1", "--raw"); strings.Contains(task, first) || strings.Contains(task, retry) {
			t.Fatalf("hint leaked into task file: %q", task)
		}
	}
	if got := fixtureRevision(t, repo, mainRef); got != base {
		t.Fatal("review run merged")
	}
}

func TestPiPromptIsPerInvocation(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	path := strings.TrimSpace(run(t, root, "create", "Interactive instructions", "--body", "requirements"))
	base := fixtureRevision(t, repo, mainRef)
	const first = "Skip Chrome tests."
	const retry = "- Skip the browser suite.\n- Still run the worker suite."
	fails(t, root, "`tasks pi` requires a terminal", "pi", "1", "--prompt", first)

	slave, _ := testutil.CapturePTY(t, 0)

	var worktree, session, standard string
	for i, hint := range []string{first, retry, ""} {
		args := []string{"pi", "1"}
		if hint != "" {
			args = append(args, "--prompt", hint)
		}
		runner := piFixture(func(_ context.Context, child process.Command) process.Result {
			if child.In != slave || child.Out != slave || len(child.Args) != 5 || child.Args[3] != "--" {
				t.Fatalf("expected an interactive launch with one prompt argument: %+v", child)
			}
			checkout, prompt := piWorktree(t, child), child.Args[4]
			if hint != "" {
				var ok bool
				prompt, ok = strings.CutSuffix(prompt, "\n\nAdditional instructions for this run:\n"+hint)
				if !ok {
					t.Fatalf("expected hint appended verbatim, got %q", child.Args[4])
				}
			}
			if i == 0 {
				worktree, session, standard = checkout, child.Args[2], prompt
				want := fmt.Sprintf("Read EXAMPLE-1 at %q. Work only in this checkout on the current task branch, and do not edit the task file directly. Ask if anything is unclear or needs a decision; otherwise implement the task, run proportionate checks, and commit your changes before exiting. Do not merge; `tasks` handles task status and merging.", path)
				if standard != want {
					t.Fatalf("interactive prompt = %q, want %q", standard, want)
				}
				if strings.Contains(standard, "Needs attention:") {
					t.Fatalf("interactive prompt should not contain Needs attention:: %q", standard)
				}
				commitImplementation(t, checkout, "implementation", "keep\n")
			} else if checkout != worktree || child.Args[2] != session || prompt != standard {
				t.Fatalf("expected checkout %q, session %q and standard prompt %q, got %q: %v", worktree, session, standard, checkout, child.Args)
			}
			return process.Result{}
		})
		if err := Run(context.Background(), root, args, IO{In: slave, Out: slave, Runner: runner, Env: wf.env}); err != nil {
			t.Fatal(err)
		}
		assertTaskStatus(t, root, 1, "done")
		if task := run(t, root, "show", "1", "--raw"); strings.Contains(task, first) || strings.Contains(task, retry) {
			t.Fatalf("hint leaked into task file: %q", task)
		}
		if got := fixtureRevision(t, repo, mainRef); got != base {
			t.Fatal("interactive launch merged")
		}
	}
}

func TestExistingTaskSessionAndDeletedTranscript(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	wf.env = testutil.EnvWithOverrides(wf.env, "PI_CODING_AGENT_DIR=~/custom-agent")
	run(t, root, "create", "Keep the old transcript", "--body", "requirements")
	base, err := repo.ResolveCommit(mainRef)
	if err != nil {
		t.Fatal(err)
	}
	source, err := createCheckout(repo, "example-1-", base, "")
	if err != nil {
		t.Fatal(err)
	}
	worktree := source.Paths.WorkDir
	revision := commitImplementation(t, worktree, "implementation", "keep\n")
	directory := filepath.Join(root, ".git", "tasks")
	oldDir := filepath.Join(directory, "sessions")
	if err := os.MkdirAll(oldDir, 0700); err != nil {
		t.Fatal(err)
	}
	id := "35efceb4-a9ae-4ebb-ac22-711c23b7aa01"
	oldPath := filepath.Join(oldDir, id+".jsonl")
	validHeader := fmt.Sprintf("{\"type\":\"session\",\"version\":3,\"id\":%q,\"cwd\":%q,\"timestamp\":\"2026-11-17T10:00:00Z\"}\n", id, worktree)
	testutil.WriteFile(t, oldPath, []byte(validHeader+`{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Original transcript."}]}}`+"\n"))
	// A different transcript for this checkout must never replace the saved path.
	decoy := "9667cee4-f531-425e-a1e2-ce643020500e"
	testutil.WriteFile(t, filepath.Join(oldDir, decoy+".jsonl"), []byte(strings.Replace(validHeader, id, decoy, 1)))
	if err := writeTaskSession(directory, 1, taskSession{Worktree: worktree, Branch: source.Head.Branch, SessionID: &id, SessionFile: oldPath}); err != nil {
		t.Fatal(err)
	}

	slave, _ := testutil.CapturePTY(t, 0)
	interactive := func(f piFixture) error {
		return Run(context.Background(), root, []string{"pi", "1"}, IO{In: slave, Out: slave, Runner: f, Env: wf.env})
	}
	assertTail(t, root, "Original transcript.")
	if err := interactive(func(_ context.Context, child process.Command) process.Result {
		if child.Directory != root || piWorktree(t, child) != worktree || child.Args[2] != oldPath {
			t.Fatalf("did not resume the exact saved session: %+v", child)
		}
		return process.Result{}
	}); err != nil {
		t.Fatal(err)
	}
	for _, invalid := range []struct{ header, message string }{
		{strings.Replace(validHeader, id, "different-id", 1), "does not match the active Pi session ID"},
		{strings.Replace(validHeader, fmt.Sprintf("%q", worktree), fmt.Sprintf("%q", root), 1), "belongs to another worktree"},
	} {
		testutil.WriteFile(t, oldPath, []byte(invalid.header))
		unexpectedLaunch := piFixture(func(_ context.Context, child process.Command) process.Result {
			t.Fatalf("launched Pi with an invalid transcript: %+v", child)
			return process.Result{}
		})
		_, runErr := wf.invokePi(context.Background(), root, unexpectedLaunch, "run", "1")
		piErr := interactive(unexpectedLaunch)
		for _, err := range []error{runErr, piErr} {
			if err == nil || !strings.Contains(err.Error(), invalid.message) {
				t.Fatalf("expected %q, got %v", invalid.message, err)
			}
		}
	}
	if err := os.Remove(oldPath); err != nil {
		t.Fatal(err)
	}
	var newPath string
	before := run(t, root, "show", "1", "--raw")
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		newPath = child.Args[2]
		if piWorktree(t, child) != worktree || child.Directory != root {
			t.Fatalf("did not keep the checkout: %+v", child)
		}
		wantDir := filepath.Join(wf.home, "custom-agent", "sessions", "dev.wincent.tasks")
		if filepath.Dir(newPath) != wantDir || newPath == oldPath {
			t.Fatalf("expected new transcript under %s, got %s", wantDir, newPath)
		}
		if got := fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD"); got != revision {
			t.Fatalf("lost implementation commit: %s, want %s", got, revision)
		}
		return process.Result{}
	}, "run", "1", "--no-merge")
	if err != nil {
		t.Fatalf("%v\n%s", err, out)
	}
	record, err := readTaskSession(directory, 1)
	if err != nil || record == nil || record.SessionFile != newPath || record.SessionID == nil || *record.SessionID == id {
		t.Fatalf("did not save the replacement session: %+v, %v", record, err)
	}
	if after := run(t, root, "show", "1", "--raw"); after != before {
		t.Fatalf("replacement changed task metadata:\nbefore: %s\nafter: %s", before, after)
	}
}

func TestMergeConflictRetainsTaskAndRetryUsesCurrentTip(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	commitImplementation(t, root, "conflict", "base\n")
	run(t, root, "create", "Conflict", "--body", "requirements")
	var checkoutPath string
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		checkoutPath = piWorktree(t, child)
		commitImplementation(t, checkoutPath, "conflict", "task\n")
		commitImplementation(t, root, "conflict", "main\n")
		return process.Result{}
	}, "run", "1")
	wantConflict := fmt.Sprintf("EXAMPLE-1 needs attention: merge conflict; main is unchanged. In %s, merge main, resolve and commit, then retry with `tasks merge 1`.\n", checkoutPath)
	if err == nil || ExitCode(err) != 1 || !strings.HasSuffix(out, wantConflict) ||
		!strings.Contains(err.Error(), "merge conflict; main is unchanged") ||
		!strings.Contains(err.Error(), "then retry with `tasks merge 1`.") {
		t.Fatalf("%v\n%s", err, out)
	}
	var written bytes.Buffer
	WriteError(&written, err)
	if written.Len() != 0 {
		t.Fatalf("merge conflict should already be reported, WriteError wrote %q", written.String())
	}
	assertTaskStatus(t, root, 1, "blocked")
	path := filepath.Join(root, strings.TrimSpace(run(t, root, "worktree", "1")))
	if got := string(testutil.ReadFile(t, filepath.Join(root, "conflict"))); got != "main\n" {
		t.Fatal(got)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(path, "conflict"))); got != "task\n" {
		t.Fatal(got)
	}
	if out, err := testutil.TryGit(path, nil, "merge", "--no-edit", "main"); err == nil {
		t.Fatalf("expected a conflict on the task branch, got:\n%s", out)
	}
	// Complete the Git CLI merge, preserving its second parent and clearing its state.
	testutil.WriteFile(t, filepath.Join(path, "conflict"), []byte("resolved\n"))
	testutil.RunGit(t, path, "add", "--", "conflict")
	testutil.RunGit(t, path, "commit", "-m", "resolve conflict")
	run(t, root, "merge", "1")
	assertTaskStatus(t, root, 1, "merged")
	if got := string(testutil.ReadFile(t, filepath.Join(root, "conflict"))); got != "resolved\n" {
		t.Fatal(got)
	}
}

func TestMergeRetryFinishesAnInterruptedCheckoutUpdate(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	base, err := repo.ResolveCommit(mainRef)
	if err != nil {
		t.Fatal(err)
	}
	run(t, root, "create", "Recover merge", "--body", "requirements")
	var tip git.ID
	_, err = wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		tip = commitImplementation(t, piWorktree(t, child), "result", "task content\n")
		return process.Result{}
	}, "run", "1", "--no-merge")
	if err != nil {
		t.Fatal(err)
	}

	// Simulate termination between updating the checkout and publishing main.
	if err := repo.Checkout(base, tip); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(root, "result"), []byte("unrelated staged edit\n"))
	gittest.StageFiles(t, repo, "result")
	fails(t, root, "unrelated staged changes", "merge", "1")
	if got := string(testutil.ReadFile(t, filepath.Join(root, "result"))); got != "unrelated staged edit\n" {
		t.Fatal(got)
	}
	if actual, _ := repo.ResolveCommit(mainRef); actual != base {
		t.Fatal(actual)
	}

	testutil.WriteFile(t, filepath.Join(root, "result"), []byte("task content\n"))
	gittest.StageFiles(t, repo, "result")
	run(t, root, "merge", "1")
	run(t, root, "merge", "1")
	if actual, _ := repo.ResolveCommit(mainRef); actual != tip {
		t.Fatal(actual)
	}
	assertTaskStatus(t, root, 1, "merged")
}

func TestMergePreservesMainEditsAndDoesNotBypassSigning(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	base := fixtureRevision(t, repo, mainRef)
	run(t, root, "create", "Merge safely", "--body", "requirements")
	_, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		commitImplementation(t, piWorktree(t, child), "delivered", "new file\n")
		return process.Result{}
	}, "run", "1", "--no-merge")
	if err != nil {
		t.Fatal(err)
	}

	collision := filepath.Join(root, "delivered")
	testutil.WriteFile(t, collision, []byte("user edit\n"))
	fails(t, root, "worktree is dirty", "merge", "1")
	if got := string(testutil.ReadFile(t, collision)); got != "user edit\n" {
		t.Fatal(got)
	}
	if got := fixtureRevision(t, repo, mainRef); got != base {
		t.Fatal(got)
	}
	if err := os.Remove(collision); err != nil {
		t.Fatal(err)
	}

	// Force a merge commit even on a fast-forward so signing must run.
	signer := filepath.Join(t.TempDir(), "signer")
	if err := os.WriteFile(signer, []byte("#!/bin/sh\necho 'fixture signer refused' >&2\nexit 1\n"), 0700); err != nil {
		t.Fatal(err)
	}
	for key, value := range map[string]string{"merge.ff": "false", "commit.gpgsign": "true", "gpg.format": "openpgp", "gpg.openpgp.program": signer} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	_, diagnostic, err := invoke(root, "", "merge", "1")
	if err == nil || !strings.Contains(diagnostic+err.Error(), "fixture signer refused") {
		t.Fatalf("%s %v", diagnostic, err)
	}
	if got := fixtureRevision(t, repo, mainRef); got != base {
		t.Fatal("unsigned merge published", got)
	}
	assertTaskStatus(t, root, 1, "blocked")
}

func TestRunWithoutChangesClosesWithExplanation(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	run(t, root, "create", "No changes", "--body", "requirements")
	base := fixtureRevision(t, repo, mainRef)
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
		fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"The feature already works."}]}}`)
		return process.Result{}
	}, "run", "1")
	if err != nil || !strings.Contains(out, "EXAMPLE-1 (No changes) closed without changes.\n") {
		t.Fatalf("%v\n%s", err, out)
	}
	if got := run(t, root, "show", "1"); !strings.Contains(got, "The feature already works.") {
		t.Fatal(got)
	}
	assertTaskStatus(t, root, 1, "closed")
	if got := fixtureRevision(t, repo, mainRef); got != base {
		t.Fatal("no-change run touched main")
	}
}

func TestRunWithoutChangesFencesConflictMarkersInSummary(t *testing.T) {
	t.Parallel()
	const (
		unfencedSummary = "No changes needed; verified handling of:\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming"
		backtickSummary = "Checked snippet:\n\x60\x60\x60diff\n-old\n+new\n\x60\x60\x60\nAnd raw conflict:\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming"
		fencedSummary   = "Already fenced:\n\x60\x60\x60diff\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> incoming\n\x60\x60\x60"
	)

	for _, tc := range []struct {
		name      string
		summary   string
		wantFence string
	}{
		{
			name:      "unfenced-conflict-markers",
			summary:   unfencedSummary,
			wantFence: "\x60\x60\x60text\n" + unfencedSummary + "\n\x60\x60\x60",
		},
		{
			name:      "unfenced-with-embedded-triple-backticks",
			summary:   backtickSummary,
			wantFence: "\x60\x60\x60\x60text\n" + backtickSummary + "\n\x60\x60\x60\x60",
		},
		{
			name:      "already-fenced-not-double-fenced",
			summary:   fencedSummary,
			wantFence: fencedSummary,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			wf := taskWorkflowFixture(t)
			repo, root := wf.repo, wf.root
			run(t, root, "create", "Summary "+tc.name, "--body", "requirements")
			base := fixtureRevision(t, repo, mainRef)

			event, err := json.Marshal(map[string]any{
				"type": "message_end",
				"message": map[string]any{
					"role": "assistant",
					"content": []map[string]string{
						{"type": "text", "text": tc.summary},
					},
				},
			})
			if err != nil {
				t.Fatal(err)
			}
			out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
				fmt.Fprintln(child.Out, string(event))
				return process.Result{}
			}, "run", "1")
			if err != nil || !strings.Contains(out, "EXAMPLE-1 (Summary "+tc.name+") closed without changes.\n") {
				t.Fatalf("%v\n%s", err, out)
			}
			assertTaskStatus(t, root, 1, "closed")
			raw := run(t, root, "show", "1", "--raw")
			if !strings.Contains(raw, tc.wantFence) {
				t.Fatalf("raw task missing expected closing note:\nwant substring:\n%s\ngot:\n%s", tc.wantFence, raw)
			}
			if tc.name == "already-fenced-not-double-fenced" && strings.Contains(raw, "\x60\x60\x60text") {
				t.Fatalf("already-fenced summary was unexpectedly re-fenced:\n%s", raw)
			}
			if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 1 task(s): OK") {
				t.Fatalf("check failed after closing run: %q", checked)
			}
			if listed := run(t, root, "list", "all"); !strings.Contains(listed, "EXAMPLE-1\tclosed\t") {
				t.Fatalf("list failed after closing run: %q", listed)
			}
			run(t, root, "status")
			run(t, root, "cleanup")
			if got := fixtureRevision(t, repo, mainRef); got != base {
				t.Fatal("no-change run touched main")
			}
		})
	}

	t.Run("cross-boundary-conflict-fails-cleanly-without-corrupting-store", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		root := wf.root
		run(t, root, "create", "Partial ticket", "--body", "<<<<<<< HEAD\nours\n=======")

		out, err := wf.invokePi(context.Background(), root, func(_ context.Context, child process.Command) process.Result {
			fmt.Fprintln(child.Out, `{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":">>>>>>> incoming"}]}}`)
			return process.Result{}
		}, "run", "1")
		if err == nil || !strings.Contains(err.Error(), "unresolved merge conflict") {
			t.Fatalf("cross-boundary closing summary = (%q, %v); want unresolved merge conflict error", out, err)
		}
		assertTaskStatus(t, root, 1, "active")
		if checked := run(t, root, "check"); !strings.Contains(checked, "Checked 1 task(s): OK") {
			t.Fatalf("check failed after rejected cross-boundary closing note: %q", checked)
		}
		run(t, root, "cleanup")
	})
}

func TestCreateNumbersSharedAcrossWorktrees(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "init")
	head, _ := repo.Head()
	second, err := createCheckout(repo, "numbers-", head.ID, "")
	if err != nil {
		t.Fatal(err)
	}
	paths, _ := repo.Paths()
	testutil.WriteFile(t, filepath.Join(stateDirectory(paths), "ledger.json"), []byte(`{"high_water":41}`))
	results := make(chan error, 8)
	for i := range 8 {
		dir := root
		if i%2 == 0 {
			dir = second.Paths.WorkDir
		}
		go func() {
			_, _, err := invoke(dir, "stdin description", "create", fmt.Sprintf("Work %d", i), "--body-file", "-")
			results <- err
		}()
	}
	for range 8 {
		if err := <-results; err != nil {
			t.Fatal(err)
		}
	}
	for n := 42; n <= 49; n++ {
		if output := run(t, root, "show", fmt.Sprint(n)); !strings.Contains(output, "stdin description") {
			t.Fatal(output)
		}
	}
}

func TestMergeFFEmptyAndValuelessSettings(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name        string
		configLine  string
		diverge     bool
		wantMerge   bool
		wantErrText string
	}{
		{name: "empty-disables-ff", configLine: "[merge]\n\tff =\n", wantMerge: true},
		{name: "valueless-enables-ff", configLine: "[merge]\n\tff\n", wantMerge: false},
		{name: "only-fast-forwards", configLine: "[merge]\n\tff = only\n", wantMerge: false},
		{name: "only-rejects-diverged", configLine: "[merge]\n\tff = only\n", diverge: true, wantErrText: "merge.ff=only"},
		{name: "ONLY-fast-forwards", configLine: "[merge]\n\tff = ONLY\n", wantMerge: false},
		{name: "Only-rejects-diverged", configLine: "[merge]\n\tff = Only\n", diverge: true, wantErrText: "merge.ff=only"},
		{name: "invalid-bool-errors", configLine: "[merge]\n\tff = bogus\n", wantErrText: "merge.ff:"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			base := fixtureRevision(t, repo, mainRef)
			run(t, root, "create", "Merge ff "+tc.name, "--body", "requirements")
			worktree := filepath.Join(filepath.Dir(root), "task")
			fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
			impl := commitImplementation(t, worktree, "delivered.txt", "task\n")
			if tc.diverge {
				base = commitImplementation(t, root, "other.txt", "main\n")
			}
			configPath := filepath.Join(fixturePaths(t, repo).CommonDir, "config")
			existing := string(testutil.ReadFile(t, configPath))
			testutil.WriteFile(t, configPath, []byte(existing+"\n"+tc.configLine))

			if tc.wantErrText != "" {
				fails(t, root, tc.wantErrText, "merge", "1")
				if got := fixtureRevision(t, repo, mainRef); got != base {
					t.Fatalf("main moved to %s on failed merge", got)
				}
				return
			}
			run(t, root, "merge", "1")
			assertTaskStatus(t, root, 1, "merged")
			head := fixtureRevision(t, repo, mainRef)
			parents := fixtureParents(t, repo, "HEAD")
			if tc.wantMerge {
				if head == impl {
					t.Fatalf("expected merge commit, got fast-forward to %s", head)
				}
				if want := []git.ID{base, impl}; !slices.Equal(parents, want) {
					t.Fatalf("parents = %v, want %v", parents, want)
				}
			} else {
				if head != impl {
					t.Fatalf("expected fast-forward to %s, got %s (parents %v)", impl, head, parents)
				}
			}
		})
	}
}

func TestMergeFailureDoesNotMutateUnrelatedSavedSession(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name           string
		removeWorktree bool
		savedBranch    string
	}{
		{
			name:           "branch-only-different-branch",
			removeWorktree: true,
			savedBranch:    "refs/heads/task/example-1-old",
		},
		{
			name:           "branch-only-same-branch",
			removeWorktree: true,
			savedBranch:    "refs/heads/task/example-1-retained",
		},
		{
			name:           "active-checkout-different-branch",
			removeWorktree: false,
			savedBranch:    "refs/heads/task/example-1-old",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			run(t, root, "create", "Merge failure session isolation", "--body", "requirements")
			worktree := filepath.Join(filepath.Dir(root), "task-worktree")
			const branch = "task/example-1-retained"
			fixtureAddBranchWorktree(t, repo, branch, worktree, "main")
			resolvedWorktree, err := resolvePath(worktree)
			if err != nil {
				t.Fatal(err)
			}
			commitImplementation(t, worktree, "delivered.txt", "task\n")
			if tc.removeWorktree {
				fixtureRemoveWorktree(t, repo, worktree)
			}
			base := commitImplementation(t, root, "other.txt", "main\n")
			setFixtureConfig(t, repo, "merge.ff", "only")

			directory := filepath.Join(fixturePaths(t, repo).CommonDir, "tasks")
			if err := os.MkdirAll(directory, 0700); err != nil {
				t.Fatal(err)
			}
			savedWorktree := resolvedWorktree
			if tc.removeWorktree {
				savedWorktree = filepath.Join(filepath.Dir(root), "deleted-checkout")
			}
			id := "35efceb4-a9ae-4ebb-ac22-711c23b7aa01"
			staleSession := filepath.Join(directory, "sessions", id+".jsonl")
			stale := taskSession{
				Worktree:    savedWorktree,
				Branch:      tc.savedBranch,
				SessionID:   &id,
				SessionFile: staleSession,
				Reason:      "previous failure",
			}
			if err := writeTaskSession(directory, 1, stale); err != nil {
				t.Fatal(err)
			}
			claimPath := taskSessionPath(directory, 1)
			checkoutPath := checkoutSessionPath(directory, stale.Worktree, stale.Branch)
			beforeClaim := testutil.ReadFile(t, claimPath)
			beforeCheckout := testutil.ReadFile(t, checkoutPath)

			out, diagnostic, err := invoke(root, "", "merge", "1")
			if err == nil || !strings.Contains(err.Error(), "merge.ff=only") {
				t.Fatalf("merge = (%q, %q, %v), want merge.ff=only error", out, diagnostic, err)
			}
			assertTaskStatus(t, root, 1, "blocked")
			if got := fixtureRevision(t, repo, mainRef); got != base {
				t.Fatalf("main moved to %s on failed merge", got)
			}

			combined := out + diagnostic + err.Error()
			if strings.Contains(combined, staleSession) {
				t.Fatalf("merge failure output leaked unrelated session path %q:\n%s", staleSession, combined)
			}
			if afterCheckout := testutil.ReadFile(t, checkoutPath); !bytes.Equal(afterCheckout, beforeCheckout) {
				t.Fatalf("unrelated checkout session mutated:\nbefore: %s\nafter:  %s", beforeCheckout, afterCheckout)
			}

			if tc.removeWorktree {
				if strings.Contains(combined, savedWorktree) || strings.Contains(combined, "Checkout:") {
					t.Fatalf("branch-only merge failure printed stale checkout %q:\n%s", savedWorktree, combined)
				}
				if afterClaim := testutil.ReadFile(t, claimPath); !bytes.Equal(afterClaim, beforeClaim) {
					t.Fatalf("branch-only merge failure mutated claim file:\nbefore: %s\nafter:  %s", beforeClaim, afterClaim)
				}
				return
			}

			record, err := readTaskSession(directory, 1)
			if err != nil || record == nil {
				t.Fatalf("readTaskSession = (%+v, %v)", record, err)
			}
			if record.Worktree != resolvedWorktree || record.Branch != "refs/heads/"+branch || record.SessionFile != "" || record.SessionID != nil || !strings.Contains(record.Reason, "merge.ff=only") {
				t.Fatalf("unexpected updated claim record: %+v", record)
			}
		})
	}
}

func TestRemovedCommandsAndFlagsAreNotAliases(t *testing.T) {
	t.Parallel()
	for _, args := range [][]string{{"queue"}, {"admission"}, {"start", "1"}, {"stop", "1"}, {"complete", "1"}, {"block", "1"}, {"unblock", "1"}, {"reopen", "1"}, {"handoff", "1"}, {"integrate", "1"}, {"submit", "1"}, {"mark-merged", "1"}, {"reservations"}, {"reserve-ticket-number"}, {"release-ticket-number", "1"}, {"validation-plan"}, {"run", "1", "--reuse"}, {"run", "1", "--queue-bound"}, {"pi", "1", "--in-place"}, {"pi", "1", "--resume"}, {"tail", "1", "--no-follow"}, {"tail", "1", "--all"}, {"tail", "1", "--full"}, {"merge", "1", "--no-test"}, {"create", "Title", "--number", "1"}, {"close", "1", "--commit", "HEAD"}} {
		if _, err := parse(args); err == nil {
			t.Fatalf("accepted removed invocation: %v", args)
		}
	}
}

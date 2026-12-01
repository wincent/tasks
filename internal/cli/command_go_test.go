package cli

import (
	"context"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/store"
)

func TestGoCreatesAndRunsNewTask(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	run(t, root, "create", "Existing task", "--body", "Leave this alone.")
	before := run(t, root, "show", "1", "--raw")
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	var launches int
	var prompt string
	out, err := wf.invokePi(ctx, root, func(_ context.Context, child process.Command) process.Result {
		launches++
		prompt = child.Args[len(child.Args)-1]
		const want = "# EXAMPLE-2: Quick win\n\nStatus: active\n\n## Description\n\nNone provided.\n"
		if got := run(t, root, "show", "2", "--raw"); got != want {
			t.Fatalf("task at launch: got %q, want %q", got, want)
		}
		commitImplementation(t, piWorktree(t, child), "quick.txt", "done\n")
		return process.Result{}
	}, "go", "  Quick win  ")
	if err != nil || launches != 1 ||
		!strings.Contains(out, "Merging EXAMPLE-2 (Quick win) into local main...\n") ||
		!strings.Contains(out, "EXAMPLE-2 (Quick win) merged into local main.\n") {
		t.Fatalf("go ran Pi %d times: %v\n%s", launches, err, out)
	}
	path, _, _ := strings.Cut(out, "\n")
	wantPrompt := fmt.Sprintf("Read EXAMPLE-2 at %q. Work only in this checkout on the current task branch, and do not edit the task file directly. Implement the task, run proportionate checks, commit your changes, and summarize what changed and which checks ran. If no changes are needed, explain why. If you cannot finish, start your final response with 'Needs attention:' and explain what remains. Do not merge; `tasks` handles task status and merging.", path)
	if filepath.Base(path) != "EXAMPLE-2 Quick win.md" || prompt != wantPrompt {
		t.Fatalf("creation output %q and Pi prompt %q, want %q", path, prompt, wantPrompt)
	}
	if got := run(t, root, "show", "1", "--raw"); got != before {
		t.Fatalf("existing task changed: %q", got)
	}
	if got := run(t, root, "show", "2", "--raw"); !strings.Contains(got, "\nStatus: merged\n") {
		t.Fatalf("new task not marked merged: %q", got)
	}
	if got := fixtureBlobText(t, wf.repo, "main", "quick.txt"); got != "done\n" {
		t.Fatalf("implementation not merged: %q", got)
	}
}

func TestGoWithPromptAppendsInstructionsForRunOnly(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	const hint = "Minor clarification here.\n- Keep the title short."
	var goPrompt string
	out, err := wf.invokePi(ctx, root, func(_ context.Context, child process.Command) process.Result {
		if len(child.Args) != 7 || child.Args[5] != "--" {
			t.Fatalf("expected a single prompt argument after --: %v", child.Args)
		}
		goPrompt = child.Args[6]
		piWorktree(t, child)
		const wantTask = "# EXAMPLE-1: Task title here\n\nStatus: active\n\n## Description\n\nNone provided.\n"
		if got := run(t, root, "show", "1", "--raw"); got != wantTask {
			t.Fatalf("task at launch: got %q, want %q", got, wantTask)
		}
		return process.Result{Code: 17}
	}, "go", "Task title here", "--prompt", hint)
	if err == nil || ExitCode(err) != 17 {
		t.Fatalf("expected Pi failure: %v\n%s", err, out)
	}
	path, _, _ := strings.Cut(out, "\n")
	standard := fmt.Sprintf("Read EXAMPLE-1 at %q. Work only in this checkout on the current task branch, and do not edit the task file directly. Implement the task, run proportionate checks, commit your changes, and summarize what changed and which checks ran. If no changes are needed, explain why. If you cannot finish, start your final response with 'Needs attention:' and explain what remains. Do not merge; `tasks` handles task status and merging.", path)
	wantPrompt := standard + "\n\nAdditional instructions for this run:\n" + hint
	if filepath.Base(path) != "EXAMPLE-1 Task title here.md" || goPrompt != wantPrompt {
		t.Fatalf("creation output %q and Pi prompt %q, want %q", path, goPrompt, wantPrompt)
	}
	if task := run(t, root, "show", "1", "--raw"); strings.Contains(task, hint) {
		t.Fatalf("prompt hint leaked into task file: %q", task)
	}

	// Retrying the created task without --prompt sends only the standard prompt.
	var retryPrompt string
	out, err = wf.invokePi(ctx, root, func(_ context.Context, child process.Command) process.Result {
		retryPrompt = child.Args[len(child.Args)-1]
		commitImplementation(t, piWorktree(t, child), "clarified.txt", "done\n")
		return process.Result{}
	}, "run", "1")
	if err != nil {
		t.Fatalf("retry run failed: %v\n%s", err, out)
	}
	if retryPrompt != standard {
		t.Fatalf("retry prompt = %q, want %q", retryPrompt, standard)
	}

	// --prompt=TEXT accepts option-shaped text alongside other go options.
	var equalPrompt string
	out, err = wf.invokePi(ctx, root, func(_ context.Context, child process.Command) process.Result {
		equalPrompt = child.Args[len(child.Args)-1]
		commitImplementation(t, piWorktree(t, child), "opt.txt", "ok\n")
		return process.Result{}
	}, "go", "Option-shaped prompt", "--prompt=--topic", "--topic", "feature/prompt")
	if err != nil {
		t.Fatalf("go with --prompt=--topic failed: %v\n%s", err, out)
	}
	if !strings.HasSuffix(equalPrompt, "\n\nAdditional instructions for this run:\n--topic") {
		t.Fatalf("prompt = %q, want --topic hint suffix", equalPrompt)
	}
	if got := fixtureBlobText(t, wf.repo, "feature/prompt", "opt.txt"); got != "ok\n" {
		t.Fatalf("implementation not merged into topic: %q", got)
	}
}

func TestGoKeepsTaskWhenRunFails(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	root := wf.root
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	out, err := wf.invokePi(ctx, root, func(context.Context, process.Command) process.Result {
		return process.Result{Code: 17}
	}, "go", "Fix later")
	if err == nil || ExitCode(err) != 17 || !strings.Contains(err.Error(), "Continue with `tasks run 1`") {
		t.Fatalf("expected Pi failure and retry instructions: %v\n%s", err, out)
	}
	assertTaskStatus(t, root, 1, "blocked")
}

func TestGoRejectsTaskReferencesWithoutCreatingTask(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	before := fixtureRevision(t, repo, store.Branch)
	for _, tc := range []struct {
		title, number string
	}{
		{"13", "13"},
		{"TASK-13", "13"},
		{"  example2-13  ", "13"},
		{"013", "13"},
		{"0", "NUMBER"},
		{"TASK-99999999999999999999", "NUMBER"},
	} {
		out, err := wf.invokePi(context.Background(), root, func(context.Context, process.Command) process.Result {
			t.Fatalf("go %q launched Pi", tc.title)
			return process.Result{}
		}, "go", tc.title)
		ending := " instead"
		if tc.number == "NUMBER" {
			ending = " with a valid positive task number"
		}
		want := "`tasks go` expects a title, not a task reference; use `tasks run " + tc.number + "`" + ending
		if out != "" || err == nil || ExitCode(err) != 2 || err.Error() != want {
			t.Errorf("go %q output %q and error %v; want usage error %q", tc.title, out, err, want)
		}
	}
	if after := fixtureRevision(t, repo, store.Branch); after != before {
		t.Fatal("rejected task references changed task history")
	}
}

func TestGoRejectsInvalidArgumentsWithoutCreatingTask(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	before := fixtureRevision(t, repo, store.Branch)
	fails(t, root, "`tasks go` expects 1 positional argument(s)", "go")
	fails(t, root, "`tasks go` expects 1 positional argument(s)", "go", "Two", "arguments")
	fails(t, root, "unrecognized argument: --body", "go", "Title", "--body", "text")
	fails(t, root, "--prompt requires a value", "go", "Title", "--prompt")
	fails(t, root, "--prompt requires a value", "go", "Title", "--prompt", "--topic")
	fails(t, root, "--prompt may only be supplied once", "go", "Title", "--prompt", "one", "--prompt", "two")
	fails(t, root, "title must be nonempty", "go", " ")
	fails(t, root, "without backslashes or U+2215", "go", `bad\title`)
	fails(t, root, "without backslashes or U+2215", "go", "bad\u2215title")
	fails(t, root, "task text must not be empty", "create", "Title", "--body", "")
	if after := fixtureRevision(t, repo, store.Branch); after != before {
		t.Fatal("invalid arguments changed task history")
	}
}

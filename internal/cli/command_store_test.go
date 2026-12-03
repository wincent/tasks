package cli

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestBodyFlagsRejectInvalidUTF8(t *testing.T) {
	t.Parallel()
	invalid := string([]byte{'b', 'a', 'd', ' ', 0xff, 0xfe, '\n'})

	t.Run("create-before-bootstrap-or-allocation", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		before := fixtureRevision(t, repo, store.Branch)
		badFile := filepath.Join(t.TempDir(), "invalid.md")
		testutil.WriteFile(t, badFile, []byte(invalid))

		for _, tc := range []struct {
			name  string
			input string
			args  []string
		}{
			{"body-flag", "", []string{"create", "Invalid UTF-8", "--body", invalid}},
			{"body-file", "", []string{"create", "Invalid UTF-8", "--body-file", badFile}},
			{"body-stdin", invalid, []string{"create", "Invalid UTF-8", "--body-file", "-"}},
		} {
			t.Run(tc.name, func(t *testing.T) {
				_, _, err := invoke(root, tc.input, tc.args...)
				if err == nil || !strings.Contains(err.Error(), "task text must be UTF-8") {
					t.Fatalf("%v: got err = %v; want UTF-8 error", tc.args, err)
				}
			})
		}

		if after := fixtureRevision(t, repo, store.Branch); after != before {
			t.Fatal("invalid UTF-8 create changed task history")
		}
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		if _, err := os.Stat(filepath.Join(paths.CommonDir, "tasks", "ledger.json")); !os.IsNotExist(err) {
			t.Fatalf("invalid UTF-8 create allocated ledger: %v", err)
		}
		if got := run(t, root, "check"); !strings.Contains(got, "Checked 0 task(s): OK") {
			t.Fatalf("check after rejected creates = %q", got)
		}
	})

	t.Run("comment-and-close", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Valid task", "--body", "Initial description")
		before := fixtureRevision(t, repo, store.Branch)
		beforeContent := run(t, root, "show", "1", "--raw")
		badFile := filepath.Join(t.TempDir(), "invalid.md")
		testutil.WriteFile(t, badFile, []byte(invalid))

		for _, cmd := range []string{"comment", "close"} {
			for _, tc := range []struct {
				name  string
				input string
				args  []string
			}{
				{"body-flag", "", []string{cmd, "1", "--body", invalid}},
				{"body-file", "", []string{cmd, "1", "--body-file", badFile}},
				{"body-stdin", invalid, []string{cmd, "1", "--body-file", "-"}},
			} {
				t.Run(cmd+"/"+tc.name, func(t *testing.T) {
					_, _, err := invoke(root, tc.input, tc.args...)
					if err == nil || !strings.Contains(err.Error(), "task text must be UTF-8") {
						t.Fatalf("%v: got err = %v; want UTF-8 error", tc.args, err)
					}
				})
			}
		}

		if after := fixtureRevision(t, repo, store.Branch); after != before {
			t.Fatal("invalid UTF-8 comment/close changed task history")
		}
		if got := run(t, root, "show", "1", "--raw"); got != beforeContent {
			t.Fatalf("task content changed: %q", got)
		}
		if got := run(t, root, "check"); !strings.Contains(got, "Checked 1 task(s): OK") {
			t.Fatalf("check after rejected mutations = %q", got)
		}
		if got := run(t, root, "list", "all"); !strings.Contains(got, "EXAMPLE-1") {
			t.Fatalf("list after rejected mutations = %q", got)
		}
	})
}

func TestCRLFTaskFilesCLIWorkflows(t *testing.T) {
	t.Parallel()

	t.Run("literal-crlf-check-list-comment-close-run-merge", func(t *testing.T) {
		t.Parallel()
		wf := taskWorkflowFixture(t)
		repo, root := wf.repo, wf.root
		who := git.Signature{Name: "Task Test", Email: "task@example.invalid", When: time.Unix(1700000100, 0)}
		base, err := repo.ResolveCommit(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		task1 := "# EXAMPLE-1: Close CRLF\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nBody\r\n"
		task2 := "# EXAMPLE-2: Run CRLF\r\n\r\nStatus: open\r\nTopic: delivery\r\n\r\n## Description\r\n\r\nImplement on topic.\r\n"
		blob1, err := repo.WriteBlob([]byte(task1))
		if err != nil {
			t.Fatal(err)
		}
		blob2, err := repo.WriteBlob([]byte(task2))
		if err != nil {
			t.Fatal(err)
		}
		tree, err := repo.EditTree(base, []git.TreeEdit{
			{Path: "EXAMPLE-1 Close CRLF.md", ID: blob1, Mode: 0100644},
			{Path: "EXAMPLE-2 Run CRLF.md", ID: blob2, Mode: 0100644},
		})
		if err != nil {
			t.Fatal(err)
		}
		tip, err := repo.WriteCommit(tree, []git.ID{base}, who, who, "seed crlf tasks\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, store.Branch, tip, base)

		if got := run(t, root, "check"); !strings.Contains(got, "Checked 2 task(s): OK") {
			t.Fatalf("check = %q", got)
		}
		if got := run(t, root, "list", "open"); !strings.Contains(got, "EXAMPLE-1") || !strings.Contains(got, "EXAMPLE-2") {
			t.Fatalf("list open = %q", got)
		}

		run(t, root, "comment", "1", "--body", "Comment on CRLF task")
		run(t, root, "close", "1", "--body", "Closing CRLF task")
		closedContent := run(t, root, "show", "1", "--raw")
		if !strings.Contains(closedContent, "Status: closed\r\n") {
			t.Fatalf("close did not preserve CRLF status line: %q", closedContent)
		}
		if got := run(t, root, "list", "closed"); !strings.Contains(got, "EXAMPLE-1") {
			t.Fatalf("list closed = %q", got)
		}

		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		out, err := wf.invokePi(ctx, root, func(_ context.Context, child process.Command) process.Result {
			running := run(t, root, "show", "2", "--raw")
			if !strings.Contains(running, "Status: active\r\n") {
				t.Fatalf("run did not preserve CRLF active status: %q", running)
			}
			commitImplementation(t, piWorktree(t, child), "crlf.txt", "done\n")
			return process.Result{}
		}, "run", "2")
		if err != nil || !strings.Contains(out, "EXAMPLE-2 (Run CRLF) merged into local delivery.\n") {
			t.Fatalf("run 2 failed: %v\n%s", err, out)
		}
		mergedContent := run(t, root, "show", "2", "--raw")
		if !strings.Contains(mergedContent, "Status: merged\r\n") {
			t.Fatalf("merge did not preserve CRLF merged status: %q", mergedContent)
		}
		if got := fixtureBlobText(t, wf.repo, "delivery", "crlf.txt"); got != "done\n" {
			t.Fatalf("delivery branch content = %q; want %q", got, "done\n")
		}
		if got := run(t, root, "check"); !strings.Contains(got, "Checked 2 task(s): OK") {
			t.Fatalf("final check = %q", got)
		}
	})

	t.Run("gitattributes-eol-crlf", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		who := git.Signature{Name: "Task Test", Email: "task@example.invalid", When: time.Unix(1700000100, 0)}
		base, err := repo.ResolveCommit(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		attrBlob, err := repo.WriteBlob([]byte("EXAMPLE-* text eol=crlf\n"))
		if err != nil {
			t.Fatal(err)
		}
		taskBlob, err := repo.WriteBlob([]byte("# EXAMPLE-1: Smudged CRLF\n\nStatus: open\nTopic: release\n\n## Description\n\nBody\n"))
		if err != nil {
			t.Fatal(err)
		}
		tree, err := repo.EditTree(base, []git.TreeEdit{
			{Path: ".gitattributes", ID: attrBlob, Mode: 0100644},
			{Path: "EXAMPLE-1 Smudged CRLF.md", ID: taskBlob, Mode: 0100644},
		})
		if err != nil {
			t.Fatal(err)
		}
		tip, err := repo.WriteCommit(tree, []git.ID{base}, who, who, "seed crlf attributes\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, store.Branch, tip, base)

		if got := run(t, root, "check"); !strings.Contains(got, "Checked 1 task(s): OK") {
			t.Fatalf("check (prospective) = %q", got)
		}
		if got := run(t, root, "list", "open"); !strings.Contains(got, "EXAMPLE-1") {
			t.Fatalf("list open (prospective) = %q", got)
		}
		run(t, root, "comment", "1", "--body", "Smudged comment")
		run(t, root, "close", "1", "--body", "Smudged close")
		// Now the tasks checkout exists on disk with CRLF smudged files.
		if got := run(t, root, "check"); !strings.Contains(got, "Checked 1 task(s): OK") {
			t.Fatalf("check (checked out) = %q", got)
		}
		if got := run(t, root, "list", "closed"); !strings.Contains(got, "EXAMPLE-1") {
			t.Fatalf("list closed (checked out) = %q", got)
		}
		shown := run(t, root, "show", "1", "--raw")
		if !strings.Contains(shown, "Status: closed\r\n") || !strings.Contains(shown, "Topic: release\r\n") {
			t.Fatalf("checked out task content = %q", shown)
		}
	})
}

func TestCloseAcquiresTaskLockBeforeMetadataSession(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Lock ordering task", "--body", "Initial description")
	before := fixtureRevision(t, repo, store.Branch)

	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(directory, "EXAMPLE", 1)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if lock != nil {
			lock.Close()
		}
	}()

	// Hold the task lock and metadata session in the documented lock order.
	// `tasks close` must fail immediately on the busy task lock rather than
	// blocking on the global metadata session lock.
	session, err := store.Begin(context.Background(), repo)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if session != nil {
			session.Close()
		}
	}()

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	var out, diagnostic bytes.Buffer
	err = Run(ctx, root, []string{"close", "1", "--body", "Closing while locked"}, IO{
		In:  strings.NewReader(""),
		Out: &out,
		Err: &diagnostic,
	})
	if err == nil || !strings.Contains(err.Error(), "EXAMPLE-1 already has a running agent or task operation") {
		t.Fatalf("expected immediate task lock error, got err = %v (stdout=%q, stderr=%q)", err, out.String(), diagnostic.String())
	}

	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
	session = nil

	fails(t, root, "EXAMPLE-1 already has a running agent or task operation", "close", "1", "--body", "Still locked")
	if after := fixtureRevision(t, repo, store.Branch); after != before {
		t.Fatalf("rejected close changed tasks ref: %s, want %s", after, before)
	}

	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	lock = nil

	run(t, root, "close", "1", "--body", "Now unlocked")
	if got := run(t, root, "list", "closed"); !strings.Contains(got, "EXAMPLE-1\tclosed\tLock ordering task") {
		t.Fatalf("list closed = %q", got)
	}
	reacquired, err := taskLock(directory, "EXAMPLE", 1)
	if err != nil {
		t.Fatalf("close did not release task lock: %v", err)
	}
	if err := reacquired.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestInteractiveCloseRejectsHeldTaskLockBeforeOpeningEditor(t *testing.T) {
	t.Parallel()
	ef := editorFixture(t)
	run(t, ef.root, "create", "Locked close task", "--body", "Initial description.")
	before := fixtureRevision(t, ef.repo, store.Branch)

	directory, err := operationState(ef.repo)
	if err != nil {
		t.Fatal(err)
	}
	worktree := filepath.Join(filepath.Dir(ef.root), ".agent-worktrees", "example-1-active")
	if err := writeTaskSession(directory, 1, taskSession{
		Worktree: worktree,
		Branch:   "refs/heads/task/example-1-active",
	}); err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(directory, "EXAMPLE", 1)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if lock != nil {
			lock.Close()
		}
	}()

	// Hold both the task lock and metadata session lock in documented order:
	// interactive close must fail immediately on the busy task lock without
	// blocking on store.Begin or opening the editor.
	session, err := store.Begin(context.Background(), ef.repo)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if session != nil {
			session.Close()
		}
	}()

	wantErr := "EXAMPLE-1 already has a running agent or task operation: " + worktree
	out, _, err := uiTerminalEnv(t, ef.root, ef.env, "close", "1")
	if out != "" || err == nil || !strings.Contains(err.Error(), wantErr) {
		t.Fatalf("locked close with active session: out=%q err=%v; want %q", out, err, wantErr)
	}
	uiAbsent(t, ef.capture)

	if err := session.Close(); err != nil {
		t.Fatal(err)
	}
	session = nil

	// Even with the metadata session unlocked, a held task lock must still
	// reject interactive close before opening the editor.
	out, _, err = uiTerminalEnv(t, ef.root, ef.env, "close", "1")
	if out != "" || err == nil || !strings.Contains(err.Error(), wantErr) {
		t.Fatalf("locked close without session: out=%q err=%v; want %q", out, err, wantErr)
	}
	uiAbsent(t, ef.capture)
	if after := fixtureRevision(t, ef.repo, store.Branch); after != before {
		t.Fatalf("rejected interactive close changed tasks ref: %s, want %s", after, before)
	}

	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	lock = nil

	ef.setEnv("TASK_TEST_CONTENT=Closed interactively after lock release.\n")
	out, _, err = uiTerminalEnv(t, ef.root, ef.env, "close", "1")
	if err != nil || !strings.HasSuffix(strings.TrimSpace(out), "EXAMPLE-1 Locked close task.md") {
		t.Fatalf("interactive close after unlock: out=%q err=%v", out, err)
	}
	uiAbsent(t, captured(t, ef.capture)["draft"].(string))
	if shown := run(t, ef.root, "show", "1"); !strings.Contains(shown, "Status: closed") || !strings.Contains(shown, "Closed interactively after lock release.") {
		t.Fatalf("unexpected closed task: %s", shown)
	}
}

func TestWithTaskStoreChecksHistoryBeforeEditor(t *testing.T) {
	t.Parallel()
	ef := editorFixture(t)
	ref, err := ef.repo.Reference(store.Branch)
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, ef.repo, store.Branch, git.ID{}, ref.ID)
	paths, err := ef.repo.Paths()
	if err != nil {
		t.Fatal(err)
	}

	handler := withTaskStore(storeRequirements{mutation: true, body: true}, func(_ context.Context, _ string, _ arguments, _ IO, _ storeInvocation) error {
		t.Fatal("handler should not run when local history is missing")
		return nil
	})
	err = handler(context.Background(), ef.root, ef.repo, arguments{
		action:     "create",
		positional: []string{"Missing history"},
		values:     map[string][]string{},
		flags:      map[string]bool{},
		prefix:     "EXAMPLE",
	}, IO{In: strings.NewReader(""), Out: &bytes.Buffer{}, Err: &bytes.Buffer{}, Env: ef.env})
	if err == nil || !strings.Contains(err.Error(), "local refs/heads/tasks is missing") {
		t.Fatalf("withTaskStore without local history: err=%v; want missing local history error", err)
	}
	uiAbsent(t, ef.capture)
	uiAbsent(t, filepath.Join(paths.CommonDir, "tasks"))
}

func TestOpenCLIStartupPropagatesPathsAndVerifiedHistory(t *testing.T) {
	repo, root := fixture(t)
	wantPaths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}

	t.Run("non-init-sets-paths-and-local-history-verified", func(t *testing.T) {
		var seen arguments
		called := false
		commands["_probe_startup"] = commandSpec{
			name:   "_probe_startup",
			hidden: true,
			min:    0, max: 0,
			run: func(_ context.Context, _ string, _ *git.Repository, a arguments, _ IO) error {
				called = true
				seen = a
				return nil
			},
		}
		t.Cleanup(func() { delete(commands, "_probe_startup") })

		if _, _, err := invoke(root, "", "_probe_startup"); err != nil {
			t.Fatalf("invoke _probe_startup: %v", err)
		}
		if !called {
			t.Fatal("probe command was not called")
		}
		if !seen.hasPaths || seen.paths != wantPaths {
			t.Fatalf("propagated paths = (%v, %+v), want (true, %+v)", seen.hasPaths, seen.paths, wantPaths)
		}
		if !seen.localHistoryVerified {
			t.Fatal("expected localHistoryVerified=true after LoadConfig")
		}
	})

	t.Run("init-sets-paths-without-marking-history-verified", func(t *testing.T) {
		original := commands["init"]
		var seen arguments
		wrapped := original
		wrapped.run = func(ctx context.Context, cwd string, r *git.Repository, a arguments, streams IO) error {
			seen = a
			return original.run(ctx, cwd, r, a, streams)
		}
		commands["init"] = wrapped
		t.Cleanup(func() { commands["init"] = original })

		if _, _, err := invoke(root, "", "init"); err != nil {
			t.Fatalf("invoke init: %v", err)
		}
		if !seen.hasPaths || seen.paths != wantPaths {
			t.Fatalf("init propagated paths = (%v, %+v), want (true, %+v)", seen.hasPaths, seen.paths, wantPaths)
		}
		if seen.localHistoryVerified {
			t.Fatal("init must not mark localHistoryVerified before RequireLocalHistory")
		}
	})

	t.Run("helpers-skip-repo-calls-when-propagated-and-fallback-otherwise", func(t *testing.T) {
		closed, err := git.Open(root)
		if err != nil {
			t.Fatal(err)
		}
		closed.Close()

		propagated := arguments{
			paths:                wantPaths,
			hasPaths:             true,
			localHistoryVerified: true,
		}
		if got, err := propagated.repositoryPaths(closed); err != nil || got != wantPaths {
			t.Fatalf("propagated.repositoryPaths(closed) = (%+v, %v), want (%+v, nil)", got, err, wantPaths)
		}
		if err := propagated.requireLocalHistory(closed); err != nil {
			t.Fatalf("propagated.requireLocalHistory(closed) = %v, want nil", err)
		}

		unpropagated := arguments{}
		if _, err := unpropagated.repositoryPaths(closed); err == nil {
			t.Fatal("unpropagated.repositoryPaths(closed) succeeded; want fallback error")
		}
		if err := unpropagated.requireLocalHistory(closed); err == nil {
			t.Fatal("unpropagated.requireLocalHistory(closed) succeeded; want fallback error")
		}
	})

	t.Run("withTasks-direct-call-checks-missing-history", func(t *testing.T) {
		missingRepo, missingRoot := fixture(t)
		ref, err := missingRepo.Reference(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, missingRepo, store.Branch, git.ID{}, ref.ID)

		handler := withTasks(func(_ context.Context, _ string, _ arguments, _ IO, _ storeInvocation, _ *store.Store) error {
			t.Fatal("withTasks handler should not run without local history")
			return nil
		})
		err = handler(context.Background(), missingRoot, missingRepo, arguments{prefix: "EXAMPLE"}, IO{})
		if err == nil || !strings.Contains(err.Error(), "local refs/heads/tasks is missing") {
			t.Fatalf("withTasks without local history: got %v, want missing local history error", err)
		}
	})

	t.Run("bare-and-missing-history-and-corrupt-head-behavior-unchanged", func(t *testing.T) {
		// Missing history still fails for init and read commands.
		noHistRepo, noHistRoot := fixture(t)
		ref, err := noHistRepo.Reference(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, noHistRepo, store.Branch, git.ID{}, ref.ID)
		fails(t, noHistRoot, "local refs/heads/tasks is missing", "init")
		fails(t, noHistRoot, "local refs/heads/tasks is missing", "list")
		fails(t, noHistRoot, "local refs/heads/tasks is missing", "status")

		// Bare repository rejects init and create, while read commands work.
		bareDir := filepath.Join(t.TempDir(), "bare.git")
		bareRepo, err := git.Init(bareDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		defer bareRepo.Close()
		fails(t, bareDir, "run task commands from an implementation worktree", "init")

		who := git.Signature{Name: "Task Test", Email: "task@example.invalid", When: time.Unix(1700000100, 0)}
		cfgBlob, err := bareRepo.WriteBlob([]byte("prefix: EXAMPLE\n"))
		if err != nil {
			t.Fatal(err)
		}
		taskBlob, err := bareRepo.WriteBlob([]byte("# EXAMPLE-1: Bare task\n\nStatus: open\n\n## Description\n\nBody\n"))
		if err != nil {
			t.Fatal(err)
		}
		tree, err := bareRepo.WriteTree([]git.TreeEntry{
			{Name: ".tasks.yml", ID: cfgBlob, Mode: 0100644},
			{Name: "EXAMPLE-1 Bare task.md", ID: taskBlob, Mode: 0100644},
		})
		if err != nil {
			t.Fatal(err)
		}
		tip, err := bareRepo.WriteCommit(tree, nil, who, who, "seed bare tasks\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, bareRepo, store.Branch, tip, git.ID{})
		fails(t, bareDir, "run task commands from an implementation worktree", "create", "Nope", "--body", "Body")
		if got := run(t, bareDir, "list", "open"); !strings.Contains(got, "EXAMPLE-1\topen\tBare task") {
			t.Fatalf("bare list = %q", got)
		}
		if got := run(t, bareDir, "show", "1"); !strings.Contains(got, "Bare task") {
			t.Fatalf("bare show = %q", got)
		}
		if got := run(t, bareDir, "status"); got == "" {
			t.Fatal("bare status returned empty output")
		}

		// Corrupt primary HEAD does not break read-only CLI commands via OpenCheckout.
		corruptRepo, corruptRoot := fixture(t)
		run(t, corruptRoot, "create", "Corrupt HEAD task", "--body", "Still readable.")
		corruptPaths, err := corruptRepo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(corruptPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
		if got := run(t, corruptRoot, "list", "open"); !strings.Contains(got, "EXAMPLE-1\topen\tCorrupt HEAD task") {
			t.Fatalf("list with non-branch HEAD = %q", got)
		}
		if got := run(t, corruptRoot, "show", "1"); !strings.Contains(got, "Still readable.") {
			t.Fatalf("show with non-branch HEAD = %q", got)
		}
	})
}

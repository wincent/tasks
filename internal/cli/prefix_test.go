package cli

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestRepositoryTaskPrefix(t *testing.T) {
	t.Parallel()
	wf := taskWorkflowFixture(t)
	repo, root := wf.repo, wf.root
	oldMain, err := repo.ResolveCommit(mainRef)
	if err != nil {
		t.Fatal(err)
	}
	stale, err := createCheckout(repo, "stale-", oldMain, "")
	if err != nil {
		t.Fatal(err)
	}
	commitTasksConfig(t, repo, "# Ticket key\nprefix: 'RUN' # shared by all worktrees\n")

	// All worktrees see the committed config on refs/heads/tasks.
	path := strings.TrimSpace(run(t, stale.Paths.WorkDir, "create", "Configured prefix", "--body", "Example task"))
	if filepath.Base(path) != "RUN-1 Configured prefix.md" {
		t.Fatalf("create: %s", path)
	}
	for _, arg := range []string{"1", "RUN-1", "run-1"} {
		if out := run(t, root, "show", arg, "--raw"); !strings.HasPrefix(out, "# RUN-1: Configured prefix\n") {
			t.Fatalf("show %s: %s", arg, out)
		}
	}
	if _, _, err := invoke(root, "", "show", "EXAMPLE-1"); err == nil || ExitCode(err) != 2 || !strings.Contains(err.Error(), "RUN-1") {
		t.Fatalf("wrong prefix: %v", err)
	}
	if out := run(t, root, "list", "all"); !strings.Contains(out, "RUN-1\topen\tConfigured prefix") {
		t.Fatalf("list: %s", out)
	}
	artifact := filepath.Join(t.TempDir(), "evidence.txt")
	testutil.WriteFile(t, artifact, []byte("fixture evidence"))
	if out := strings.TrimSpace(run(t, root, "store", "RUN-1", artifact)); out != "tasks/storage/RUN-1/evidence.txt" {
		t.Fatalf("store: %s", out)
	}

	var checkoutPath string
	out, err := wf.invokePi(context.Background(), root, func(_ context.Context, cmd process.Command) process.Result {
		checkoutPath = piWorktree(t, cmd)
		if !strings.HasPrefix(filepath.Base(checkoutPath), "run-1-") || !strings.HasPrefix(cmd.Args[len(cmd.Args)-1], "Read RUN-1 at ") {
			t.Fatalf("checkout %s, args %v", checkoutPath, cmd.Args)
		}
		if branch := strings.TrimPrefix(fixtureHead(t, openFixtureRepo(t, checkoutPath)).Branch, "refs/heads/"); !strings.HasPrefix(branch, "task/run-1-") {
			t.Fatalf("task branch: %s", branch)
		}
		commitImplementation(t, checkoutPath, "feature.txt", "fixture")
		return process.Result{}
	}, "run", "run-1", "--no-merge")
	if err != nil || !strings.Contains(out, "RUN-1 (Configured prefix) ready for review.\n") {
		t.Fatalf("run: %v\n%s", err, out)
	}
	if out := strings.TrimSpace(run(t, root, "worktree", "1")); filepath.Join(root, out) != checkoutPath {
		t.Fatalf("worktree: %s, want %s", out, checkoutPath)
	}
	if out := run(t, checkoutPath, "merge"); !strings.Contains(out, "RUN-1 (Configured prefix) merged into local main.\n") {
		t.Fatalf("merge: %s", out)
	}
	if out := run(t, root, "check"); !strings.Contains(out, "Checked 1 task(s)") {
		t.Fatalf("check: %s", out)
	}
	testutil.WriteFile(t, filepath.Join(root, "tasks", "EXAMPLE-9000 Wrong prefix.md"), []byte("Status: open\n"))
	if path := strings.TrimSpace(run(t, root, "create", "Next task", "--body", "fixture")); filepath.Base(path) != "RUN-2 Next task.md" {
		t.Fatalf("wrong-prefix file affected allocation: %s", path)
	}
	if _, _, err := invoke(root, "", "check"); err == nil || !strings.Contains(err.Error(), "expected 'RUN-") {
		t.Fatalf("check wrong filename: %v", err)
	}
}

func TestTaskConfigRequiresExactLocalTasksBranch(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	tasksRef, err := repo.Reference(store.Branch)
	if err != nil {
		t.Fatal(err)
	}
	writeFixtureLooseRef(t, repo, "refs/tags/"+store.Branch, tasksRef.ID)
	gittest.PublishRef(t, repo, store.Branch, git.ID{}, tasksRef.ID)
	for _, args := range [][]string{{"init"}, {"show", "1"}, {"cleanup"}} {
		if _, _, err := invoke(root, "", args...); err == nil || !strings.Contains(err.Error(), "local refs/heads/tasks is missing") {
			t.Fatalf("%v missing tasks with lookalike tag: %v", args, err)
		}
	}
	gittest.PublishRef(t, repo, "refs/heads/other", tasksRef.ID, git.ID{})
	writeFixtureSymbolicRef(t, repo, store.Branch, "refs/heads/other")
	for _, args := range [][]string{{"init"}, {"show", "1"}, {"cleanup"}} {
		if _, _, err := invoke(root, "", args...); err == nil || !strings.Contains(err.Error(), "refs/heads/tasks must be a direct branch") {
			t.Fatalf("%v symbolic tasks: %v", args, err)
		}
	}
}

func TestTaskConfigIsRequiredOnTasksBranch(t *testing.T) {
	t.Parallel()
	for _, tt := range []struct {
		name, config, want string
		initSucceeds       bool
	}{
		{"missing", "", ".tasks.yml is missing from refs/heads/tasks", true},
		{"invalid", "prefix: EXAMPLE-\n", "invalid .tasks.yml", false},
	} {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			commitTasksConfig(t, repo, tt.config)
			// A valid but uncommitted file in the implementation worktree does
			// not rescue the committed setting on refs/heads/tasks.
			testutil.WriteFile(t, filepath.Join(root, ".tasks.yml"), []byte("prefix: EXAMPLE\n"))
			tasksDir := filepath.Join(root, "tasks")
			if tt.initSucceeds {
				if out := strings.TrimSpace(run(t, root, "init")); out != tasksDir {
					t.Fatalf("init without .tasks.yml: %q", out)
				}
				// An uncommitted tasks/.tasks.yml also does not rescue the committed setting.
				testutil.WriteFile(t, filepath.Join(tasksDir, ".tasks.yml"), []byte("prefix: DEMO\n"))
			} else {
				out, _, err := invoke(root, "", "init")
				if out != "" || err == nil || !strings.Contains(err.Error(), tt.want) || !strings.Contains(err.Error(), "commit a root .tasks.yml to refs/heads/tasks") {
					t.Fatalf("init: out=%q error=%v", out, err)
				}
				if _, err := os.Stat(tasksDir); !os.IsNotExist(err) {
					t.Fatalf("created task checkout: %v", err)
				}
			}
			for _, args := range [][]string{{"create", "No config", "--body", "fixture"}, {"list", "all"}, {"show", "1"}, {"cleanup"}} {
				out, _, err := invoke(root, "", args...)
				if out != "" || err == nil || !strings.Contains(err.Error(), tt.want) || !strings.Contains(err.Error(), "commit a root .tasks.yml to refs/heads/tasks") {
					t.Fatalf("%v: out=%q error=%v", args, out, err)
				}
			}
			if out := run(t, t.TempDir(), "show", "--help"); !strings.Contains(out, "Usage: tasks show") {
				t.Fatalf("help: %s", out)
			}
			if tt.initSucceeds {
				// Committing tasks/.tasks.yml on refs/heads/tasks unblocks commands.
				commitFixtureFiles(t, tasksDir, "chore: configure tasks", ".tasks.yml")
				created := strings.TrimSpace(run(t, root, "create", "First task", "--body", "Configured on tasks branch"))
				if filepath.Base(created) != "DEMO-1 First task.md" {
					t.Fatalf("created = %q", created)
				}
				if out := run(t, root, "check"); !strings.Contains(out, "Checked 1 task(s)") {
					t.Fatalf("check: %s", out)
				}
			}
		})
	}
}

package cli

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func TestCleanupBranchesDefaultsToLocalMainWithoutTaskRecords(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	commitTasksConfig(t, repo, "prefix: DEV\n")
	base := fixtureRevision(t, repo, mainRef)
	for _, name := range []string{"task/dev-7-first", "task/dev-7-second", "task/dev-70", "task/example-7", "other"} {
		gittest.PublishRef(t, repo, "refs/heads/"+name, base, git.ID{})
	}
	fixtureCreateAndSwitchBranch(t, repo, "task/dev-7-unmerged", "HEAD")
	tip := commitImplementation(t, root, "unmerged.txt", "not in local main\n")
	fixtureSwitchBranch(t, repo, "main")
	writeFixtureLooseRef(t, repo, "refs/remotes/origin/main", tip)
	writeFixtureSymbolicRef(t, repo, "refs/heads/task/dev-7-alias", "refs/heads/main")
	testutil.RunGit(t, root, "pack-refs", "--all")

	for _, apply := range []bool{false, true} {
		args, action := []string{"cleanup", "7"}, "Would remove"
		if apply {
			args, action = append(args, "--apply"), "Removed"
		}
		out := run(t, root, args...)
		for _, want := range []string{
			action + " branch task/dev-7-first",
			action + " branch task/dev-7-second",
			"Keep branch task/dev-7-alias: symbolic branch refs are protected",
			"Keep branch task/dev-7-unmerged: branch is not merged into local main",
		} {
			if !strings.Contains(out, want+"\n") {
				t.Fatalf("missing %q in:\n%s", want, out)
			}
		}
		for _, name := range []string{"task/dev-7-first", "task/dev-7-second"} {
			_, err := repo.Reference("refs/heads/" + name)
			if (!apply && err != nil) || (apply && !git.HasCode(err, git.NotFound)) {
				t.Fatalf("unexpected lookup for %s after %v: %v", name, args, err)
			}
		}
		for _, name := range []string{"main", "tasks", "task/dev-70", "task/dev-7-unmerged", "task/dev-7-alias", "task/example-7", "other"} {
			if _, err := repo.Reference("refs/heads/" + name); err != nil {
				t.Fatalf("lost %s after %v: %v", name, args, err)
			}
		}
	}
	if out := run(t, root, "cleanup"); !strings.Contains(out, "Would remove branch task/dev-70\n") || strings.Contains(out, "task/example-7") {
		t.Fatal(out)
	}
}

func TestCleanupKeepsLegacyTaskDestination(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	const parent = "task/example-2"
	const child = "task/example-1"
	ticket := run(t, root, "create", "Child", "--body", "Land on the legacy topic")
	run(t, root, "create", "Parent", "--body", "Land on main")
	path := strings.TrimSpace(ticket)
	metadata := filepath.Dir(path)
	content := strings.Replace(string(testutil.ReadFile(t, path)), "Status: open\n", "Status: open\nTopic: "+parent+"\n", 1)
	testutil.WriteFile(t, path, []byte(content))
	commitFixtureFiles(t, metadata, "record legacy topic", filepath.Base(path))
	run(t, root, "archive", "1")
	dir := filepath.Join("archive", "0")
	oldRel := filepath.Join(dir, filepath.Base(path))
	legacy := filepath.Join(dir, "OLD-1 Child.md")
	if err := os.Rename(filepath.Join(metadata, oldRel), filepath.Join(metadata, legacy)); err != nil {
		t.Fatal(err)
	}
	gittest.UnstageFile(t, openFixtureRepo(t, metadata), oldRel)
	commitFixtureFiles(t, metadata, "retain an old implementation prefix", legacy)
	path = filepath.Join(metadata, legacy)

	fixtureCreateAndSwitchBranch(t, repo, child, "HEAD")
	childTip := commitImplementation(t, root, "child.txt", "child changes\n")
	fixtureCreateAndSwitchBranch(t, repo, parent, "main")
	fixtureCommitTree(t, repo, fixtureRootTree(t, repo, childTip), "squash child")
	parentTip := commitImplementation(t, root, "parent.txt", "parent changes\n")
	fixtureSwitchBranch(t, repo, "main")
	fixtureCommitTree(t, repo, fixtureRootTree(t, repo, parentTip), "squash parent")

	directory := testutil.TempDir(t)
	worktree := filepath.Join(directory, "parent")
	fixtureAddWorktree(t, repo, worktree, parent)
	ignored := filepath.Join(worktree, "ignored.txt")
	setFixtureConfig(t, repo, "core.excludesFile", filepath.Join(directory, "excludes"))
	testutil.WriteFile(t, filepath.Join(directory, "excludes"), []byte("ignored.txt\n"))
	testutil.WriteFile(t, ignored, []byte("preserve me\n"))
	protect := func(args ...string) {
		t.Helper()
		out := run(t, root, args...)
		for _, label := range []string{worktree, "branch " + parent} {
			if !strings.Contains(out, "Keep "+label+": branch is the recorded destination for OLD-1") {
				t.Fatalf("%v did not protect %s:\n%s", args, label, out)
			}
		}
		if got := string(testutil.ReadFile(t, ignored)); got != "preserve me\n" {
			t.Fatal(got)
		}
	}
	protect("cleanup", "2")
	testutil.WriteFile(t, path, []byte(strings.Replace(string(testutil.ReadFile(t, path)), "Topic: "+parent+"\n", "", 1)))
	protect("cleanup", "2", "--apply")
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	protect("cleanup", "2", "--apply")
	if got := fixtureRevision(t, openFixtureRepo(t, worktree), "HEAD"); got != parentTip {
		t.Fatalf("parent checkout moved: %s", got)
	}
	if got := fixtureRevision(t, repo, child); got != childTip {
		t.Fatalf("child branch moved: %s", got)
	}
	// Once no checkout reserves the branch, the committed topic still does.
	gittest.DetachHead(t, openFixtureRepo(t, worktree))
	if out := run(t, root, "cleanup", "2", "--apply"); !strings.Contains(out, "Keep branch "+parent+": branch is the recorded destination for OLD-1") {
		t.Fatal(out)
	}
}

func TestCleanupMatchesRewrittenCommitTrees(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	const rewritten = "task/example-7-rewritten"
	const mode = "task/example-7-mode"
	const revert = "task/example-7-revert"
	base := fixtureRevision(t, repo, mainRef)

	fixtureCreateAndSwitchBranch(t, repo, rewritten, "HEAD")
	commitImplementation(t, root, "one.txt", "first task change\n")
	commitImplementation(t, root, "two.txt", "second task change\n")
	fixtureCreateAndSwitchBranch(t, repo, mode, "HEAD")
	if err := os.Chmod(filepath.Join(root, "one.txt"), 0755); err != nil {
		t.Fatal(err)
	}
	commitFixtureFiles(t, root, "make one.txt executable", "one.txt")
	fixtureSwitchBranch(t, repo, "main")

	taskTree := fixtureRootTree(t, repo, fixtureRevision(t, repo, "refs/heads/"+rewritten))
	fixtureCommitTree(t, repo, taskTree, "squash the task changes")
	squashTree := fixtureRootTree(t, repo, fixtureRevision(t, repo, mainRef))
	if squashTree != taskTree {
		t.Fatalf("squash tree %s does not match task tree %s", squashTree, taskTree)
	}
	main := commitImplementation(t, root, "later.txt", "destination moved on\n")
	who, err := repo.Signatures()
	if err != nil {
		t.Fatal(err)
	}
	revertCommit, err := repo.WriteCommit(fixtureRootTree(t, repo, base), []git.ID{main}, who.Author, who.Committer, "restore the old shared snapshot\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, "refs/heads/"+revert, revertCommit, git.ID{})

	for _, apply := range []bool{false, true} {
		args, action := []string{"cleanup", "7"}, "Would remove"
		if apply {
			args, action = append(args, "--apply"), "Removed"
		}
		out := run(t, root, args...)
		for _, want := range []string{
			action + " branch " + rewritten,
			"Keep branch " + mode + ": branch is not merged into local main",
			"Keep branch " + revert + ": branch is not merged into local main",
		} {
			if !strings.Contains(out, want+"\n") {
				t.Fatalf("missing %q in:\n%s", want, out)
			}
		}
		_, err := repo.Reference("refs/heads/" + rewritten)
		if (!apply && err != nil) || (apply && !git.HasCode(err, git.NotFound)) {
			t.Fatalf("unexpected lookup for %s after %v: %v", rewritten, args, err)
		}
		for _, name := range []string{mode, revert} {
			if _, err := repo.Reference("refs/heads/" + name); err != nil {
				t.Fatalf("lost %s after %v: %v", name, args, err)
			}
		}
		if got := fixtureRevision(t, repo, mainRef); got != main {
			t.Fatalf("cleanup changed main from %s to %s", main, got)
		}
	}
}

func TestCleanupKeepsBranchesInUse(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	base := fixtureRevision(t, repo, mainRef)
	for _, name := range []string{"task/example-7-current", "task/example-7-rebase", "task/example-7-rebase-update", "task/example-7-bisect", "task/example-7-unused", "task/example-8-running"} {
		gittest.PublishRef(t, repo, "refs/heads/"+name, base, git.ID{})
	}
	// A task branch checked out at the primary worktree is never removable.
	fixtureSwitchBranch(t, repo, "task/example-7-current")
	directory, err := operationState(repo)
	if err != nil {
		t.Fatal(err)
	}
	lock, err := taskLock(directory, "EXAMPLE", 8)
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Close()

	worktree := filepath.Join(t.TempDir(), "detached")
	fixtureAddDetachedWorktree(t, repo, worktree, "main")
	gitDir := fixturePaths(t, openFixtureRepo(t, worktree)).GitDir
	rebase := filepath.Join(gitDir, "rebase-merge")
	if err := os.Mkdir(rebase, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(rebase, "head-name"), []byte("refs/heads/task/example-7-rebase\n"))
	testutil.WriteFile(t, filepath.Join(rebase, "update-refs"), []byte("refs/heads/task/example-7-rebase-update\n"+base.String()+"\n"+(git.ID{}).String()+"\n"))
	testutil.WriteFile(t, filepath.Join(gitDir, "BISECT_START"), []byte("task/example-7-bisect\n"))
	for _, apply := range []bool{false, true} {
		args, action := []string{"cleanup"}, "Would remove"
		if apply {
			args, action = append(args, "--apply"), "Removed"
		}
		out := run(t, root, args...)
		for _, want := range []string{
			"Keep branch task/example-7-current: still checked out",
			"Keep branch task/example-7-rebase: rebase",
			"Keep branch task/example-7-rebase-update: rebase",
			"Keep branch task/example-7-bisect: bisect",
			"Keep branch task/example-8-running:",
		} {
			if !strings.Contains(out, want) {
				t.Fatalf("missing %q in:\n%s", want, out)
			}
			branch, _, _ := strings.Cut(strings.TrimPrefix(want, "Keep branch "), ":")
			if _, err := repo.Reference("refs/heads/" + branch); err != nil {
				t.Fatalf("lost branch %s: %v", branch, err)
			}
		}
		if !strings.Contains(out, action+" branch task/example-7-unused\n") {
			t.Fatal(out)
		}
	}
}

func TestCleanupBranchRechecksRefAndCheckout(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	const name = "refs/heads/task/example-7"
	gittest.PublishRef(t, repo, name, fixtureRevision(t, repo, mainRef), git.ID{})
	ref, err := repo.Reference(name)
	if err != nil {
		t.Fatal(err)
	}
	tip := commitImplementation(t, root, "main.txt", "another merged commit\n")
	gittest.PublishRef(t, repo, name, tip, ref.ID)
	target, err := cleanupDestination(repo, "EXAMPLE", "main", 7)
	if err != nil {
		t.Fatal(err)
	}
	var changed *git.ChangedError
	if err := cleanMergedBranch(repo, name, ref, nil, "EXAMPLE", "main", target, true, nil); !errors.As(err, &changed) {
		t.Fatalf("expected changed ref error, got %v", err)
	}
	ref, err = repo.Reference(name)
	if err != nil {
		t.Fatal(err)
	}
	fixtureAddWorktree(t, repo, filepath.Join(t.TempDir(), "new"), "task/example-7")
	if err := cleanMergedBranch(repo, name, ref, nil, "EXAMPLE", "main", target, true, nil); err == nil || !strings.Contains(err.Error(), "still checked out") {
		t.Fatalf("expected refusal with new checkout, got %v", err)
	}
	if actual, err := repo.Reference(name); err != nil || actual != ref {
		t.Fatalf("branch changed: %+v, %v", actual, err)
	}
}

func TestCleanupUsesCurrentMergeResult(t *testing.T) {
	t.Parallel()
	for _, scenario := range []string{"ancestral-revert", "historical-tree", "conflict", "ours-strategy", "custom-attribute"} {
		t.Run(scenario, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			const branch = "task/example-9"
			base := commitImplementation(t, root, "feature.txt", "base\n")
			gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})

			switch scenario {
			case "historical-tree":
				commitImplementation(t, root, "feature.txt", "incoming\n")
				fixtureCommitTree(t, repo, fixtureRootTree(t, repo, base), "revert incoming")
			case "conflict":
				commitImplementation(t, root, "feature.txt", "destination\n")
			}
			dir := testutil.TempDir(t)
			checkout := filepath.Join(dir, "task")
			fixtureAddWorktree(t, repo, checkout, branch)
			commitFixtureFiles(t, checkout, "distinct task history")
			tip := commitImplementation(t, checkout, "feature.txt", "incoming\n")
			switch scenario {
			case "ancestral-revert":
				if err := repo.Checkout(base, tip); err != nil {
					t.Fatal(err)
				}
				gittest.PublishRef(t, repo, mainRef, tip, base)
				fixtureCommitTree(t, repo, fixtureRootTree(t, repo, base), "revert incoming")
			case "ours-strategy", "custom-attribute":
				fixtureCommitTree(t, repo, fixtureRootTree(t, repo, tip), "cherry-pick incoming")
				commitImplementation(t, root, "unrelated.txt", "different tree\n")
				if scenario == "ours-strategy" {
					setFixtureConfig(t, repo, "branch.main.mergeOptions", "-s ours")
				} else {
					commitImplementation(t, root, ".gitattributes", "feature.txt merge=ours\n")
				}
			}

			for _, apply := range []bool{false, true} {
				args, action := []string{"cleanup", "9"}, "Would remove"
				if apply {
					args, action = append(args, "--apply"), "Removed"
				}
				if scenario != "ancestral-revert" {
					action = "Keep"
				}
				out := run(t, root, args...)
				for _, label := range []string{checkout, "branch " + branch} {
					if !strings.Contains(out, action+" "+label) {
						t.Fatalf("missing %s %s in %s", action, label, out)
					}
				}
			}
			if scenario != "ancestral-revert" {
				if got := fixtureRevision(t, openFixtureRepo(t, checkout), "HEAD"); got != tip {
					t.Fatalf("checkout changed to %s", got)
				}
				if got := fixtureRevision(t, repo, branch); got != tip {
					t.Fatalf("branch changed to %s", got)
				}
			} else if _, err := os.Stat(checkout); !os.IsNotExist(err) {
				t.Fatalf("checkout not removed: %v", err)
			}
		})
	}
}

func TestReadBranchReservationRejectsSymlinkFIFOAndDirectory(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	regular := filepath.Join(dir, "head-name")
	testutil.WriteFile(t, regular, []byte("refs/heads/task/example-1\n"))
	got, err := readBranchReservation(regular)
	if err != nil || string(got) != "refs/heads/task/example-1\n" {
		t.Fatalf("regular: %q, %v", got, err)
	}
	if _, err := readBranchReservation(filepath.Join(dir, "missing")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing: %v, want os.ErrNotExist", err)
	}

	link := filepath.Join(dir, "link")
	if err := os.Symlink(regular, link); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(dir, "dangling")
	if err := os.Symlink(filepath.Join(dir, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name string
		path string
	}{
		{"symlink", link},
		{"dangling", dangling},
		{"fifo", fifo},
		{"directory", subdir},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, err := readBranchReservation(tc.path)
			if err == nil || errors.Is(err, os.ErrNotExist) || !strings.Contains(err.Error(), "cannot inspect branch reservation") {
				t.Fatalf("%s: got %v", tc.name, err)
			}
		})
	}

	// End-to-end: a FIFO or symlink at BISECT_START blocks branch deletion without hanging.
	for _, kind := range []string{"symlink", "dangling", "fifo"} {
		t.Run("cleanup-"+kind, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			const branch = "task/example-7-reserved"
			base := fixtureRevision(t, repo, mainRef)
			gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
			worktree := filepath.Join(t.TempDir(), "detached")
			fixtureAddDetachedWorktree(t, repo, worktree, "main")
			gitDir := fixturePaths(t, openFixtureRepo(t, worktree)).GitDir
			bisectPath := filepath.Join(gitDir, "BISECT_START")
			switch kind {
			case "symlink":
				target := filepath.Join(t.TempDir(), "secret")
				testutil.WriteFile(t, target, []byte("other-branch\n"))
				if err := os.Symlink(target, bisectPath); err != nil {
					t.Fatal(err)
				}
			case "dangling":
				if err := os.Symlink(filepath.Join(t.TempDir(), "absent"), bisectPath); err != nil {
					t.Fatal(err)
				}
			case "fifo":
				if err := syscall.Mkfifo(bisectPath, 0600); err != nil {
					t.Fatal(err)
				}
			}
			for _, args := range [][]string{{"cleanup", "7"}, {"cleanup", "7", "--apply"}} {
				out := run(t, root, args...)
				if !strings.Contains(out, "Keep branch "+branch+": cannot inspect branch reservation") {
					t.Fatalf("%v output:\n%s", args, out)
				}
				if _, err := repo.Reference("refs/heads/" + branch); err != nil {
					t.Fatalf("lost branch %s after %v: %v", branch, args, err)
				}
			}
		})
	}
}

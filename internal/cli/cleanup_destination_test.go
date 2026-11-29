package cli

import (
	"errors"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/store"
)

func TestMergeKeepsCheckoutUsedAsRecordedDestination(t *testing.T) {
	t.Parallel()
	for _, dirty := range []bool{false, true} {
		t.Run(map[bool]string{false: "clean", true: "dirty"}[dirty], func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			const branch = "task/example-1"
			run(t, root, "create", "Parent", "--body", "Merge into main")
			path := strings.TrimSpace(run(t, root, "create", "Child", "--body", "Uses a legacy destination"))
			content := string(uiBytes(t, path))
			writeSafetyFile(t, path, strings.Replace(content, "Status: open\n", "Status: open\nTopic: "+branch+"\n", 1))
			commitFixtureFiles(t, filepath.Dir(path), "record a dependent topic", filepath.Base(path))

			if dirty {
				writeSafetyFile(t, path, content)
			}

			dir, err := filepath.EvalSymlinks(t.TempDir())
			if err != nil {
				t.Fatal(err)
			}
			checkout := filepath.Join(dir, "task")
			fixtureAddBranchWorktree(t, repo, branch, checkout, "main")
			commitImplementation(t, checkout, ".gitignore", "ignored.txt\n")
			ignored := filepath.Join(checkout, "ignored.txt")
			writeSafetyFile(t, ignored, "preserve me\n")
			out, diagnostic, err := invoke(root, "", "merge", "1")
			if err != nil || !strings.Contains(out, "merged into local main") ||
				!strings.Contains(diagnostic, "recorded destination for EXAMPLE-2") {
				t.Fatalf("merge: %v\n%s\n%s", err, out, diagnostic)
			}
			if got := string(uiBytes(t, ignored)); got != "preserve me\n" {
				t.Fatal(got)
			}
		})
	}
}

func TestCleanupRejectsRetargetAfterDestinationSelection(t *testing.T) {
	t.Parallel()
	for _, removal := range []string{"worktree", "branch"} {
		t.Run(removal, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			const branch = "task/example-1"
			const refName = "refs/heads/" + branch
			ticket := strings.TrimSpace(run(t, root, "create", "Land on a topic", "--topic", "before", "--body", "Implementation"))
			setRef(t, repo, "refs/heads/after", fixtureRevision(t, repo, mainRef), git.ID{})
			tip := commitImplementation(t, root, "feature.txt", "task work\n")
			setRef(t, repo, "refs/heads/before", tip, git.ID{})
			setRef(t, repo, refName, tip, git.ID{})

			ref, err := repo.Reference(refName)
			if err != nil {
				t.Fatal(err)
			}

			var entry checkout
			if removal == "worktree" {
				path := filepath.Join(t.TempDir(), "task")
				fixtureAddWorktree(t, repo, path, branch)
				entry, err = findCheckout(repo, root, "EXAMPLE", 1, path, nil)
				if err != nil {
					t.Fatal(err)
				}
			}
			directory, err := operationState(repo)
			if err != nil {
				t.Fatal(err)
			}
			lock, err := taskLock(directory, "EXAMPLE", 1)
			if err != nil {
				t.Fatal(err)
			}
			defer lock.Close()
			target, err := cleanupDestination(repo, "EXAMPLE", "main", 1)
			if err != nil || target.destination != "before" {
				t.Fatalf("expected old topic, got %q: %v", target.destination, err)
			}

			// Direct Git commits do not honor the task lock.
			writeSafetyFile(t, ticket, strings.Replace(string(uiBytes(t, ticket)), "Topic: before\n", "Topic: after\n", 1))
			commitFixtureFiles(t, filepath.Dir(ticket), "retarget task", filepath.Base(ticket))
			if removal == "worktree" {
				err = cleanMerged(repo, entry, root, "EXAMPLE", "main", target, true)
			} else {
				err = cleanMergedBranch(repo, refName, ref, nil, "EXAMPLE", "main", target, true, nil)
			}
			var changed *git.ChangedError
			if !errors.As(err, &changed) || changed.Name != store.Branch || changed.Expected != target.metadata {
				t.Errorf("expected rejection of stale metadata, got %v", err)
			}
			if actual, err := repo.Reference(refName); err != nil || actual != ref {
				t.Errorf("branch changed: %+v, %v", actual, err)
			}
			if removal == "worktree" {
				if got := string(uiBytes(t, filepath.Join(entry.Paths.WorkDir, "feature.txt"))); got != "task work\n" {
					t.Errorf("worktree content changed: %q", got)
				}
			}
		})
	}
}

func TestCleanupProtectsWorkingOnlyDestination(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)

	const branch = "task/example-2"
	path := strings.TrimSpace(run(t, root, "create", "Child", "--body", "Will use a legacy destination"))
	content := string(uiBytes(t, path))
	writeSafetyFile(t, path, strings.Replace(content, "Status: open\n", "Status: open\nTopic: "+branch+"\n", 1))
	setRef(t, repo, "refs/heads/"+branch, fixtureRevision(t, repo, mainRef), git.ID{})
	if out := run(t, root, "cleanup", "--apply"); !strings.Contains(out, "recorded destination for EXAMPLE-1") {
		t.Fatal(out)
	}
}

func TestCleanupPreviewReusesDestinationsAcrossMultipleBranches(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	const protected = "task/example-1-protected"
	const removableA = "task/example-2-first"
	const removableB = "task/example-2-second"
	const unmerged = "task/example-4-unmerged"

	run(t, root, "create", "Parent", "--body", "Protected by child topic")
	run(t, root, "create", "Removable", "--body", "Merged into main")
	childPath := strings.TrimSpace(run(t, root, "create", "Child", "--body", "Uses protected branch"))
	run(t, root, "create", "Pending", "--body", "Has unmerged commits")
	content := string(uiBytes(t, childPath))
	writeSafetyFile(t, childPath, strings.Replace(content, "Status: open\n", "Status: open\nTopic: "+protected+"\n", 1))
	commitFixtureFiles(t, filepath.Dir(childPath), "record protected destination", filepath.Base(childPath))

	base := fixtureRevision(t, repo, mainRef)
	for _, branch := range []string{protected, removableA, removableB} {
		setRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	}
	fixtureCreateAndSwitchBranch(t, repo, unmerged, "HEAD")
	commitImplementation(t, root, "unmerged.txt", "pending work\n")
	fixtureSwitchBranch(t, repo, "main")

	worktreeDir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	wt := filepath.Join(worktreeDir, "example-2")
	fixtureAddWorktree(t, repo, wt, removableA)

	out := run(t, root, "cleanup")
	for _, want := range []string{
		"Would remove " + wt,
		"Keep branch " + protected + ": branch is the recorded destination for EXAMPLE-3; retarget that task first",
		"Would remove branch " + removableA,
		"Would remove branch " + removableB,
		"Keep branch " + unmerged + ": branch is not merged into local main",
	} {
		if !strings.Contains(out, want+"\n") {
			t.Fatalf("missing %q in:\n%s", want, out)
		}
	}
}

func TestCleanupPassCachesDestinationTips(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	initial := fixtureRevision(t, repo, mainRef)
	setRef(t, repo, "refs/heads/topic", initial, git.ID{})

	pass := &cleanupPass{repo: repo, prefix: "EXAMPLE", defaultTarget: "main"}
	defer pass.close()

	gotMain, err := pass.tip("main")
	if err != nil || gotMain != initial {
		t.Fatalf("initial main tip = %s, %v; want %s", gotMain, err, initial)
	}
	// Advance main after caching; the pass must return the cached tip for main
	// while still resolving uncached destinations fresh.
	next := commitImplementation(t, root, "advanced.txt", "next\n")
	if next == initial {
		t.Fatal("commit did not advance main")
	}
	if cached, err := pass.tip("main"); err != nil || cached != initial {
		t.Fatalf("cached main tip = %s, %v; want %s", cached, err, initial)
	}
	if gotTopic, err := pass.tip("topic"); err != nil || gotTopic != initial {
		t.Fatalf("topic tip = %s, %v; want %s", gotTopic, err, initial)
	}
	if _, err := pass.tip("missing"); err == nil {
		t.Fatal("expected error for missing destination")
	}
	setRef(t, repo, "refs/heads/missing", next, git.ID{})
	if _, err := pass.tip("missing"); err == nil {
		t.Fatal("expected cached error for missing destination")
	}
}

func TestCleanupRejectsAssumeValidSkipWorktreeAndSubmodule(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name string
		prep func(t *testing.T, repo *git.Repository, wt string)
		want string
	}{
		{
			name: "assume-unchanged",
			prep: func(t *testing.T, _ *git.Repository, wt string) {
				systemGit(t, wt, "update-index", "--assume-unchanged", "file.txt")
			},
			want: "assume-unchanged index entry",
		},
		{
			name: "skip-worktree",
			prep: func(t *testing.T, _ *git.Repository, wt string) {
				systemGit(t, wt, "update-index", "--skip-worktree", "file.txt")
			},
			want: "skip-worktree",
		},
		{
			name: "submodule",
			prep: func(t *testing.T, repo *git.Repository, wt string) {
				sub := fixtureRevision(t, repo, mainRef)
				systemGit(t, wt, "update-index", "--add", "--cacheinfo", "160000,"+sub.String()+",submod")
				systemGit(t, wt, "commit", "-m", "add submodule")
				// Advance main to include the submodule commit so cleanup reaches index inspection.
				tip := fixtureRevision(t, repo, "refs/heads/task/example-1")
				setRef(t, repo, mainRef, tip, sub)
			},
			want: "submodule",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			commitImplementation(t, root, "file.txt", "hello\n")
			const branch = "task/example-1"
			dir, err := filepath.EvalSymlinks(t.TempDir())
			if err != nil {
				t.Fatal(err)
			}
			wt := filepath.Join(dir, "task")
			fixtureAddBranchWorktree(t, repo, branch, wt, "main")
			tc.prep(t, repo, wt)
			out := run(t, root, "cleanup")
			if !strings.Contains(out, "Keep "+wt+":") || !strings.Contains(out, tc.want) {
				t.Fatalf("cleanup output = %q, want Keep with %q", out, tc.want)
			}
		})
	}
}

package cli

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

func TestFindCheckoutSelectedAvoidsOpeningUnrelatedWorktrees(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	base := fixtureRevision(t, repo, mainRef)
	for _, branch := range []string{"task/example-1", "task/example-2", "task/example-3"} {
		gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	}
	dir := testutil.TempDir(t)
	wt1 := filepath.Join(dir, "wt1")
	wt2 := filepath.Join(dir, "wt2")
	wt3 := filepath.Join(dir, "wt3")
	fixtureAddWorktree(t, repo, wt1, "task/example-1")
	fixtureAddWorktree(t, repo, wt2, "task/example-2")
	fixtureAddWorktree(t, repo, wt3, "task/example-3")

	wt1Paths := fixturePaths(t, openFixtureRepo(t, wt1))
	wt2Paths := fixturePaths(t, openFixtureRepo(t, wt2))
	// Corrupt wt2's HEAD so libgit2 still validates the worktree registration
	// (InvalidReason == "") while git.OpenCheckout(wt2) fails with HeadErr.
	testutil.WriteFile(t, filepath.Join(wt2Paths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))

	if _, err := checkouts(repo); err == nil || !strings.Contains(err.Error(), "non-branch") {
		t.Fatalf("expected checkouts(repo) to fail on corrupted wt2 HEAD, got %v", err)
	}

	// Selecting wt1 by absolute path, relative path, or symlink must succeed
	// without opening unrelated worktree wt2.
	relWt1, err := filepath.Rel(root, wt1)
	if err != nil {
		t.Fatal(err)
	}
	linkWt1 := filepath.Join(dir, "wt1-link")
	if err := os.Symlink(wt1, linkWt1); err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		name     string
		selected string
	}{
		{name: "absolute", selected: wt1},
		{name: "relative", selected: relWt1},
		{name: "symlink", selected: linkWt1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			entry, err := findCheckout(repo, root, "EXAMPLE", 1, tc.selected, nil)
			if err != nil {
				t.Fatalf("findCheckout(%s) failed: %v", tc.name, err)
			}
			if entry.Paths != wt1Paths || entry.Head.Branch != "refs/heads/task/example-1" || entry.Head.ID != base {
				t.Fatalf("findCheckout(%s) = %+v, want Paths=%+v", tc.name, entry, wt1Paths)
			}
		})
	}

	// Selecting the corrupted worktree itself still opens it and reports HeadErr.
	if _, err := findCheckout(repo, root, "EXAMPLE", 2, wt2, nil); err == nil || !strings.Contains(err.Error(), "non-branch") {
		t.Fatalf("expected HeadErr when selecting wt2 directly, got %v", err)
	}

	// From a linked worktree, selecting wt1 must not even open primary when
	// primary's HEAD is corrupted.
	primaryPaths := fixturePaths(t, repo)
	testutil.WriteFile(t, filepath.Join(primaryPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
	linkedRepo := openFixtureRepo(t, wt3)
	entry, err := findCheckout(linkedRepo, wt3, "EXAMPLE", 1, wt1, nil)
	if err != nil {
		t.Fatalf("findCheckout from linked worktree failed: %v", err)
	}
	if entry.Paths != wt1Paths || entry.Head.Branch != "refs/heads/task/example-1" {
		t.Fatalf("findCheckout from linked worktree = %+v, want Paths=%+v", entry, wt1Paths)
	}
}

func TestFindCheckoutSelectedPreservesErrorsAndPrimarySelection(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	base := fixtureRevision(t, repo, mainRef)
	for _, branch := range []string{"task/example-1", "task/example-1-alt", "task/example-1-det", "task/example-1-inv", "task/example-2"} {
		gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	}
	dir := testutil.TempDir(t)
	wt1 := filepath.Join(dir, "wt1")
	wtAlt := filepath.Join(dir, "wt-alt")
	wt2 := filepath.Join(dir, "wt2")
	wtDetached := filepath.Join(dir, "wt-detached")
	wtInvalid := filepath.Join(dir, "wt-invalid")
	fixtureAddWorktree(t, repo, wt1, "task/example-1")
	fixtureAddWorktree(t, repo, wtAlt, "task/example-1-alt")
	fixtureAddWorktree(t, repo, wt2, "task/example-2")
	fixtureAddWorktree(t, repo, wtDetached, "task/example-1-det")
	fixtureAddWorktree(t, repo, wtInvalid, "task/example-1-inv")

	// Detach HEAD in wtDetached.
	wtDetachedPaths := fixturePaths(t, openFixtureRepo(t, wtDetached))
	testutil.WriteFile(t, filepath.Join(wtDetachedPaths.GitDir, "HEAD"), []byte(base.String()+"\n"))

	// Invalidate wtInvalid so git_worktree_validate reports InvalidReason != ""
	// while keeping the directory present on disk for --worktree resolution.
	wtInvalidPaths := fixturePaths(t, openFixtureRepo(t, wtInvalid))
	if err := os.Remove(filepath.Join(wtInvalidPaths.GitDir, "commondir")); err != nil {
		t.Fatal(err)
	}

	// Missing path returns os.ErrNotExist.
	if _, err := findCheckout(repo, root, "EXAMPLE", 1, filepath.Join(dir, "missing"), nil); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("missing path error = %v, want os.ErrNotExist", err)
	}

	// Ambiguous without --worktree, disambiguated with --worktree.
	if _, err := findCheckout(repo, root, "EXAMPLE", 1, "", nil); err == nil || !strings.Contains(err.Error(), "multiple checkouts for EXAMPLE-1") {
		t.Fatalf("ambiguous error = %v, want multiple checkouts", err)
	}
	entry, err := findCheckout(repo, root, "EXAMPLE", 1, wtAlt, nil)
	if err != nil || entry.Paths.WorkDir != wtAlt || entry.Head.Branch != "refs/heads/task/example-1-alt" {
		t.Fatalf("disambiguated findCheckout = (%+v, %v), want %s", entry, err, wtAlt)
	}

	// Unregistered dir, subdirectory, wrong branch, detached HEAD, invalid worktree,
	// and primary on wrong branch all preserve the exact diagnostic.
	unrelated := filepath.Join(dir, "unrelated")
	if err := os.Mkdir(unrelated, 0755); err != nil {
		t.Fatal(err)
	}
	subdir := filepath.Join(wt1, "nested")
	if err := os.Mkdir(subdir, 0755); err != nil {
		t.Fatal(err)
	}
	linkedRepo := openFixtureRepo(t, wt2)
	for _, tc := range []struct {
		name     string
		handle   *git.Repository
		cwd      string
		selected string
	}{
		{name: "unrelated-dir", handle: repo, cwd: root, selected: unrelated},
		{name: "subdirectory", handle: repo, cwd: root, selected: subdir},
		{name: "wrong-branch", handle: repo, cwd: root, selected: wt2},
		{name: "detached-head", handle: repo, cwd: root, selected: wtDetached},
		{name: "invalid-worktree", handle: repo, cwd: root, selected: wtInvalid},
		{name: "primary-wrong-branch-from-primary", handle: repo, cwd: root, selected: root},
		{name: "primary-wrong-branch-from-linked", handle: linkedRepo, cwd: wt2, selected: root},
	} {
		t.Run(tc.name, func(t *testing.T) {
			want := tc.selected + " is not a registered EXAMPLE-1 checkout"
			_, err := findCheckout(tc.handle, tc.cwd, "EXAMPLE", 1, tc.selected, nil)
			if err == nil || err.Error() != want {
				t.Fatalf("error = %v, want %q", err, want)
			}
		})
	}

	// Primary checkout on a task branch can be selected both from primary and from a linked worktree.
	gittest.PublishRef(t, repo, "refs/heads/task/example-3", base, git.ID{})
	fixtureSwitchBranch(t, repo, "task/example-3")
	for _, tc := range []struct {
		name   string
		handle *git.Repository
		cwd    string
	}{
		{name: "from-primary", handle: repo, cwd: root},
		{name: "from-linked", handle: linkedRepo, cwd: wt2},
	} {
		t.Run("select-primary-"+tc.name, func(t *testing.T) {
			got, err := findCheckout(tc.handle, tc.cwd, "EXAMPLE", 3, root, nil)
			if err != nil {
				t.Fatalf("select primary %s failed: %v", tc.name, err)
			}
			if got.Name != "" || got.Paths.WorkDir != root || got.Head.Branch != "refs/heads/task/example-3" {
				t.Fatalf("select primary %s = %+v, want primary at %s", tc.name, got, root)
			}
		})
	}
}

func TestWorktreeCheckoutsAndFreshCheckoutsPrimaryLayouts(t *testing.T) {
	t.Parallel()

	t.Run("ordinary-primary-switch-and-linked-caller", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		base := fixtureRevision(t, repo, mainRef)
		for _, branch := range []string{"task/example-1", "task/example-2"} {
			gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
		}
		dir := testutil.TempDir(t)
		wt1 := filepath.Join(dir, "wt1")
		fixtureAddWorktree(t, repo, wt1, "task/example-1")
		linked := openFixtureRepo(t, wt1)

		fromPrimary, err := checkouts(repo)
		if err != nil {
			t.Fatal(err)
		}
		fromLinked, err := checkouts(linked)
		if err != nil {
			t.Fatal(err)
		}
		if len(fromPrimary) != 2 || len(fromLinked) != 2 {
			t.Fatalf("unexpected checkout counts: primary=%d linked=%d", len(fromPrimary), len(fromLinked))
		}
		for i := range fromPrimary {
			if fromPrimary[i] != fromLinked[i] {
				t.Fatalf("checkout[%d] mismatch: fromPrimary=%+v, fromLinked=%+v", i, fromPrimary[i], fromLinked[i])
			}
		}

		// freshCheckouts invoked from a linked worktree must also reuse cached
		// primary and detect primary branch switches.
		pass := &cleanupPass{
			repo:          linked,
			prefix:        "EXAMPLE",
			defaultTarget: "main",
			apply:         true,
			now:           func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) },
		}
		defer pass.close()
		initial, err := pass.freshCheckouts()
		if err != nil {
			t.Fatal(err)
		}
		if len(initial) != 2 || pass.checkoutOpens != 2 {
			t.Fatalf("initial = (%d entries, %d opens), want (2, 2)", len(initial), pass.checkoutOpens)
		}
		if _, err := pass.freshCheckouts(); err != nil {
			t.Fatal(err)
		}
		if pass.checkoutOpens != 2 {
			t.Fatalf("cached freshCheckouts opens = %d, want 2", pass.checkoutOpens)
		}
		fixtureSwitchBranch(t, openFixtureRepo(t, root), "task/example-2")
		afterSwitch, err := pass.freshCheckouts()
		if err != nil {
			t.Fatal(err)
		}
		if pass.checkoutOpens != 3 {
			t.Fatalf("after primary switch opens = %d, want 3", pass.checkoutOpens)
		}
		if afterSwitch[0].Head.Branch != "refs/heads/task/example-2" {
			t.Fatalf("primary branch after switch = %q, want refs/heads/task/example-2", afterSwitch[0].Head.Branch)
		}
	})

	t.Run("bare-in-dot-git-ignores-bare-head", func(t *testing.T) {
		t.Parallel()
		container := testutil.TempDir(t)
		bare, err := git.Init(filepath.Join(container, ".git"), "", true)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(bare.Close)
		setFixtureConfig(t, bare, "user.name", "Test User")
		setFixtureConfig(t, bare, "user.email", "test@example.invalid")
		who, err := bare.Signatures()
		if err != nil {
			t.Fatal(err)
		}
		blob, err := bare.WriteBlob([]byte("hello\n"))
		if err != nil {
			t.Fatal(err)
		}
		tree, err := bare.WriteTree([]git.TreeEntry{{Name: "README.md", ID: blob, Mode: 0100644}})
		if err != nil {
			t.Fatal(err)
		}
		first, err := bare.WriteCommit(tree, nil, who.Author, who.Committer, "initial\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, bare, mainRef, first, git.ID{})
		gittest.PublishRef(t, bare, "refs/heads/task/example-1", first, git.ID{})

		mainDir := filepath.Join(container, "main")
		taskDir := filepath.Join(container, "task-1")
		fixtureAddWorktree(t, bare, mainDir, "main")
		fixtureAddWorktree(t, bare, taskDir, "task/example-1")

		// Even if the bare repository's HEAD points to a non-branch ref,
		// checkouts, freshCheckouts, and findCheckout must ignore bare HEAD.
		testutil.WriteFile(t, filepath.Join(container, ".git", "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))

		linked := openFixtureRepo(t, mainDir)
		entries, err := checkouts(linked)
		if err != nil {
			t.Fatalf("checkouts(linked) failed: %v", err)
		}
		if len(entries) != 2 {
			t.Fatalf("len(checkouts) = %d, want 2", len(entries))
		}
		bareEntries, err := checkouts(bare)
		if err != nil {
			t.Fatalf("checkouts(bare) failed: %v", err)
		}
		if len(bareEntries) != 2 {
			t.Fatalf("len(bare checkouts) = %d, want 2", len(bareEntries))
		}

		pass := &cleanupPass{
			repo:          linked,
			prefix:        "EXAMPLE",
			defaultTarget: "main",
			apply:         true,
			now:           func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) },
		}
		defer pass.close()
		fresh, err := pass.freshCheckouts()
		if err != nil {
			t.Fatalf("freshCheckouts failed: %v", err)
		}
		if len(fresh) != 2 || pass.checkoutOpens != 2 {
			t.Fatalf("freshCheckouts = (%d entries, %d opens), want (2, 2)", len(fresh), pass.checkoutOpens)
		}
		if _, err := pass.freshCheckouts(); err != nil {
			t.Fatalf("second freshCheckouts failed: %v", err)
		}
		if pass.checkoutOpens != 2 {
			t.Fatalf("cached bare freshCheckouts opens = %d, want 2", pass.checkoutOpens)
		}

		found, err := findCheckout(linked, mainDir, "EXAMPLE", 1, taskDir, nil)
		if err != nil || found.Paths.WorkDir != taskDir || found.Head.Branch != "refs/heads/task/example-1" {
			t.Fatalf("findCheckout in bare-in-.git = (%+v, %v), want %s", found, err, taskDir)
		}
		unrelated := filepath.Join(container, "not-a-worktree")
		if err := os.Mkdir(unrelated, 0755); err != nil {
			t.Fatal(err)
		}
		wantErr := unrelated + " is not a registered EXAMPLE-1 checkout"
		if _, err := findCheckout(linked, mainDir, "EXAMPLE", 1, unrelated, nil); err == nil || err.Error() != wantErr {
			t.Fatalf("unrelated findCheckout error = %v, want %q", err, wantErr)
		}
	})
}

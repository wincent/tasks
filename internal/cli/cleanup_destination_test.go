package cli

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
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
			content := string(testutil.ReadFile(t, path))
			testutil.WriteFile(t, path, []byte(strings.Replace(content, "Status: open\n", "Status: open\nTopic: "+branch+"\n", 1)))
			commitFixtureFiles(t, filepath.Dir(path), "record a dependent topic", filepath.Base(path))

			if dirty {
				testutil.WriteFile(t, path, []byte(content))
			}

			dir := testutil.TempDir(t)
			checkout := filepath.Join(dir, "task")
			fixtureAddBranchWorktree(t, repo, branch, checkout, "main")
			commitImplementation(t, checkout, ".gitignore", "ignored.txt\n")
			ignored := filepath.Join(checkout, "ignored.txt")
			testutil.WriteFile(t, ignored, []byte("preserve me\n"))
			out, diagnostic, err := invoke(root, "", "merge", "1")
			if err != nil || !strings.Contains(out, "merged into local main") ||
				!strings.Contains(diagnostic, "recorded destination for EXAMPLE-2") {
				t.Fatalf("merge: %v\n%s\n%s", err, out, diagnostic)
			}
			if got := string(testutil.ReadFile(t, ignored)); got != "preserve me\n" {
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
			gittest.PublishRef(t, repo, "refs/heads/after", fixtureRevision(t, repo, mainRef), git.ID{})
			tip := commitImplementation(t, root, "feature.txt", "task work\n")
			gittest.PublishRef(t, repo, "refs/heads/before", tip, git.ID{})
			gittest.PublishRef(t, repo, refName, tip, git.ID{})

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
			target, err := cleanupDestination(repo, "EXAMPLE", 1)
			if err != nil || target.destination != "before" {
				t.Fatalf("expected old topic, got %q: %v", target.destination, err)
			}

			// Direct Git commits do not honor the task lock.
			testutil.WriteFile(t, ticket, []byte(strings.Replace(string(testutil.ReadFile(t, ticket)), "Topic: before\n", "Topic: after\n", 1)))
			commitFixtureFiles(t, filepath.Dir(ticket), "retarget task", filepath.Base(ticket))
			if removal == "worktree" {
				err = cleanMergedWithPreview(repo, entry, root, "EXAMPLE", target, true, nil)
			} else {
				err = cleanMergedBranch(repo, refName, ref, nil, "EXAMPLE", target, true, nil)
			}
			var changed *git.ChangedError
			if !errors.As(err, &changed) || changed.Name != store.Branch || changed.Expected != target.metadata {
				t.Errorf("expected rejection of stale metadata, got %v", err)
			}
			if actual, err := repo.Reference(refName); err != nil || actual != ref {
				t.Errorf("branch changed: %+v, %v", actual, err)
			}
			if removal == "worktree" {
				if got := string(testutil.ReadFile(t, filepath.Join(entry.Paths.WorkDir, "feature.txt"))); got != "task work\n" {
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
	content := string(testutil.ReadFile(t, path))
	testutil.WriteFile(t, path, []byte(strings.Replace(content, "Status: open\n", "Status: open\nTopic: "+branch+"\n", 1)))
	gittest.PublishRef(t, repo, "refs/heads/"+branch, fixtureRevision(t, repo, mainRef), git.ID{})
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
	content := string(testutil.ReadFile(t, childPath))
	testutil.WriteFile(t, childPath, []byte(strings.Replace(content, "Status: open\n", "Status: open\nTopic: "+protected+"\n", 1)))
	commitFixtureFiles(t, filepath.Dir(childPath), "record protected destination", filepath.Base(childPath))

	base := fixtureRevision(t, repo, mainRef)
	for _, branch := range []string{protected, removableA, removableB} {
		gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	}
	fixtureCreateAndSwitchBranch(t, repo, unmerged, "HEAD")
	commitImplementation(t, root, "unmerged.txt", "pending work\n")
	fixtureSwitchBranch(t, repo, "main")

	worktreeDir := testutil.TempDir(t)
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
	t.Run("preview", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		initial := fixtureRevision(t, repo, mainRef)
		gittest.PublishRef(t, repo, "refs/heads/topic", initial, git.ID{})

		pass := &cleanupPass{repo: repo, prefix: "EXAMPLE"}
		defer pass.close()

		gotMain, err := pass.tip("main", "main")
		if err != nil || gotMain != initial {
			t.Fatalf("initial main tip = %s, %v; want %s", gotMain, err, initial)
		}
		// Advance main after caching; preview mode returns the cached tip for
		// main while still resolving uncached destinations fresh.
		next := commitImplementation(t, root, "advanced.txt", "next\n")
		if next == initial {
			t.Fatal("commit did not advance main")
		}
		if cached, err := pass.tip("main", "main"); err != nil || cached != initial {
			t.Fatalf("cached main tip = %s, %v; want %s", cached, err, initial)
		}
		if gotTopic, err := pass.tip("topic", "main"); err != nil || gotTopic != initial {
			t.Fatalf("topic tip = %s, %v; want %s", gotTopic, err, initial)
		}
		if _, err := pass.tip("missing", "main"); err == nil {
			t.Fatal("expected error for missing destination")
		}
		gittest.PublishRef(t, repo, "refs/heads/missing", next, git.ID{})
		if _, err := pass.tip("missing", "main"); err == nil {
			t.Fatal("expected cached error for missing destination")
		}
	})

	t.Run("apply", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		initial := fixtureRevision(t, repo, mainRef)
		gittest.PublishRef(t, repo, "refs/heads/topic", initial, git.ID{})

		pass := &cleanupPass{repo: repo, prefix: "EXAMPLE", apply: true}
		defer pass.close()

		gotMain, err := pass.tip("main", "main")
		if err != nil || gotMain != initial {
			t.Fatalf("initial main tip = %s, %v; want %s", gotMain, err, initial)
		}
		// Apply mode must resolve destination tips fresh on every call so
		// concurrent advances, rewinds, or newly created branches are observed.
		next := commitImplementation(t, root, "advanced.txt", "next\n")
		if next == initial {
			t.Fatal("commit did not advance main")
		}
		if fresh, err := pass.tip("main", "main"); err != nil || fresh != next {
			t.Fatalf("fresh main tip after advance = %s, %v; want %s", fresh, err, next)
		}
		if _, err := pass.tip("missing", "main"); err == nil {
			t.Fatal("expected error for missing destination")
		}
		gittest.PublishRef(t, repo, "refs/heads/missing", next, git.ID{})
		if fresh, err := pass.tip("missing", "main"); err != nil || fresh != next {
			t.Fatalf("fresh missing tip after creation = %s, %v; want %s", fresh, err, next)
		}

		// Simulate a destination branch rewinding mid-pass between two candidates.
		gittest.PublishRef(t, repo, "refs/heads/topic", next, initial)
		gittest.PublishRef(t, repo, "refs/heads/task/example-1", next, git.ID{})
		gittest.PublishRef(t, repo, "refs/heads/task/example-2", next, git.ID{})
		meta := fixtureRevision(t, repo, store.Branch)
		target := cleanupTarget{destination: "topic", defaultTarget: "main", metadata: meta}

		if err := cleanMergedBranch(repo, "refs/heads/task/example-1", git.Reference{ID: next}, nil, "EXAMPLE", target, true, pass); err != nil {
			t.Fatalf("clean first merged branch: %v", err)
		}
		gittest.PublishRef(t, repo, "refs/heads/topic", initial, next)
		if fresh, err := pass.tip("topic", "main"); err != nil || fresh != initial {
			t.Fatalf("fresh topic tip after rewind = %s, %v; want %s", fresh, err, initial)
		}
		err = cleanMergedBranch(repo, "refs/heads/task/example-2", git.Reference{ID: next}, nil, "EXAMPLE", target, true, pass)
		if err == nil || !strings.Contains(err.Error(), "branch is not merged into local topic") {
			t.Fatalf("expected unmerged rejection after destination rewind, got %v", err)
		}
		if ref, err := repo.Reference("refs/heads/task/example-2"); err != nil || ref.ID != next {
			t.Fatalf("second branch should be preserved after rewind, got %+v, %v", ref, err)
		}
	})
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
				gittest.SetAssumeValid(t, openFixtureRepo(t, wt), "file.txt", true)
			},
			want: "assume-unchanged index entry",
		},
		{
			name: "skip-worktree",
			prep: func(t *testing.T, _ *git.Repository, wt string) {
				gittest.SetSkipWorktree(t, openFixtureRepo(t, wt), "file.txt", true)
			},
			want: "skip-worktree",
		},
		{
			name: "submodule",
			prep: func(t *testing.T, repo *git.Repository, wt string) {
				sub := fixtureRevision(t, repo, mainRef)
				gittest.EditIndex(t, openFixtureRepo(t, wt), git.TreeEdit{Path: "submod", ID: sub, Mode: 0160000})
				tip := commitFixtureFiles(t, wt, "add submodule")
				// Advance main to include the submodule commit so cleanup reaches index inspection.
				gittest.PublishRef(t, repo, mainRef, tip, sub)
			},
			want: "submodule",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			commitImplementation(t, root, "file.txt", "hello\n")
			const branch = "task/example-1"
			dir := testutil.TempDir(t)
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

func TestCleanupApplyCachesCommittedTopicsAndRechecksDirtyAndNewCommits(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)

	ticket1 := strings.TrimSpace(run(t, root, "create", "First", "--body", "Initial task"))
	ticket2 := strings.TrimSpace(run(t, root, "create", "Second", "--body", "Another task"))
	base := fixtureRevision(t, repo, mainRef)
	for _, branch := range []string{"task/example-1", "task/example-2", "task/example-3", "task/example-4"} {
		gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	}

	pass := &cleanupPass{repo: repo, prefix: "EXAMPLE", apply: true}
	defer pass.close()

	meta1 := fixtureRevision(t, repo, store.Branch)
	for _, branch := range []string{"refs/heads/task/example-1", "refs/heads/task/example-2"} {
		if err := pass.requireUnrecordedDestinationForApply(meta1, branch); err != nil {
			t.Fatalf("unexpected protection for %s: %v", branch, err)
		}
	}
	if pass.committedTopicScans != 1 {
		t.Fatalf("committedTopicScans = %d, want 1", pass.committedTopicScans)
	}

	// Uncommitted working-tree topic edit is detected immediately without rescanning committed trees.
	orig1 := string(testutil.ReadFile(t, ticket1))
	testutil.WriteFile(t, ticket1, []byte(strings.Replace(orig1, "Status: open\n", "Status: open\nTopic: task/example-3\n", 1)))
	if err := pass.requireUnrecordedDestinationForApply(meta1, "refs/heads/task/example-3"); err == nil || !strings.Contains(err.Error(), "recorded destination for EXAMPLE-1") {
		t.Fatalf("expected dirty working-tree topic protection, got %v", err)
	}
	if pass.committedTopicScans != 1 {
		t.Fatalf("committedTopicScans after dirty edit = %d, want 1", pass.committedTopicScans)
	}
	testutil.WriteFile(t, ticket1, []byte(orig1))

	// A new commit on refs/heads/tasks misses the OID-keyed cache and detects the newly recorded topic.
	orig2 := string(testutil.ReadFile(t, ticket2))
	testutil.WriteFile(t, ticket2, []byte(strings.Replace(orig2, "Status: open\n", "Status: open\nTopic: task/example-4\n", 1)))
	commitFixtureFiles(t, filepath.Dir(ticket2), "record destination during cleanup", filepath.Base(ticket2))
	meta2 := fixtureRevision(t, repo, store.Branch)
	if meta2 == meta1 {
		t.Fatal("commit did not advance tasks branch")
	}
	// Passing the stale pinned OID must fail rather than trusting a stale cache entry.
	if err := pass.requireUnrecordedDestinationForApply(meta1, "refs/heads/task/example-1"); err == nil || !strings.Contains(err.Error(), "metadata changed") {
		t.Fatalf("expected metadata changed error for stale OID, got %v", err)
	}
	if err := pass.requireUnrecordedDestinationForApply(meta2, "refs/heads/task/example-4"); err == nil || !strings.Contains(err.Error(), "recorded destination for EXAMPLE-2") {
		t.Fatalf("expected newly committed topic protection, got %v", err)
	}
	if pass.committedTopicScans != 2 {
		t.Fatalf("committedTopicScans after new commit = %d, want 2", pass.committedTopicScans)
	}
}

func TestCleanupApplyFreshCheckoutsReusesUnchangedAndDetectsMutations(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	base := fixtureRevision(t, repo, mainRef)
	for _, branch := range []string{"task/example-1", "task/example-2", "task/example-3"} {
		gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	}
	dir := testutil.TempDir(t)
	wt1 := filepath.Join(dir, "wt1")
	fixtureAddWorktree(t, repo, wt1, "task/example-1")

	pass := &cleanupPass{
		repo:   repo,
		prefix: "EXAMPLE",
		apply:  true,
		now:    func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) },
	}
	defer pass.close()

	initial, err := pass.checkouts()
	if err != nil {
		t.Fatal(err)
	}
	initialOpens := pass.checkoutOpens
	if initialOpens != len(initial) {
		t.Fatalf("initial checkoutOpens = %d, want %d", initialOpens, len(initial))
	}
	for _, entry := range initial {
		if entry.Head.ID == (git.ID{}) {
			t.Fatalf("initial checkout %s has zero Head.ID", entry.Paths.WorkDir)
		}
	}

	// Advancing a checked-out branch does not modify HEAD. Cache hits reuse
	// the checkout without reopening, preserve Head.Branch, and zero Head.ID
	// so callers cannot read a stale commit OID.
	if next := commitImplementation(t, root, "advance.txt", "next\n"); next == base {
		t.Fatal("commit did not advance main")
	}
	again, err := pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if len(again) != len(initial) {
		t.Fatalf("freshCheckouts len = %d, want %d", len(again), len(initial))
	}
	if pass.checkoutOpens != initialOpens {
		t.Fatalf("unchanged freshCheckouts opened %d checkouts, want 0", pass.checkoutOpens-initialOpens)
	}
	for i, entry := range again {
		if entry.Head.Branch != initial[i].Head.Branch {
			t.Fatalf("cached checkout %d Head.Branch = %q, want %q", i, entry.Head.Branch, initial[i].Head.Branch)
		}
		if entry.Head.ID != (git.ID{}) {
			t.Fatalf("cached checkout %d Head.ID = %s, want zero", i, entry.Head.ID)
		}
	}

	// Switching a worktree to another branch invalidates only that worktree's HEAD stat.
	fixtureSwitchBranch(t, openFixtureRepo(t, wt1), "task/example-2")
	afterSwitch, err := pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != initialOpens+1 {
		t.Fatalf("after switch checkoutOpens = %d, want %d", pass.checkoutOpens, initialOpens+1)
	}
	if err := checkBranchReservations(afterSwitch, "refs/heads/task/example-2"); err == nil || !strings.Contains(err.Error(), "still checked out") {
		t.Fatalf("expected reservation on switched branch, got %v", err)
	}

	// Adding a brand-new worktree opens only the newly registered worktree.
	wt2 := filepath.Join(dir, "wt2")
	fixtureAddWorktree(t, repo, wt2, "task/example-3")
	afterAdd, err := pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != initialOpens+2 {
		t.Fatalf("after add checkoutOpens = %d, want %d", pass.checkoutOpens, initialOpens+2)
	}
	if err := checkBranchReservations(afterAdd, "refs/heads/task/example-3"); err == nil || !strings.Contains(err.Error(), "still checked out") {
		t.Fatalf("expected reservation on newly added worktree, got %v", err)
	}
}

func TestCleanupApplyFreshCheckoutsRacyStatGuard(t *testing.T) {
	t.Parallel()
	repo, _ := fixture(t)
	base := fixtureRevision(t, repo, mainRef)
	for _, branch := range []string{"task/example-1", "task/example-2", "task/example-3", "task/example-4"} {
		gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	}
	fixtureSwitchBranch(t, repo, "task/example-3")
	dir := testutil.TempDir(t)
	wt1 := filepath.Join(dir, "wt1")
	fixtureAddWorktree(t, repo, wt1, "task/example-1")

	primaryHeadPath := filepath.Join(fixturePaths(t, repo).GitDir, "HEAD")
	wt1HeadPath := filepath.Join(fixturePaths(t, openFixtureRepo(t, wt1)).GitDir, "HEAD")
	primaryHeadInfo, err := os.Lstat(primaryHeadPath)
	if err != nil {
		t.Fatal(err)
	}
	wt1HeadInfo, err := os.Lstat(wt1HeadPath)
	if err != nil {
		t.Fatal(err)
	}
	earliest := primaryHeadInfo.ModTime()
	if wt1HeadInfo.ModTime().Before(earliest) {
		earliest = wt1HeadInfo.ModTime()
	}

	now := earliest
	pass := &cleanupPass{
		repo:   repo,
		prefix: "EXAMPLE",
		apply:  true,
		now:    func() time.Time { return now },
	}
	defer pass.close()

	// Initial call inside the racy window opens both checkouts without caching
	// either HEAD stat.
	entries, err := pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 2 || pass.checkoutOpens != 2 || pass.primaryCache != nil || len(pass.linkedCache) != 0 {
		t.Fatalf("racy initial: entries=%d opens=%d primaryCache=%v linkedCache=%d, want 2/2/nil/0", len(entries), pass.checkoutOpens, pass.primaryCache, len(pass.linkedCache))
	}

	// At the exact boundary (age == RacyStatMargin): still must re-open both.
	now = earliest.Add(state.RacyStatMargin)
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 2 || pass.checkoutOpens != 4 || pass.primaryCache != nil || len(pass.linkedCache) != 0 {
		t.Fatalf("boundary call: entries=%d opens=%d primaryCache=%v linkedCache=%d, want 2/4/nil/0", len(entries), pass.checkoutOpens, pass.primaryCache, len(pass.linkedCache))
	}

	// Same-inode, equal-length in-place HEAD updates while unsettled must be
	// observed immediately and remain uncached.
	wt1Head2 := []byte("ref: refs/heads/task/example-2\n")
	if int64(len(wt1Head2)) != wt1HeadInfo.Size() {
		t.Fatalf("linked HEAD size mismatch: %d vs %d", len(wt1Head2), wt1HeadInfo.Size())
	}
	if err := os.WriteFile(wt1HeadPath, wt1Head2, 0644); err != nil {
		t.Fatal(err)
	}
	editedWt1Info, err := os.Lstat(wt1HeadPath)
	if err != nil {
		t.Fatal(err)
	}
	if !os.SameFile(wt1HeadInfo, editedWt1Info) || wt1HeadInfo.Size() != editedWt1Info.Size() {
		t.Fatalf("expected same-inode same-size linked HEAD edit")
	}
	now = editedWt1Info.ModTime().Add(state.RacyStatMargin / 2)
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if entries[1].Head.Branch != "refs/heads/task/example-2" || len(pass.linkedCache) != 0 {
		t.Fatalf("racy linked edit: branch=%q linkedCache=%d, want task/example-2 and 0", entries[1].Head.Branch, len(pass.linkedCache))
	}

	// Backdating mtime via os.Chtimes leaves ctime fresh; ctime must block caching.
	beforeChtimes := time.Now()
	past := editedWt1Info.ModTime().Add(-time.Hour)
	for _, p := range []string{primaryHeadPath, wt1HeadPath} {
		if err := os.Chtimes(p, past, past); err != nil {
			t.Fatal(err)
		}
	}
	now = beforeChtimes
	opensBefore := pass.checkoutOpens
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+2 || pass.primaryCache != nil || len(pass.linkedCache) != 0 {
		t.Fatalf("after chtimes with fresh ctime: opens=%d primaryCache=%v linkedCache=%d, want +2/nil/0", pass.checkoutOpens-opensBefore, pass.primaryCache, len(pass.linkedCache))
	}

	// Once strictly past RacyStatMargin, one freshCheckouts caches both primary
	// and linked checkouts, and steady-state calls open zero checkouts.
	settledNow := time.Now().Add(time.Hour)
	now = settledNow
	opensBefore = pass.checkoutOpens
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+2 || pass.primaryCache == nil || len(pass.linkedCache) != 1 {
		t.Fatalf("after settling: opens=%d primaryCache=%v linkedCache=%d, want +2/non-nil/1", pass.checkoutOpens-opensBefore, pass.primaryCache, len(pass.linkedCache))
	}
	settledOpens := pass.checkoutOpens
	for range 4 {
		entries, err = pass.freshCheckouts()
		if err != nil {
			t.Fatal(err)
		}
		if entries[0].Head.Branch != "refs/heads/task/example-3" || entries[1].Head.Branch != "refs/heads/task/example-2" {
			t.Fatalf("steady branches = (%q, %q)", entries[0].Head.Branch, entries[1].Head.Branch)
		}
	}
	if pass.checkoutOpens != settledOpens {
		t.Fatalf("steady-state opened %d checkouts, want 0", pass.checkoutOpens-settledOpens)
	}

	// Stepping the clock back into the racy window refuses cached hits even
	// though SameVersion matches, re-opens both, and evicts both caches.
	now = beforeChtimes
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != settledOpens+2 || pass.primaryCache != nil || len(pass.linkedCache) != 0 {
		t.Fatalf("after backward clock: opens=%d primaryCache=%v linkedCache=%d, want +2/nil/0", pass.checkoutOpens-settledOpens, pass.primaryCache, len(pass.linkedCache))
	}

	// Re-settle both, then make only primary HEAD unsettled via same-size edit
	// + racy mtime: linked worktree still hits cache while primary misses and
	// stays uncached until settled.
	now = settledNow
	if _, err := pass.freshCheckouts(); err != nil {
		t.Fatal(err)
	}
	if pass.primaryCache == nil || len(pass.linkedCache) != 1 {
		t.Fatalf("after re-settle: primaryCache=%v linkedCache=%d", pass.primaryCache, len(pass.linkedCache))
	}
	primaryHead4 := []byte("ref: refs/heads/task/example-4\n")
	if int64(len(primaryHead4)) != primaryHeadInfo.Size() {
		t.Fatalf("primary HEAD size mismatch: %d vs %d", len(primaryHead4), primaryHeadInfo.Size())
	}
	if err := os.WriteFile(primaryHeadPath, primaryHead4, 0644); err != nil {
		t.Fatal(err)
	}
	racyPrimaryTime := settledNow.Add(-state.RacyStatMargin / 2)
	if err := os.Chtimes(primaryHeadPath, racyPrimaryTime, racyPrimaryTime); err != nil {
		t.Fatal(err)
	}
	opensBefore = pass.checkoutOpens
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+1 || pass.primaryCache != nil || len(pass.linkedCache) != 1 || entries[0].Head.Branch != "refs/heads/task/example-4" {
		t.Fatalf("racy primary edit: opens=%d primaryCache=%v linkedCache=%d branch=%q, want +1/nil/1/task/example-4", pass.checkoutOpens-opensBefore, pass.primaryCache, len(pass.linkedCache), entries[0].Head.Branch)
	}
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+2 || pass.primaryCache != nil || len(pass.linkedCache) != 1 {
		t.Fatalf("second racy primary call: opens=%d primaryCache=%v linkedCache=%d, want +2/nil/1", pass.checkoutOpens-opensBefore, pass.primaryCache, len(pass.linkedCache))
	}
	now = settledNow.Add(time.Second)
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+3 || pass.primaryCache == nil || len(pass.linkedCache) != 1 {
		t.Fatalf("settled primary call: opens=%d primaryCache=%v linkedCache=%d, want +3/non-nil/1", pass.checkoutOpens-opensBefore, pass.primaryCache, len(pass.linkedCache))
	}
	if _, err := pass.freshCheckouts(); err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+3 {
		t.Fatalf("post-settle steady primary call opened %d, want 0", pass.checkoutOpens-(opensBefore+3))
	}

	// Now make only linked HEAD unsettled while primary remains settled.
	wt1Head1 := []byte("ref: refs/heads/task/example-1\n")
	if err := os.WriteFile(wt1HeadPath, wt1Head1, 0644); err != nil {
		t.Fatal(err)
	}
	racyLinkedTime := now.Add(-state.RacyStatMargin / 2)
	if err := os.Chtimes(wt1HeadPath, racyLinkedTime, racyLinkedTime); err != nil {
		t.Fatal(err)
	}
	opensBefore = pass.checkoutOpens
	entries, err = pass.freshCheckouts()
	if err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+1 || pass.primaryCache == nil || len(pass.linkedCache) != 0 || entries[1].Head.Branch != "refs/heads/task/example-1" {
		t.Fatalf("racy linked edit: opens=%d primaryCache=%v linkedCache=%d branch=%q, want +1/non-nil/0/task/example-1", pass.checkoutOpens-opensBefore, pass.primaryCache, len(pass.linkedCache), entries[1].Head.Branch)
	}
	if _, err := pass.freshCheckouts(); err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+2 || len(pass.linkedCache) != 0 {
		t.Fatalf("second racy linked call: opens=%d linkedCache=%d, want +2/0", pass.checkoutOpens-opensBefore, len(pass.linkedCache))
	}
	now = now.Add(time.Second)
	if _, err := pass.freshCheckouts(); err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+3 || len(pass.linkedCache) != 1 {
		t.Fatalf("settled linked call: opens=%d linkedCache=%d, want +3/1", pass.checkoutOpens-opensBefore, len(pass.linkedCache))
	}
	if _, err := pass.freshCheckouts(); err != nil {
		t.Fatal(err)
	}
	if pass.checkoutOpens != opensBefore+3 {
		t.Fatalf("post-settle steady linked call opened %d, want 0", pass.checkoutOpens-(opensBefore+3))
	}
}

func TestCleanupUncheckedOutDestinationIsolation(t *testing.T) {
	t.Parallel()
	const topic = "release/delivery"
	const taskBranch = "task/example-1"

	setupSquashedUncheckedOut := func(t *testing.T) (*git.Repository, string, string) {
		t.Helper()
		repo, root := fixture(t)
		base := fixtureRevision(t, repo, mainRef)
		run(t, root, "create", "Deliver", "--topic", topic, "--body", "Squashed onto unchecked-out topic.")
		gittest.PublishRef(t, repo, "refs/heads/"+topic, base, git.ID{})
		dir := testutil.TempDir(t)
		wt := filepath.Join(dir, "task")
		fixtureAddBranchWorktree(t, repo, taskBranch, wt, topic)
		impl := commitImplementation(t, wt, "delivery.txt", "done\n")
		tree := fixtureRootTree(t, repo, impl)
		who, err := repo.Signatures()
		if err != nil {
			t.Fatal(err)
		}
		squashed, err := repo.WriteCommit(tree, []git.ID{base}, who.Author, who.Committer, "squash delivery\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, "refs/heads/"+topic, squashed, base)
		return repo, root, wt
	}

	t.Run("onbranch-policy-blocks-cleanup", func(t *testing.T) {
		t.Parallel()
		repo, root, wt := setupSquashedUncheckedOut(t)
		common := filepath.Join(root, ".git")
		testutil.WriteFile(t, filepath.Join(common, "topic-policy"), []byte("[merge]\n\trenames = false\n"))
		setFixtureConfig(t, repo, "includeIf.onbranch:release/.path", "topic-policy")

		for _, args := range [][]string{{"cleanup"}, {"cleanup", "--apply"}} {
			out := run(t, root, args...)
			for _, want := range []string{
				"Keep " + wt + ": unsupported cleanup merge policy: merge.renames",
				"Keep branch " + taskBranch + ": unsupported cleanup merge policy: merge.renames",
			} {
				if !strings.Contains(out, want+"\n") {
					t.Fatalf("%v missing %q in:\n%s", args, want, out)
				}
			}
		}
		if !fixtureHasBranch(t, repo, taskBranch) {
			t.Fatalf("%s should be preserved when destination onbranch policy is unsupported", taskBranch)
		}
	})

	t.Run("caller-worktree-config-does-not-block-cleanup", func(t *testing.T) {
		t.Parallel()
		for _, linked := range []bool{false, true} {
			name := "main-checkout"
			if linked {
				name = "linked-worktree"
			}
			t.Run(name, func(t *testing.T) {
				t.Parallel()
				repo, root, wt := setupSquashedUncheckedOut(t)
				setFixtureConfig(t, repo, "extensions.worktreeConfig", "true")
				callerDir := root
				if linked {
					dir := testutil.TempDir(t)
					callerDir = filepath.Join(dir, "caller")
					fixtureAddBranchWorktree(t, repo, "caller-branch", callerDir, "main")
				}
				writeFixtureWorktreeConfig(t, callerDir, "[merge]\n\trenames = false\n[branch \""+topic+"\"]\n\tmergeoptions = --no-ff\n")

				preview := run(t, callerDir, "cleanup")
				for _, want := range []string{"Would remove " + wt, "Would remove branch " + taskBranch} {
					if !strings.Contains(preview, want+"\n") {
						t.Fatalf("preview missing %q in:\n%s", want, preview)
					}
				}
				applied := run(t, callerDir, "cleanup", "--apply")
				for _, want := range []string{"Removed " + wt, "Removed branch " + taskBranch} {
					if !strings.Contains(applied, want+"\n") {
						t.Fatalf("apply missing %q in:\n%s", want, applied)
					}
				}
				if fixtureHasBranch(t, repo, taskBranch) {
					t.Fatalf("%s should have been removed", taskBranch)
				}
			})
		}
	})

	t.Run("caller-workdir-gitattributes-does-not-block-cleanup", func(t *testing.T) {
		t.Parallel()
		repo, root, wt := setupSquashedUncheckedOut(t)
		// Commit .gitattributes on main (caller's branch/index) AND write an
		// uncommitted .gitattributes in caller's working directory.
		commitImplementation(t, root, ".gitattributes", "delivery.txt merge=custom\n")
		testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("* merge=union\n"))

		preview := run(t, root, "cleanup")
		for _, want := range []string{"Would remove " + wt, "Would remove branch " + taskBranch} {
			if !strings.Contains(preview, want+"\n") {
				t.Fatalf("preview missing %q in:\n%s", want, preview)
			}
		}
		applied := run(t, root, "cleanup", "--apply")
		for _, want := range []string{"Removed " + wt, "Removed branch " + taskBranch} {
			if !strings.Contains(applied, want+"\n") {
				t.Fatalf("apply missing %q in:\n%s", want, applied)
			}
		}
		if fixtureHasBranch(t, repo, taskBranch) {
			t.Fatalf("%s should have been removed", taskBranch)
		}
	})
}

func TestDestinationChangesAndRequireCleanAuditErrors(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	commitImplementation(t, root, "file.txt", "hello\n")

	// Clean repository passes both requireClean and destinationChanges.
	if err := requireClean(repo); err != nil {
		t.Fatalf("clean requireClean: %v", err)
	}
	if staged, err := destinationChanges(repo, destination("main")); err != nil || staged {
		t.Fatalf("clean destinationChanges = %v, %v; want false, nil", staged, err)
	}

	// Staged-only change is permitted by destinationChanges (returning staged=true)
	// and rejected by requireClean.
	testutil.WriteFile(t, filepath.Join(root, "staged.txt"), []byte("staged\n"))
	gittest.StageFiles(t, repo, "staged.txt")
	if staged, err := destinationChanges(repo, destination("main")); err != nil || !staged {
		t.Fatalf("staged destinationChanges = %v, %v; want true, nil", staged, err)
	}
	if err := requireClean(repo); err == nil || !strings.Contains(err.Error(), "worktree is dirty:") {
		t.Fatalf("staged requireClean = %v, want dirty error", err)
	}
	gittest.EditIndex(t, repo, git.TreeEdit{Path: "staged.txt"})
	if err := os.Remove(filepath.Join(root, "staged.txt")); err != nil {
		t.Fatal(err)
	}

	// Assume-unchanged entry is rejected with its exact path by both helpers.
	gittest.SetAssumeValid(t, repo, "file.txt", true)
	if err := requireClean(repo); err == nil || !strings.Contains(err.Error(), `assume-unchanged index entry "file.txt"`) {
		t.Fatalf("assume-unchanged requireClean = %v", err)
	}
	if _, err := destinationChanges(repo, destination("main")); err == nil || !strings.Contains(err.Error(), `assume-unchanged index entry "file.txt"`) {
		t.Fatalf("assume-unchanged destinationChanges = %v", err)
	}
	gittest.SetAssumeValid(t, repo, "file.txt", false)

	// In-progress merge is rejected by both helpers.
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	tip := fixtureRevision(t, repo, mainRef)
	mergeHead := filepath.Join(paths.GitDir, "MERGE_HEAD")
	testutil.WriteFile(t, mergeHead, []byte(tip.String()+"\n"))
	if err := requireClean(repo); err == nil || !strings.Contains(err.Error(), "MERGE_HEAD") {
		t.Fatalf("MERGE_HEAD requireClean = %v", err)
	}
	if _, err := destinationChanges(repo, destination("main")); err == nil || !strings.Contains(err.Error(), "MERGE_HEAD") {
		t.Fatalf("MERGE_HEAD destinationChanges = %v", err)
	}
}

func TestCleanupPreviewBatchesCleanlinessAndMatchesApply(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	base := fixtureRevision(t, repo, mainRef)

	// Create tasks 1..9 in the shared tasks checkout.
	paths := make(map[int]string)
	for i := 1; i <= 9; i++ {
		args := []string{"create", fmt.Sprintf("Task %d", i), "--body", fmt.Sprintf("Body %d", i)}
		if i == 3 {
			args = append(args, "--topic", "release/topic")
		}
		paths[i] = strings.TrimSpace(run(t, root, args...))
	}
	tasksDir := filepath.Dir(paths[1])

	// Also add a committed ticket in archive/1000 so cleanup spans multiple archive buckets.
	bucket1000 := filepath.Join(tasksDir, "archive", "1000")
	if err := os.MkdirAll(bucket1000, 0755); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(bucket1000, "EXAMPLE-1001 Bucket.md"), []byte("# EXAMPLE-1001: Bucket\n\nStatus: merged\n\n## Description\n\nArchived in 1000.\n"))
	commitFixtureFiles(t, tasksDir, "add archived bucket 1000 ticket", "archive/1000/EXAMPLE-1001 Bucket.md")

	// Archive task 2 into archive/0 (mark merged first).
	testutil.WriteFile(t, paths[2], []byte(strings.Replace(string(testutil.ReadFile(t, paths[2])), "Status: open\n", "Status: merged\n", 1)))
	commitFixtureFiles(t, tasksDir, "mark task 2 merged", filepath.Base(paths[2]))
	run(t, root, "archive", "2")

	// Topic branch for task 3 (same tip as main so task 3 is merged into release/topic).
	gittest.PublishRef(t, repo, "refs/heads/release/topic", base, git.ID{})

	// Introduce distinct per-ticket states in the tasks checkout:
	// 1: clean root (also gets a linked worktree)
	// 2: clean archived in archive/0
	// 3: clean root with Topic: release/topic
	// 4: dirty working-tree edit
	testutil.WriteFile(t, paths[4], []byte(string(testutil.ReadFile(t, paths[4]))+"\nLocal edit.\n"))
	tasksRepo := openFixtureRepo(t, tasksDir)
	// 5: assume-unchanged index flag
	gittest.SetAssumeValid(t, tasksRepo, filepath.Base(paths[5]), true)
	// 6: skip-worktree index flag
	gittest.SetSkipWorktree(t, tasksRepo, filepath.Base(paths[6]), true)
	// 7: committed ticket deleted locally
	if err := os.Remove(paths[7]); err != nil {
		t.Fatal(err)
	}
	// 8: duplicate ticket file locally
	testutil.WriteFile(t, filepath.Join(tasksDir, "EXAMPLE-8 Duplicate.md"), []byte("# EXAMPLE-8: Duplicate\n\nStatus: open\n"))
	// 9: external clean filter driver configured only for EXAMPLE-9
	testutil.WriteFile(t, filepath.Join(tasksDir, ".gitattributes"), []byte("EXAMPLE-9* filter=custom\n"))
	setFixtureConfig(t, repo, "filter.custom.clean", "never-execute")
	// Unrelated dirty file in tasks checkout must not block clean candidates.
	testutil.WriteFile(t, filepath.Join(tasksDir, "unrelated.txt"), []byte("manual note\n"))

	// Create candidate task branches (including legacy task 2001 with no ticket record).
	candidateNums := []int{1, 2, 3, 4, 5, 6, 7, 8, 9, 1001, 2001}
	candidateBranches := make([]string, 0, len(candidateNums))
	for _, n := range candidateNums {
		ref := fmt.Sprintf("refs/heads/task/example-%d", n)
		gittest.PublishRef(t, repo, ref, base, git.ID{})
		candidateBranches = append(candidateBranches, ref)
	}
	wtDir := testutil.TempDir(t)
	wt1 := filepath.Join(wtDir, "example-1")
	fixtureAddWorktree(t, repo, wt1, "task/example-1")

	// Verify cleanupPass preview mode resolves all candidates with a single
	// batched cleanliness check and exact parity against destinationForApply.
	pass := &cleanupPass{repo: repo, prefix: "EXAMPLE"}
	defer pass.close()
	entries, err := pass.checkouts()
	if err != nil {
		t.Fatal(err)
	}
	pass.setPreviewCandidates(entries, candidateBranches, func(n int) bool { return n != 0 })

	applyPass := &cleanupPass{repo: repo, prefix: "EXAMPLE", apply: true}
	defer applyPass.close()

	for _, n := range candidateNums {
		gotPreview, errPreview := pass.destination(n)
		gotApply, errApply := applyPass.destinationForApply(n)
		if (errPreview == nil) != (errApply == nil) {
			t.Fatalf("candidate %d error mismatch: preview=%v, apply=%v", n, errPreview, errApply)
		}
		if errPreview != nil && errPreview.Error() != errApply.Error() {
			t.Fatalf("candidate %d error text mismatch:\n preview=%q\n apply  =%q", n, errPreview.Error(), errApply.Error())
		}
		if gotPreview != gotApply {
			t.Fatalf("candidate %d target mismatch: preview=%+v, apply=%+v", n, gotPreview, gotApply)
		}
	}
	if pass.cleanChecks != 1 {
		t.Fatalf("preview pass cleanChecks = %d, want 1", pass.cleanChecks)
	}
	// Repeated lookups hit cache with zero additional cleanliness checks.
	for _, n := range candidateNums {
		_, _ = pass.destination(n)
	}
	if pass.cleanChecks != 1 {
		t.Fatalf("preview pass cleanChecks after cache reuse = %d, want 1", pass.cleanChecks)
	}

	// Verify full CLI output parity between `tasks cleanup` and `tasks cleanup --apply`.
	previewOut := run(t, root, "cleanup")
	applyOut := run(t, root, "cleanup", "--apply")

	wantApplyFromPreview := strings.ReplaceAll(previewOut, "Would remove ", "Removed ")
	if applyOut != wantApplyFromPreview {
		t.Fatalf("preview vs --apply output mismatch:\n--- preview (normalized) ---\n%s\n--- apply ---\n%s", wantApplyFromPreview, applyOut)
	}

	// Sanity-check key lines and actual branch state after --apply.
	for _, want := range []string{
		"Removed " + wt1,
		"Removed branch task/example-1",
		"Removed branch task/example-2",
		"Removed branch task/example-3",
		"Removed branch task/example-1001",
		"Removed branch task/example-2001",
		"Keep branch task/example-4: manual changes to ",
		"Keep branch task/example-5: task index flags or conflict hide local state: ",
		"Keep branch task/example-6: task index flags or conflict hide local state: ",
		"Keep branch task/example-7: ",
		"Keep branch task/example-8: expected one EXAMPLE-8 task in the shared store; found 2",
		"Keep branch task/example-9: path ",
	} {
		if !strings.Contains(applyOut, want) {
			t.Fatalf("missing %q in apply output:\n%s", want, applyOut)
		}
	}
	for _, removed := range []int{1, 2, 3, 1001, 2001} {
		branch := fmt.Sprintf("task/example-%d", removed)
		if fixtureHasBranch(t, repo, branch) {
			t.Fatalf("expected %s to be removed", branch)
		}
	}
	for _, kept := range []int{4, 5, 6, 7, 8, 9} {
		branch := fmt.Sprintf("task/example-%d", kept)
		if !fixtureHasBranch(t, repo, branch) {
			t.Fatalf("expected %s to be kept", branch)
		}
	}
}

func TestCleanupPreviewAndApplyProspectiveStore(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	base := fixtureRevision(t, repo, mainRef)

	// Seed tasks in root, archive/0, and .gitattributes with an external filter on EXAMPLE-3,
	// then remove the tasks checkout so cleanup inspects the prospective branch snapshot.
	t1 := strings.TrimSpace(run(t, root, "create", "Root clean", "--body", "Clean"))
	t2 := strings.TrimSpace(run(t, root, "create", "Archived clean", "--body", "Archived"))
	_ = strings.TrimSpace(run(t, root, "create", "Filtered", "--body", "Has external filter"))
	tasksDir := filepath.Dir(t1)
	testutil.WriteFile(t, t2, []byte(strings.Replace(string(testutil.ReadFile(t, t2)), "Status: open\n", "Status: merged\n", 1)))
	commitFixtureFiles(t, tasksDir, "mark task 2 merged", filepath.Base(t2))
	run(t, root, "archive", "2")
	testutil.WriteFile(t, filepath.Join(tasksDir, ".gitattributes"), []byte("EXAMPLE-3* filter=custom\n"))
	commitFixtureFiles(t, tasksDir, "add filter attr", ".gitattributes")

	// Remove the tasks worktree so store.Inspect returns a prospective store,
	// then configure the external clean filter on the repository.
	fixtureRemoveWorktree(t, repo, tasksDir)
	setFixtureConfig(t, repo, "filter.custom.clean", "never-execute")

	for _, n := range []int{1, 2, 3, 99} {
		gittest.PublishRef(t, repo, fmt.Sprintf("refs/heads/task/example-%d", n), base, git.ID{})
	}

	previewOut := run(t, root, "cleanup")
	applyOut := run(t, root, "cleanup", "--apply")
	wantApply := strings.ReplaceAll(previewOut, "Would remove ", "Removed ")
	if applyOut != wantApply {
		t.Fatalf("prospective preview vs --apply mismatch:\n--- preview (normalized) ---\n%s\n--- apply ---\n%s", wantApply, applyOut)
	}
	for _, want := range []string{
		"Removed branch task/example-1\n",
		"Removed branch task/example-2\n",
		"Removed branch task/example-99\n",
		"Keep branch task/example-3: ",
	} {
		if !strings.Contains(applyOut, want) {
			t.Fatalf("missing %q in prospective apply output:\n%s", want, applyOut)
		}
	}
	if !fixtureHasBranch(t, repo, "task/example-3") {
		t.Fatal("expected filtered task/example-3 to be kept")
	}
}

func TestCleanupTopicIndexCaseInsensitiveAndDeterministic(t *testing.T) {
	t.Parallel()

	topics := map[string]string{
		"task/Example-1": "EXAMPLE-9",
		"task/EXAMPLE-1": "EXAMPLE-2",
		"TASK/example-1": "EXAMPLE-5",
		"release/Alpha":  "EXAMPLE-4",
	}
	wantErr := "branch is the recorded destination for EXAMPLE-2; retarget that task first"

	// Repeated builds and direct scans must produce identical, deterministic
	// errors regardless of Go map iteration order.
	for range 32 {
		idx := indexRecordedTopics(topics)
		for _, ref := range []string{
			"refs/heads/task/example-1",
			"refs/heads/task/EXAMPLE-1",
			"REFS/HEADS/Task/Example-1",
		} {
			gotIdx := idx.check(ref)
			gotScan := checkUnrecordedDestination(topics, ref)
			if gotIdx == nil || gotIdx.Error() != wantErr {
				t.Fatalf("idx.check(%q) = %v, want %q", ref, gotIdx, wantErr)
			}
			if gotScan == nil || gotScan.Error() != wantErr {
				t.Fatalf("checkUnrecordedDestination(%q) = %v, want %q", ref, gotScan, wantErr)
			}
		}
		for _, ref := range []string{
			"refs/heads/task/example-2",
			"refs/tags/task/example-1",
			"task/example-1",
		} {
			if err := idx.check(ref); err != nil {
				t.Fatalf("idx.check(%q) = %v, want nil", ref, err)
			}
			if err := checkUnrecordedDestination(topics, ref); err != nil {
				t.Fatalf("checkUnrecordedDestination(%q) = %v, want nil", ref, err)
			}
		}
	}
	if err := indexRecordedTopics(nil).check("refs/heads/task/example-1"); err != nil {
		t.Fatalf("nil index check = %v, want nil", err)
	}
	if err := checkUnrecordedDestination(nil, "refs/heads/task/example-1"); err != nil {
		t.Fatalf("nil scan check = %v, want nil", err)
	}

	// End-to-end cleanupPass: preview and apply index case-colliding topics
	// deterministically and reload the committed index when store.Branch moves.
	repo, root := fixture(t)
	ticket1 := strings.TrimSpace(run(t, root, "create", "First", "--body", "Records upper-case topic"))
	ticket2 := strings.TrimSpace(run(t, root, "create", "Second", "--body", "Records mixed-case topic"))
	ticket3 := strings.TrimSpace(run(t, root, "create", "Third", "--body", "Will record another topic later"))
	tasksDir := filepath.Dir(ticket1)

	setTopic := func(path, topic string) {
		t.Helper()
		content := string(testutil.ReadFile(t, path))
		updated := strings.Replace(content, "Status: open\n", "Status: open\nTopic: "+topic+"\n", 1)
		if updated == content {
			t.Fatalf("failed to inject topic into %s", path)
		}
		testutil.WriteFile(t, path, []byte(updated))
	}
	setTopic(ticket1, "task/EXAMPLE-10")
	setTopic(ticket2, "task/Example-10")
	commitFixtureFiles(t, tasksDir, "record case-colliding topics", filepath.Base(ticket1), filepath.Base(ticket2))
	meta1 := fixtureRevision(t, repo, store.Branch)

	previewPass := &cleanupPass{repo: repo, prefix: "EXAMPLE"}
	defer previewPass.close()
	wantTicket1 := "branch is the recorded destination for EXAMPLE-1; retarget that task first"
	for _, ref := range []string{"refs/heads/task/example-10", "refs/heads/task/EXAMPLE-10"} {
		if err := previewPass.requireUnrecordedDestination(ref); err == nil || err.Error() != wantTicket1 {
			t.Fatalf("preview requireUnrecordedDestination(%q) = %v, want %q", ref, err, wantTicket1)
		}
	}
	if err := previewPass.requireUnrecordedDestination("refs/heads/task/example-11"); err != nil {
		t.Fatalf("preview unrecorded branch = %v, want nil", err)
	}

	applyPass := &cleanupPass{repo: repo, prefix: "EXAMPLE", apply: true}
	defer applyPass.close()
	for _, ref := range []string{"refs/heads/task/example-10", "refs/heads/task/EXAMPLE-10"} {
		if err := applyPass.requireUnrecordedDestinationForApply(meta1, ref); err == nil || err.Error() != wantTicket1 {
			t.Fatalf("apply requireUnrecordedDestinationForApply(%q) = %v, want %q", ref, err, wantTicket1)
		}
	}
	if applyPass.committedTopicScans != 1 {
		t.Fatalf("committedTopicScans = %d, want 1", applyPass.committedTopicScans)
	}

	// Commit a new topic on a new head.ID and verify the committed index reloads.
	setTopic(ticket3, "task/ExAmPlE-11")
	commitFixtureFiles(t, tasksDir, "record mixed-case topic on new head", filepath.Base(ticket3))
	meta2 := fixtureRevision(t, repo, store.Branch)
	if meta2 == meta1 {
		t.Fatal("commit did not advance tasks branch")
	}
	wantTicket3 := "branch is the recorded destination for EXAMPLE-3; retarget that task first"
	if err := applyPass.requireUnrecordedDestinationForApply(meta2, "refs/heads/task/example-11"); err == nil || err.Error() != wantTicket3 {
		t.Fatalf("apply after reload = %v, want %q", err, wantTicket3)
	}
	if applyPass.committedTopicScans != 2 {
		t.Fatalf("committedTopicScans after reload = %d, want 2", applyPass.committedTopicScans)
	}
}

func TestCleanupPassMemoizesIntegratedInPreviewOnly(t *testing.T) {
	t.Parallel()

	setup := func(t *testing.T) (repo *git.Repository, root string, base, mainTip, unmergedTip, squashedTip git.ID, wt1, wt2 string, target cleanupTarget) {
		t.Helper()
		repo, root = fixture(t)
		base = fixtureRevision(t, repo, mainRef)

		dir := testutil.TempDir(t)
		wt1 = filepath.Join(dir, "example-1")
		fixtureAddBranchWorktree(t, repo, "task/example-1", wt1, "main")
		unmergedTip = commitImplementation(t, wt1, "unmerged.txt", "pending work\n")

		wt2 = filepath.Join(dir, "example-2")
		fixtureAddBranchWorktree(t, repo, "task/example-2", wt2, "main")
		squashedTip = commitImplementation(t, wt2, "squashed.txt", "landed content\n")
		// Dirty wt2 so cleanMergedWithPreview keeps it even after cleanupIntegrated returns true.
		testutil.WriteFile(t, filepath.Join(wt2, "dirty.txt"), []byte("uncommitted\n"))

		// Land the same file independently on main with a distinct commit message
		// so squashedTip is effectively merged via 3-way merge without being an
		// ancestor of mainTip.
		testutil.WriteFile(t, filepath.Join(root, "squashed.txt"), []byte("landed content\n"))
		mainTip = commitFixtureFiles(t, root, "squash task/example-2 onto main", "squashed.txt")
		if reachable, err := repo.IsAncestor(squashedTip, mainTip); err != nil || reachable {
			t.Fatalf("expected squashedTip not to be an ancestor of mainTip: reachable=%v, err=%v", reachable, err)
		}

		meta := fixtureRevision(t, repo, store.Branch)
		target = cleanupTarget{destination: "main", defaultTarget: "main", metadata: meta}
		return repo, root, base, mainTip, unmergedTip, squashedTip, wt1, wt2, target
	}

	findEntry := func(t *testing.T, entries []checkout, branch string) checkout {
		t.Helper()
		for _, entry := range entries {
			if entry.Head.Branch == branch {
				return entry
			}
		}
		t.Fatalf("missing checkout entry for %s", branch)
		return checkout{}
	}

	t.Run("preview", func(t *testing.T) {
		t.Parallel()
		repo, root, base, mainTip, unmergedTip, squashedTip, wt1, wt2, target := setup(t)
		gittest.PublishRef(t, repo, "refs/heads/other", mainTip, git.ID{})

		pass := &cleanupPass{repo: repo, prefix: "EXAMPLE"}
		defer pass.close()
		entries, err := pass.checkouts()
		if err != nil {
			t.Fatal(err)
		}
		entry1 := findEntry(t, entries, "refs/heads/task/example-1")
		entry2 := findEntry(t, entries, "refs/heads/task/example-2")

		// Kept unmerged worktree: worktree check computes false and memoizes it;
		// branch check reuses the cached false result.
		if err := cleanMergedWithPreview(repo, entry1, root, "EXAMPLE", target, false, pass); err == nil || !strings.Contains(err.Error(), "branch is not merged into local main") {
			t.Fatalf("preview unmerged worktree %s = %v, want unmerged error", wt1, err)
		}
		if pass.integratedChecks != 1 {
			t.Fatalf("integratedChecks after unmerged worktree = %d, want 1", pass.integratedChecks)
		}
		if err := cleanMergedBranch(repo, "refs/heads/task/example-1", git.Reference{ID: unmergedTip}, entries, "EXAMPLE", target, false, pass); err == nil || !strings.Contains(err.Error(), "branch is not merged into local main") {
			t.Fatalf("preview unmerged branch = %v, want unmerged error", err)
		}
		if pass.integratedChecks != 1 {
			t.Fatalf("integratedChecks after unmerged branch = %d, want 1", pass.integratedChecks)
		}

		// Kept dirty effectively-merged worktree: worktree check computes true via 3-way
		// merge and memoizes it; branch check reuses the cached true result and hits
		// the checkout reservation error.
		if err := cleanMergedWithPreview(repo, entry2, root, "EXAMPLE", target, false, pass); err == nil || strings.Contains(err.Error(), "branch is not merged") {
			t.Fatalf("preview dirty merged worktree %s = %v, want dirty checkout error", wt2, err)
		}
		if pass.integratedChecks != 2 {
			t.Fatalf("integratedChecks after dirty merged worktree = %d, want 2", pass.integratedChecks)
		}
		if err := cleanMergedBranch(repo, "refs/heads/task/example-2", git.Reference{ID: squashedTip}, entries, "EXAMPLE", target, false, pass); err == nil || !strings.Contains(err.Error(), "still checked out at") {
			t.Fatalf("preview dirty merged branch = %v, want still checked out error", err)
		}
		if pass.integratedChecks != 2 {
			t.Fatalf("integratedChecks after dirty merged branch = %d, want 2", pass.integratedChecks)
		}

		// Different destination with the same (source, tip) must miss the cache.
		ok, err := cleanupIntegrated(repo, squashedTip, mainTip, "other", pass)
		if err != nil || !ok {
			t.Fatalf("cleanupIntegrated(other) = (%v, %v), want (true, nil)", ok, err)
		}
		if pass.integratedChecks != 3 {
			t.Fatalf("integratedChecks after different dest = %d, want 3", pass.integratedChecks)
		}

		// Errors must not be cached: passing a stale tip for checked-out main fails
		// and re-evaluates on retry, then succeeds once main matches that tip.
		if _, err := cleanupIntegrated(repo, unmergedTip, base, "main", pass); err == nil || !strings.Contains(err.Error(), "local main changed during cleanup") {
			t.Fatalf("first stale-tip check = %v, want changed error", err)
		}
		if _, err := cleanupIntegrated(repo, unmergedTip, base, "main", pass); err == nil || !strings.Contains(err.Error(), "local main changed during cleanup") {
			t.Fatalf("second stale-tip check = %v, want changed error", err)
		}
		if pass.integratedChecks != 5 {
			t.Fatalf("integratedChecks after two error checks = %d, want 5", pass.integratedChecks)
		}
		if _, cached := pass.integrated[integratedCacheKey{source: unmergedTip, tip: base, dest: "main"}]; cached {
			t.Fatal("error result was unexpectedly cached")
		}

		// Separate preview passes must not share cached state.
		otherPass := &cleanupPass{repo: repo, prefix: "EXAMPLE"}
		defer otherPass.close()
		ok, err = cleanupIntegrated(repo, unmergedTip, mainTip, "main", otherPass)
		if err != nil || ok {
			t.Fatalf("separate preview pass = (%v, %v), want (false, nil)", ok, err)
		}
		if otherPass.integratedChecks != 1 {
			t.Fatalf("separate preview pass integratedChecks = %d, want 1", otherPass.integratedChecks)
		}

		// Once main matches base, retrying the previously-errored key succeeds and caches.
		gittest.PublishRef(t, repo, mainRef, base, mainTip)
		ok, err = cleanupIntegrated(repo, unmergedTip, base, "main", pass)
		if err != nil || ok {
			t.Fatalf("retry after main matches base = (%v, %v), want (false, nil)", ok, err)
		}
		if pass.integratedChecks != 6 {
			t.Fatalf("integratedChecks after successful retry = %d, want 6", pass.integratedChecks)
		}
		ok, err = cleanupIntegrated(repo, unmergedTip, base, "main", pass)
		if err != nil || ok {
			t.Fatalf("cached retry = (%v, %v), want (false, nil)", ok, err)
		}
		if pass.integratedChecks != 6 {
			t.Fatalf("integratedChecks after cached retry = %d, want 6", pass.integratedChecks)
		}
	})

	t.Run("apply", func(t *testing.T) {
		t.Parallel()
		repo, root, base, mainTip, unmergedTip, squashedTip, wt1, wt2, target := setup(t)

		applyPass := &cleanupPass{repo: repo, prefix: "EXAMPLE", apply: true}
		defer applyPass.close()
		entries, err := applyPass.checkouts()
		if err != nil {
			t.Fatal(err)
		}
		entry1 := findEntry(t, entries, "refs/heads/task/example-1")
		entry2 := findEntry(t, entries, "refs/heads/task/example-2")

		// Apply must not reuse results between worktree and branch checks.
		if err := cleanMergedWithPreview(repo, entry1, root, "EXAMPLE", target, true, applyPass); err == nil || !strings.Contains(err.Error(), "branch is not merged into local main") {
			t.Fatalf("apply unmerged worktree %s = %v, want unmerged error", wt1, err)
		}
		if err := cleanMergedBranch(repo, "refs/heads/task/example-1", git.Reference{ID: unmergedTip}, nil, "EXAMPLE", target, true, applyPass); err == nil || !strings.Contains(err.Error(), "branch is not merged into local main") {
			t.Fatalf("apply unmerged branch = %v, want unmerged error", err)
		}
		if applyPass.integratedChecks != 2 {
			t.Fatalf("apply integratedChecks after unmerged worktree+branch = %d, want 2", applyPass.integratedChecks)
		}
		if len(applyPass.integrated) != 0 {
			t.Fatalf("apply pass unexpectedly populated cache: %d entries", len(applyPass.integrated))
		}

		// Worktree check for dirty effectively-merged task/example-2 evaluates true,
		// then keeps the dirty checkout without caching the result.
		if err := cleanMergedWithPreview(repo, entry2, root, "EXAMPLE", target, true, applyPass); err == nil || strings.Contains(err.Error(), "branch is not merged") {
			t.Fatalf("apply dirty merged worktree %s = %v, want dirty checkout error", wt2, err)
		}
		if applyPass.integratedChecks != 3 || len(applyPass.integrated) != 0 {
			t.Fatalf("after apply worktree check: integratedChecks=%d cache=%d, want 3/0", applyPass.integratedChecks, len(applyPass.integrated))
		}

		// Rewind main mid-pass: apply must re-check fresh state even for the exact
		// same (source, tip, dest) triple and must reject deleting task/example-2.
		gittest.PublishRef(t, repo, mainRef, base, mainTip)
		if _, err := cleanupIntegrated(repo, squashedTip, mainTip, "main", applyPass); err == nil || !strings.Contains(err.Error(), "local main changed during cleanup") {
			t.Fatalf("apply direct re-check after main rewind = %v, want changed error", err)
		}
		if err := cleanMergedBranch(repo, "refs/heads/task/example-2", git.Reference{ID: squashedTip}, nil, "EXAMPLE", target, true, applyPass); err == nil || !strings.Contains(err.Error(), "branch is not merged into local main") {
			t.Fatalf("apply branch check after main rewind = %v, want unmerged error", err)
		}
		if applyPass.integratedChecks != 5 || len(applyPass.integrated) != 0 {
			t.Fatalf("after apply rewind checks: integratedChecks=%d cache=%d, want 5/0", applyPass.integratedChecks, len(applyPass.integrated))
		}
		if !fixtureHasBranch(t, repo, "task/example-2") {
			t.Fatal("task/example-2 should be preserved after main rewind")
		}
	})
}

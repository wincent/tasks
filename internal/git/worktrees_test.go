package git

import (
	"os"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestWorktreeInventoryIncludesLockedAndMissing(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	publish(t, r, "refs/heads/linked", first, ID{})
	parent := testutil.TempDir(t)
	path := filepath.Join(parent, "linked\ncheckout")
	if err := r.AddWorktree("linked", path, "refs/heads/linked"); err != nil {
		t.Fatal(err)
	}
	linked, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer linked.Close()
	linkedPaths, entries, err := linked.PathsAndWorktrees()
	if err != nil {
		t.Fatal(err)
	}
	primary, err := InspectCheckout(linkedPaths.CommonDir)
	want, _ := r.Paths()
	if err != nil || primary.Paths != want {
		t.Fatalf("primary: %+v %v, want %+v", primary, err, want)
	}
	if len(entries) != 1 || entries[0].Path != path || entries[0].Name != "linked" || entries[0].InvalidReason != "" || entries[0].Locked {
		t.Fatalf("inventory: %+v", entries)
	}
	testutil.WriteFile(t, filepath.Join(linkedPaths.GitDir, "locked"), []byte("portable drive\n"))
	entries, err = r.Worktrees()
	if err != nil || len(entries) != 1 || !entries[0].Locked {
		t.Fatalf("locked: %+v %v", entries, err)
	}
	if err := os.Rename(path, path+"-moved"); err != nil {
		t.Fatal(err)
	}
	entries, err = r.Worktrees()
	if err != nil || len(entries) != 1 || entries[0].InvalidReason == "" || !entries[0].Locked || entries[0].Path != path {
		t.Fatalf("missing: %+v %v", entries, err)
	}
}

func TestOpenCheckoutAndPathsAndWorktreesMatchSeparateCalls(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	publish(t, r, "refs/heads/linked", first, ID{})
	parent := testutil.TempDir(t)
	linkedPath := filepath.Join(parent, "linked")
	if err := r.AddWorktree("linked", linkedPath, "refs/heads/linked"); err != nil {
		t.Fatal(err)
	}

	wantPaths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	wantTrees, err := r.Worktrees()
	if err != nil {
		t.Fatal(err)
	}
	gotPaths, gotTrees, err := r.PathsAndWorktrees()
	if err != nil {
		t.Fatal(err)
	}
	if gotPaths != wantPaths || !reflect.DeepEqual(gotTrees, wantTrees) {
		t.Fatalf("PathsAndWorktrees = (%+v, %+v), want (%+v, %+v)", gotPaths, gotTrees, wantPaths, wantTrees)
	}

	opened, summary, err := OpenCheckout(linkedPath)
	if err != nil {
		t.Fatal(err)
	}
	defer opened.Close()
	linkedPaths, err := opened.Paths()
	if err != nil {
		t.Fatal(err)
	}
	linkedHead, err := opened.Head()
	if err != nil {
		t.Fatal(err)
	}
	if summary.Paths != linkedPaths || summary.HeadErr != nil || summary.Head != linkedHead {
		t.Fatalf("OpenCheckout summary mismatch: %+v", summary)
	}

	// HeadErr must not prevent Paths from being populated.
	testutil.WriteFile(t, filepath.Join(linkedPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
	badHead, badSummary, err := OpenCheckout(linkedPath)
	if err != nil {
		t.Fatal(err)
	}
	badHead.Close()
	if badSummary.Paths != linkedPaths || badSummary.HeadErr == nil {
		t.Fatalf("expected Paths with HeadErr, got %+v", badSummary)
	}
}

func TestPrimaryCheckoutCommonDir(t *testing.T) {
	t.Parallel()

	t.Run("ordinary-and-linked", func(t *testing.T) {
		t.Parallel()
		r, _ := fixture(t, false)
		first := commit(t, r, "first")
		publish(t, r, "refs/heads/main", first, ID{})
		publish(t, r, "refs/heads/linked", first, ID{})
		parent := testutil.TempDir(t)
		linkedPath := filepath.Join(parent, "linked")
		if err := r.AddWorktree("linked", linkedPath, "refs/heads/linked"); err != nil {
			t.Fatal(err)
		}
		linked, err := Open(linkedPath)
		if err != nil {
			t.Fatal(err)
		}
		defer linked.Close()

		wantPaths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		wantHead, err := r.Head()
		if err != nil {
			t.Fatal(err)
		}
		linkedPaths, linkedTrees, err := linked.PathsAndWorktrees()
		if err != nil {
			t.Fatal(err)
		}
		if linkedPaths.CommonDir != wantPaths.CommonDir || len(linkedTrees) != 1 || linkedTrees[0].Name != "linked" {
			t.Fatalf("linked.PathsAndWorktrees() = (%+v, %+v), want common dir %s and linked worktree", linkedPaths, linkedTrees, wantPaths.CommonDir)
		}
		gotPrimary, err := InspectCheckout(wantPaths.CommonDir)
		if err != nil || gotPrimary.Paths != wantPaths || gotPrimary.Head != wantHead || gotPrimary.HeadErr != nil {
			t.Fatalf("InspectCheckout(primary.CommonDir) = (%+v, %v), want (%+v, %+v)", gotPrimary, err, wantPaths, wantHead)
		}
		gotLinkedPrimary, err := InspectCheckout(linkedPaths.CommonDir)
		if err != nil || gotLinkedPrimary.Paths != wantPaths || gotLinkedPrimary.Head != wantHead || gotLinkedPrimary.HeadErr != nil {
			t.Fatalf("InspectCheckout(linked.CommonDir) = (%+v, %v), want (%+v, %+v)", gotLinkedPrimary, err, wantPaths, wantHead)
		}

		openedCommon, commonSummary, err := OpenCheckout(linkedPaths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		openedCommon.Close()
		openedWork, workSummary, err := OpenCheckout(wantPaths.WorkDir)
		if err != nil {
			t.Fatal(err)
		}
		openedWork.Close()
		if commonSummary != workSummary || commonSummary.Paths != wantPaths || commonSummary.Head != wantHead || commonSummary.HeadErr != nil {
			t.Fatalf("OpenCheckout(CommonDir) = %+v, OpenCheckout(WorkDir) = %+v, want (%+v, %+v)", commonSummary, workSummary, wantPaths, wantHead)
		}

		// InspectCheckout and OpenCheckout on CommonDir must still populate Paths when primary HEAD is invalid.
		testutil.WriteFile(t, filepath.Join(wantPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
		gotLinkedPrimary, err = InspectCheckout(linkedPaths.CommonDir)
		if err != nil || gotLinkedPrimary.Paths != wantPaths || gotLinkedPrimary.HeadErr == nil {
			t.Fatalf("InspectCheckout(CommonDir) with bad primary HEAD = (%+v, %v), want Paths with HeadErr", gotLinkedPrimary, err)
		}
		badOpened, badSummary, err := OpenCheckout(linkedPaths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		badOpened.Close()
		if badSummary.Paths != wantPaths || badSummary.HeadErr == nil {
			t.Fatalf("OpenCheckout(CommonDir) with bad primary HEAD = %+v, want Paths with HeadErr", badSummary)
		}
	})

	t.Run("bare-in-dot-git", func(t *testing.T) {
		t.Parallel()
		container := testutil.TempDir(t)
		gitDir := filepath.Join(container, ".git")
		bare, err := Init(gitDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		defer bare.Close()
		first := commit(t, bare, "first")
		publish(t, bare, "refs/heads/main", first, ID{})
		mainWorktree := filepath.Join(container, "main")
		if err := bare.AddWorktree("main", mainWorktree, "refs/heads/main"); err != nil {
			t.Fatal(err)
		}
		linked, err := Open(mainWorktree)
		if err != nil {
			t.Fatal(err)
		}
		defer linked.Close()

		wantPaths, err := bare.Paths()
		if err != nil {
			t.Fatal(err)
		}
		if !wantPaths.Bare || wantPaths.WorkDir != "" {
			t.Fatalf("unexpected bare Paths: %+v", wantPaths)
		}
		linkedPaths, err := linked.Paths()
		if err != nil {
			t.Fatal(err)
		}
		if got, err := InspectCheckout(wantPaths.CommonDir); err != nil || got.Paths != wantPaths {
			t.Fatalf("InspectCheckout(bare.CommonDir) = (%+v, %v), want Paths %+v", got, err, wantPaths)
		}
		if got, err := InspectCheckout(linkedPaths.CommonDir); err != nil || got.Paths != wantPaths {
			t.Fatalf("InspectCheckout(linked.CommonDir) = (%+v, %v), want Paths %+v", got, err, wantPaths)
		}

		// Bare primary with invalid HEAD still reports Bare=true and valid Paths.
		testutil.WriteFile(t, filepath.Join(wantPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
		opened, summary, err := OpenCheckout(linkedPaths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if summary.Paths != wantPaths {
			t.Fatalf("bare OpenCheckout(CommonDir) Paths = %+v, want %+v", summary.Paths, wantPaths)
		}
		if got, err := InspectCheckout(linkedPaths.CommonDir); err != nil || got.Paths != wantPaths || got.HeadErr == nil {
			t.Fatalf("InspectCheckout(CommonDir) on bare with bad HEAD = (%+v, %v), want Paths %+v with HeadErr", got, err, wantPaths)
		}
	})

	t.Run("separate-git-dir", func(t *testing.T) {
		t.Parallel()
		base := testutil.TempDir(t)
		gitDir := filepath.Join(base, "separate-git")
		workDir := filepath.Join(base, "checkout")
		sep, err := Init(gitDir, workDir, false)
		if err != nil {
			t.Fatal(err)
		}
		defer sep.Close()
		first := commit(t, sep, "first")
		publish(t, sep, "refs/heads/main", first, ID{})

		wantPaths, err := sep.Paths()
		if err != nil {
			t.Fatal(err)
		}
		wantHead, err := sep.Head()
		if err != nil {
			t.Fatal(err)
		}
		if got, err := InspectCheckout(wantPaths.CommonDir); err != nil || got.Paths != wantPaths || got.Head != wantHead || got.HeadErr != nil {
			t.Fatalf("separate-git InspectCheckout(CommonDir) = (%+v, %v), want (%+v, %+v)", got, err, wantPaths, wantHead)
		}
		opened, summary, err := OpenCheckout(wantPaths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if summary.Paths != wantPaths || summary.Head != wantHead || summary.HeadErr != nil {
			t.Fatalf("separate-git OpenCheckout(CommonDir) = %+v, want (%+v, %+v)", summary, wantPaths, wantHead)
		}
	})
}

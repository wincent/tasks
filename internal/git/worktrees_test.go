package git

import (
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func TestWorktreeInventoryIncludesLockedAndMissing(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	publish(t, r, "refs/heads/linked", first, ID{})
	parent, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(parent, "linked\ncheckout")
	if err := r.AddWorktree("linked", path, "refs/heads/linked"); err != nil {
		t.Fatal(err)
	}
	linked, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer linked.Close()
	primary, err := linked.PrimaryPaths()
	want, _ := r.Paths()
	if err != nil || primary != want {
		t.Fatalf("primary: %+v %v, want %+v", primary, err, want)
	}
	entries, err := linked.Worktrees()
	if err != nil || len(entries) != 1 || entries[0].Path != path || entries[0].Name != "linked" || entries[0].InvalidReason != "" || entries[0].Locked {
		t.Fatalf("inventory: %+v %v", entries, err)
	}
	paths, _ := linked.Paths()
	writeFile(t, filepath.Join(paths.GitDir, "locked"), []byte("portable drive\n"))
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
	parent, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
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
	writeFile(t, filepath.Join(linkedPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
	badHead, badSummary, err := OpenCheckout(linkedPath)
	if err != nil {
		t.Fatal(err)
	}
	badHead.Close()
	if badSummary.Paths != linkedPaths || badSummary.HeadErr == nil {
		t.Fatalf("expected Paths with HeadErr, got %+v", badSummary)
	}
}

func TestPrimaryPathsAndOpenCheckoutCommonDir(t *testing.T) {
	t.Parallel()

	t.Run("ordinary-and-linked", func(t *testing.T) {
		t.Parallel()
		r, _ := fixture(t, false)
		first := commit(t, r, "first")
		publish(t, r, "refs/heads/main", first, ID{})
		publish(t, r, "refs/heads/linked", first, ID{})
		parent, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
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
		gotPrimary, err := r.PrimaryPaths()
		if err != nil || gotPrimary != wantPaths {
			t.Fatalf("primary.PrimaryPaths() = (%+v, %v), want (%+v, nil)", gotPrimary, err, wantPaths)
		}
		gotLinkedPrimary, err := linked.PrimaryPaths()
		if err != nil || gotLinkedPrimary != wantPaths {
			t.Fatalf("linked.PrimaryPaths() = (%+v, %v), want (%+v, nil)", gotLinkedPrimary, err, wantPaths)
		}

		linkedPaths, err := linked.Paths()
		if err != nil {
			t.Fatal(err)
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

		// PrimaryPaths must still succeed when primary HEAD is invalid.
		writeFile(t, filepath.Join(wantPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
		gotLinkedPrimary, err = linked.PrimaryPaths()
		if err != nil || gotLinkedPrimary != wantPaths {
			t.Fatalf("linked.PrimaryPaths() with bad primary HEAD = (%+v, %v), want (%+v, nil)", gotLinkedPrimary, err, wantPaths)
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
		container, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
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
		if got, err := bare.PrimaryPaths(); err != nil || got != wantPaths {
			t.Fatalf("bare.PrimaryPaths() = (%+v, %v), want (%+v, nil)", got, err, wantPaths)
		}
		if got, err := linked.PrimaryPaths(); err != nil || got != wantPaths {
			t.Fatalf("linked.PrimaryPaths() = (%+v, %v), want (%+v, nil)", got, err, wantPaths)
		}

		// Bare primary with invalid HEAD still reports Bare=true and valid Paths.
		writeFile(t, filepath.Join(wantPaths.GitDir, "HEAD"), []byte("ref: refs/tags/not-a-branch\n"))
		linkedPaths, err := linked.Paths()
		if err != nil {
			t.Fatal(err)
		}
		opened, summary, err := OpenCheckout(linkedPaths.CommonDir)
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if summary.Paths != wantPaths {
			t.Fatalf("bare OpenCheckout(CommonDir) Paths = %+v, want %+v", summary.Paths, wantPaths)
		}
		if got, err := linked.PrimaryPaths(); err != nil || got != wantPaths {
			t.Fatalf("linked.PrimaryPaths() on bare with bad HEAD = (%+v, %v), want (%+v, nil)", got, err, wantPaths)
		}
	})

	t.Run("separate-git-dir", func(t *testing.T) {
		t.Parallel()
		base, err := filepath.EvalSymlinks(t.TempDir())
		if err != nil {
			t.Fatal(err)
		}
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
		if got, err := sep.PrimaryPaths(); err != nil || got != wantPaths {
			t.Fatalf("sep.PrimaryPaths() = (%+v, %v), want (%+v, nil)", got, err, wantPaths)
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

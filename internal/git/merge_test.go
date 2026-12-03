package git

import (
	"bytes"
	"crypto/sha1"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestNativeMergePreservesBothParents(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	base := commit(t, repo, "base")
	publish(t, repo, "refs/heads/main", base, ID{})
	checkoutInitial(t, repo, base)
	blob, err := repo.WriteBlob([]byte("feature\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.EditTree(base, []TreeEdit{{Path: "feature", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	tip, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "feature\n")
	if err != nil {
		t.Fatal(err)
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.GitDir, "HEAD"), []byte(base.String()+"\n"))
	if err := repo.MergeCleanIntoIndex(tip); err != nil {
		t.Fatal(err)
	}
	mergedTree, err := repo.IndexTree()
	if err != nil {
		t.Fatal(err)
	}
	merged, err := repo.WriteCommit(mergedTree, []ID{base, tip}, testSignature, testSignature, "merge\n")
	if err != nil {
		t.Fatal(err)
	}
	tx, err := repo.Prepare("HEAD", merged, map[string]ID{"HEAD": base}, testSignature, "merge")
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Close()
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
	if err := repo.CleanupOperation(); err != nil {
		t.Fatal(err)
	}
	if err := repo.RequireClean(); err != nil {
		t.Fatal(err)
	}
	for _, parent := range []ID{base, tip} {
		ancestor, err := repo.IsAncestor(parent, merged)
		if err != nil || !ancestor {
			t.Fatalf("lost parent %s: %v", parent, err)
		}
	}
	if data, err := os.ReadFile(filepath.Join(root, "feature")); err != nil || string(data) != "feature\n" {
		t.Fatalf("%q %v", data, err)
	}
}

func TestNativeMergeRefusesConflictedCandidate(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	base := commit(t, repo, "base")
	makeTip := func(text string) ID {
		blob, err := repo.WriteBlob([]byte(text))
		if err != nil {
			t.Fatal(err)
		}
		tree, err := repo.EditTree(base, []TreeEdit{{Path: "conflict", ID: blob, Mode: 0100644}})
		if err != nil {
			t.Fatal(err)
		}
		tip, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, text)
		if err != nil {
			t.Fatal(err)
		}
		return tip
	}
	left, right := makeTip("left\n"), makeTip("right\n")
	publish(t, repo, "refs/heads/main", left, ID{})
	checkoutInitial(t, repo, left)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	beforeIndex := testutil.ReadFile(t, filepath.Join(paths.GitDir, "index"))
	if err := repo.MergeCleanIntoIndex(right); !errors.Is(err, ErrMergeConflict) {
		t.Fatalf("expected ErrMergeConflict, got %v", err)
	}
	if !bytes.Equal(beforeIndex, testutil.ReadFile(t, filepath.Join(paths.GitDir, "index"))) {
		t.Fatal("conflicted merge mutated index")
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "conflict"))); got != "left\n" {
		t.Fatalf("conflicted merge mutated worktree: %q", got)
	}
	if _, err := os.Lstat(filepath.Join(paths.GitDir, "MERGE_HEAD")); !os.IsNotExist(err) {
		t.Fatalf("conflicted merge created MERGE_HEAD: %v", err)
	}
	head, err := repo.Head()
	if err != nil || head.ID != left {
		t.Fatal(head, err)
	}
	if err := repo.RequireClean(); err != nil {
		t.Fatalf("conflicted merge left dirty state: %v", err)
	}
}

func TestRemoveWorktreeProtectsIgnoredAndChangedResources(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	base := commit(t, repo, "base")
	publish(t, repo, "refs/heads/main", base, ID{})
	publish(t, repo, "refs/heads/topic", base, ID{})
	path := filepath.Join(filepath.Dir(root), "linked")
	if err := repo.AddWorktree("linked", path, "refs/heads/topic"); err != nil {
		t.Fatal(err)
	}
	linked, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer linked.Close()
	paths, err := linked.Paths()
	if err != nil {
		t.Fatal(err)
	}
	head, err := linked.Head()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(paths.CommonDir, "info", "exclude"), []byte("precious\n"), 0600); err != nil {
		t.Fatal(err)
	}
	precious := filepath.Join(path, "precious")
	if err := os.WriteFile(precious, []byte("keep"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := repo.RemoveWorktree("linked", paths, head, false); err == nil {
		t.Fatal("removed ignored file")
	}
	if data, err := os.ReadFile(precious); err != nil || string(data) != "keep" {
		t.Fatalf("lost content: %s %v", data, err)
	}
	if err := os.Remove(precious); err != nil {
		t.Fatal(err)
	}
	indexPath := filepath.Join(paths.GitDir, "index")
	index, err := os.ReadFile(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	flagged := append([]byte{}, index...)
	flagged[12+60] |= 0x80
	checksum := sha1.Sum(flagged[:len(flagged)-20])
	copy(flagged[len(flagged)-20:], checksum[:])
	if err := os.WriteFile(indexPath, flagged, 0600); err != nil {
		t.Fatal(err)
	}
	if err := repo.RemoveWorktree("linked", paths, head, false); err == nil || !strings.Contains(err.Error(), "index entries") {
		t.Fatalf("did not protect hidden index flags: %v", err)
	}
	if err := os.WriteFile(indexPath, index, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(paths.GitDir, "locked"), []byte("keep"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := repo.RemoveWorktree("linked", paths, head, false); err == nil {
		t.Fatal("removed locked worktree")
	}
	if err := os.Remove(filepath.Join(paths.GitDir, "locked")); err != nil {
		t.Fatal(err)
	}
	mergeHead := filepath.Join(paths.GitDir, "MERGE_HEAD")
	if err := os.WriteFile(mergeHead, []byte(base.String()+"\n"), 0600); err != nil {
		t.Fatal(err)
	}
	for _, discardIgnored := range []bool{false, true} {
		if err := repo.RemoveWorktree("linked", paths, head, discardIgnored); err == nil || !strings.Contains(err.Error(), "MERGE_HEAD") {
			t.Fatalf("discardIgnored=%v: did not reject in-progress merge: %v", discardIgnored, err)
		}
	}
	if err := os.Remove(mergeHead); err != nil {
		t.Fatal(err)
	}
	if err := repo.RemoveWorktree("linked", paths, head, false); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatalf("worktree still exists: %v", err)
	}
	expectRef(t, repo, "refs/heads/topic", base)
}

func TestMergeCaseOnlyRenameIgnoreCase(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name        string
		from        string
		to          string
		baseContent string
		newContent  string
	}{
		{name: "lower-to-upper-unchanged", from: "foo.txt", to: "Foo.txt", baseContent: "same\n", newContent: "same\n"},
		{name: "upper-to-lower-unchanged", from: "Foo.txt", to: "foo.txt", baseContent: "same\n", newContent: "same\n"},
		{name: "lower-to-upper-modified", from: "foo.txt", to: "Foo.txt", baseContent: "before\n", newContent: "after\n"},
		{name: "upper-to-lower-modified", from: "Foo.txt", to: "foo.txt", baseContent: "before\n", newContent: "after\n"},
		{name: "dir-lower-to-upper-unchanged", from: "dir/foo.txt", to: "Dir/foo.txt", baseContent: "same\n", newContent: "same\n"},
		{name: "dir-upper-to-lower-modified", from: "Dir/foo.txt", to: "dir/foo.txt", baseContent: "before\n", newContent: "after\n"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			base := commitFiles(t, repo, ID{}, map[string]string{
				tc.from:     tc.baseContent,
				"other.txt": "base\n",
			})
			ours := commitFiles(t, repo, base, map[string]string{"other.txt": "ours\n"})
			theirs := commitFiles(t, repo, base, map[string]string{tc.to: tc.newContent}, tc.from)
			publish(t, repo, "refs/heads/main", ours, ID{})
			checkoutInitial(t, repo, ours)
			repo = openWithIgnoreCase(t, repo, root, true)

			if err := repo.MergeCleanIntoIndex(theirs); err != nil {
				t.Fatalf("MergeCleanIntoIndex: %v", err)
			}
			mergedTree, err := repo.IndexTree()
			if err != nil {
				t.Fatalf("IndexTree: %v", err)
			}
			merged, err := repo.WriteCommit(mergedTree, []ID{ours, theirs}, testSignature, testSignature, "merge\n")
			if err != nil {
				t.Fatal(err)
			}
			publish(t, repo, "refs/heads/main", merged, ours)
			if err := repo.CleanupOperation(); err != nil {
				t.Fatal(err)
			}
			if err := repo.RequireClean(); err != nil {
				t.Fatalf("RequireClean after merge: %v", err)
			}

			entries, err := repo.IndexEntries()
			if err != nil {
				t.Fatal(err)
			}
			var foundFrom, foundTo bool
			for _, e := range entries {
				switch e.Path {
				case tc.from:
					foundFrom = true
				case tc.to:
					foundTo = true
				}
			}
			if foundFrom || !foundTo {
				t.Fatalf("index entries mismatch: foundFrom=%v foundTo=%v entries=%+v", foundFrom, foundTo, entries)
			}

			if entry, err := repo.Entry(merged, tc.from); err == nil {
				t.Fatalf("merged tree still has %q: entry=%+v", tc.from, entry)
			}
			entry, err := repo.Entry(merged, tc.to)
			if err != nil {
				t.Fatalf("merged tree missing %q: %v", tc.to, err)
			}
			data, err := repo.Blob(entry.ID)
			if err != nil || string(data) != tc.newContent {
				t.Fatalf("merged tree %q = (%q, %v), want %q", tc.to, data, err, tc.newContent)
			}
			if got := string(testutil.ReadFile(t, filepath.Join(root, filepath.FromSlash(tc.to)))); got != tc.newContent {
				t.Fatalf("worktree %q = %q, want %q", tc.to, got, tc.newContent)
			}
			assertExactDiskPath(t, root, tc.to)
		})
	}

	t.Run("refuses-dirty-worktree-on-case-only-rename", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			"foo.txt":   "base\n",
			"other.txt": "base\n",
		})
		ours := commitFiles(t, repo, base, map[string]string{"other.txt": "ours\n"})
		theirs := commitFiles(t, repo, base, map[string]string{"Foo.txt": "edited\n"}, "foo.txt")
		publish(t, repo, "refs/heads/main", ours, ID{})
		checkoutInitial(t, repo, ours)
		repo = openWithIgnoreCase(t, repo, root, true)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		indexPath := filepath.Join(paths.GitDir, "index")
		beforeIndex := testutil.ReadFile(t, indexPath)

		testutil.WriteFile(t, filepath.Join(root, "foo.txt"), []byte("dirty\n"))
		err = repo.MergeCleanIntoIndex(theirs)
		if err == nil || !strings.Contains(err.Error(), "dirty") {
			t.Fatalf("expected dirty error, got %v", err)
		}
		if !bytes.Equal(beforeIndex, testutil.ReadFile(t, indexPath)) {
			t.Fatal("failed merge mutated index")
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "foo.txt"))); got != "dirty\n" {
			t.Fatalf("failed merge mutated worktree: %q", got)
		}
		if _, err := os.Lstat(filepath.Join(paths.GitDir, "MERGE_HEAD")); !os.IsNotExist(err) {
			t.Fatalf("failed merge created MERGE_HEAD: %v", err)
		}
	})

	t.Run("refuses-staged-conflict-on-case-only-rename", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			"foo.txt":   "base\n",
			"other.txt": "base\n",
		})
		ours := commitFiles(t, repo, base, map[string]string{"other.txt": "ours\n"})
		theirs := commitFiles(t, repo, base, map[string]string{"Foo.txt": "edited\n"}, "foo.txt")
		publish(t, repo, "refs/heads/main", ours, ID{})
		checkoutInitial(t, repo, ours)
		repo = openWithIgnoreCase(t, repo, root, true)

		entries, err := repo.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		stagedID, err := repo.WriteBlob([]byte("staged\n"))
		if err != nil {
			t.Fatal(err)
		}
		for i := range entries {
			if entries[i].Path == "foo.txt" {
				entries[i].ID = stagedID
			}
		}
		sparseIndexFixture(t, repo, entries)
		err = repo.MergeCleanIntoIndex(theirs)
		if err == nil || !strings.Contains(err.Error(), "staged changes") {
			t.Fatalf("expected staged changes error, got %v", err)
		}
	})

	t.Run("refuses-staged-third-casing-on-case-only-rename", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			"foo.txt":   "base\n",
			"other.txt": "base\n",
		})
		ours := commitFiles(t, repo, base, map[string]string{"other.txt": "ours\n"})
		theirs := commitFiles(t, repo, base, map[string]string{"Foo.txt": "edited\n"}, "foo.txt")
		publish(t, repo, "refs/heads/main", ours, ID{})
		checkoutInitial(t, repo, ours)
		repo = openWithIgnoreCase(t, repo, root, true)

		entries, err := repo.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		for i := range entries {
			if entries[i].Path == "foo.txt" {
				entries[i].Path = "FOO.txt"
			}
		}
		sparseIndexFixture(t, repo, entries)
		err = repo.MergeCleanIntoIndex(theirs)
		if err == nil || !strings.Contains(err.Error(), `staged changes at "FOO.txt"`) {
			t.Fatalf("expected staged changes error for FOO.txt, got %v", err)
		}
	})

	t.Run("refuses-case-collision-when-old-case-kept", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			"foo.txt":   "base\n",
			"other.txt": "base\n",
		})
		ours := commitFiles(t, repo, base, map[string]string{"other.txt": "ours\n"})
		// Adds Foo.txt while keeping foo.txt.
		theirs := commitFiles(t, repo, base, map[string]string{"Foo.txt": "collision\n"})
		publish(t, repo, "refs/heads/main", ours, ID{})
		checkoutInitial(t, repo, ours)
		repo = openWithIgnoreCase(t, repo, root, true)

		if _, err := os.Lstat(filepath.Join(root, "Foo.txt")); errors.Is(err, os.ErrNotExist) {
			// Case-sensitive filesystem: both entries can coexist.
			return
		}
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		indexPath := filepath.Join(paths.GitDir, "index")
		beforeIndex := testutil.ReadFile(t, indexPath)

		err = repo.MergeCleanIntoIndex(theirs)
		if err == nil {
			t.Fatal("expected collision error on case-insensitive filesystem")
		}
		if !bytes.Equal(beforeIndex, testutil.ReadFile(t, indexPath)) {
			t.Fatal("failed merge mutated index")
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "foo.txt"))); got != "base\n" {
			t.Fatalf("failed merge mutated worktree: %q", got)
		}
		if _, err := os.Lstat(filepath.Join(paths.GitDir, "MERGE_HEAD")); !os.IsNotExist(err) {
			t.Fatalf("failed merge created MERGE_HEAD: %v", err)
		}
	})
}

func TestMergeSparseCaseCollidingOmissions(t *testing.T) {
	t.Parallel()
	for _, tc := range sparseCaseCollisionEdits {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			r, root, base := setupSparseCaseCollision(t)
			ours := commitFiles(t, r, base, map[string]string{"keep/file": "ours\n"})
			if err := r.Checkout(base, ours); err != nil {
				t.Fatal(err)
			}
			publish(t, r, "refs/heads/main", ours, base)
			theirs := commitFiles(t, r, base, tc.updates, tc.deletes...)

			if err := r.MergeCleanIntoIndex(theirs); err != nil {
				t.Fatalf("MergeCleanIntoIndex: %v", err)
			}
			want := commitFiles(t, r, ours, tc.updates, tc.deletes...)
			assertSparseCaseCollisionIndex(t, r, root, want)
		})
	}
}

func assertExactDiskPath(t *testing.T, root, slashPath string) {
	t.Helper()
	parts := strings.Split(slashPath, "/")
	dir := root
	for _, part := range parts {
		entries, err := os.ReadDir(dir)
		if err != nil {
			t.Fatalf("ReadDir(%q): %v", dir, err)
		}
		found := false
		for _, e := range entries {
			if e.Name() == part {
				found = true
				break
			}
		}
		if !found {
			names := make([]string, len(entries))
			for i, e := range entries {
				names[i] = e.Name()
			}
			t.Fatalf("path %q missing exact component %q in %q (entries: %v)", slashPath, part, dir, names)
		}
		dir = filepath.Join(dir, part)
	}
}

func TestCheckoutFromTreeRestoresStagedMerge(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	base := commitFiles(t, repo, ID{}, map[string]string{
		"keep.txt":   "base\n",
		"modify.txt": "before\n",
		"remove.txt": "to-delete\n",
	})
	ours := commitFiles(t, repo, base, map[string]string{
		"ours.txt": "ours\n",
	})
	theirs := commitFiles(t, repo, base, map[string]string{
		"modify.txt":       "after\n",
		"nested/added.txt": "added\n",
	}, "remove.txt")
	publish(t, repo, "refs/heads/main", ours, ID{})
	checkoutInitial(t, repo, ours)

	if err := repo.MergeCleanIntoIndex(theirs); err != nil {
		t.Fatalf("MergeCleanIntoIndex: %v", err)
	}
	mergedTree, err := repo.IndexTree()
	if err != nil {
		t.Fatalf("IndexTree: %v", err)
	}
	if err := repo.RequireMergeOnly(); err != nil {
		t.Fatalf("RequireMergeOnly during merge: %v", err)
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	cherryPickHead := filepath.Join(paths.GitDir, "CHERRY_PICK_HEAD")
	testutil.WriteFile(t, cherryPickHead, []byte(theirs.String()+"\n"))
	if err := repo.RequireMergeOnly(); err == nil || !strings.Contains(err.Error(), "CHERRY_PICK_HEAD") {
		t.Fatalf("RequireMergeOnly with CHERRY_PICK_HEAD = %v, want CHERRY_PICK_HEAD error", err)
	}
	if err := os.Remove(cherryPickHead); err != nil {
		t.Fatal(err)
	}

	// Refuse to overwrite dirty worktree modifications.
	testutil.WriteFile(t, filepath.Join(root, "modify.txt"), []byte("hook edit\n"))
	if err := repo.CheckoutFromTree(mergedTree, ours); err == nil {
		t.Fatal("CheckoutFromTree overwrote dirty worktree file")
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "modify.txt"))); got != "hook edit\n" {
		t.Fatalf("dirty file changed to %q", got)
	}

	// Restore the clean merged content so CheckoutFromTree succeeds.
	testutil.WriteFile(t, filepath.Join(root, "modify.txt"), []byte("after\n"))
	if err := repo.CheckoutFromTree(mergedTree, ours); err != nil {
		t.Fatalf("CheckoutFromTree: %v", err)
	}
	if err := repo.CleanupOperation(); err != nil {
		t.Fatalf("CleanupOperation: %v", err)
	}
	if err := repo.RequireClean(); err != nil {
		t.Fatalf("RequireClean after restore: %v", err)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "modify.txt"))); got != "before\n" {
		t.Fatalf("modify.txt = %q, want %q", got, "before\n")
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "remove.txt"))); got != "to-delete\n" {
		t.Fatalf("remove.txt = %q, want %q", got, "to-delete\n")
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "ours.txt"))); got != "ours\n" {
		t.Fatalf("ours.txt = %q, want %q", got, "ours\n")
	}
	if _, err := os.Lstat(filepath.Join(root, "nested", "added.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("nested/added.txt still exists: %v", err)
	}
}

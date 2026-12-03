package git

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

func TestEditTreeLeavesIndexAndWorktreeUntouched(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	paths, _ := r.Paths()
	indexPath := filepath.Join(paths.GitDir, "index")
	before := testutil.ReadFile(t, indexPath)
	blob, err := r.WriteBlob([]byte("metadata"))
	if err != nil {
		t.Fatal(err)
	}
	edits := []TreeEdit{{Path: "nested/literal[abc]", ID: blob, Mode: 0100644}, {Path: "content.txt", Mode: 0}, {Path: "link", ID: blob, Mode: 0120000}}
	tree, err := r.EditTree(first, edits)
	if err != nil {
		t.Fatal(err)
	}
	revision, err := r.WriteCommit(tree, []ID{first}, testSignature, testSignature, "edit\n")
	if err != nil {
		t.Fatal(err)
	}
	entry, err := r.Entry(revision, "nested/literal[abc]")
	if err != nil || entry.ID != blob || entry.Mode != 0100644 {
		t.Fatalf("entry: %+v %v", entry, err)
	}
	if _, err := r.Entry(revision, "content.txt"); !HasCode(err, NotFound) {
		t.Fatalf("removed entry: %v", err)
	}
	entry, err = r.Entry(revision, "link")
	if err != nil || entry.Mode != 0120000 {
		t.Fatalf("symlink: %+v %v", entry, err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) || string(testutil.ReadFile(t, filepath.Join(root, "content.txt"))) != "first" {
		t.Fatal("tree edit changed real checkout")
	}
	if _, err := os.Lstat(filepath.Join(root, "nested")); !os.IsNotExist(err) {
		t.Fatalf("created worktree path: %v", err)
	}
	for _, invalid := range [][]TreeEdit{
		{{Path: "../escape", ID: blob, Mode: 0100644}},
		{{Path: "bad", ID: blob, Mode: 0040000}},
		{{Path: "missing", ID: ID{}, Mode: 0100644}},
		{{Path: "duplicate", ID: blob, Mode: 0100644}, {Path: "duplicate", Mode: 0}},
	} {
		if _, err := r.EditTree(first, invalid); err == nil {
			t.Fatalf("accepted invalid edits: %+v", invalid)
		}
	}
	empty, err := r.EditTree(ID{}, nil)
	if err != nil || empty.String() != "4b825dc642cb6eb9a060e54bf8d69288fbee4904" {
		t.Fatalf("empty tree: %s %v", empty, err)
	}
}

func TestEditTreeNestedOperationsAndPruning(t *testing.T) {
	t.Parallel()
	const emptyTreeHex = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"

	r, _ := fixture(t, false)
	blobA, err := r.WriteBlob([]byte("alpha\n"))
	if err != nil {
		t.Fatal(err)
	}
	blobB, err := r.WriteBlob([]byte("beta\n"))
	if err != nil {
		t.Fatal(err)
	}
	blobC, err := r.WriteBlob([]byte("gamma\n"))
	if err != nil {
		t.Fatal(err)
	}
	foreignCommit := ID{0xde, 0xad, 0xbe, 0xef, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16}

	commitTreeRev := func(tree ID, parents ...ID) ID {
		t.Helper()
		rev, err := r.WriteCommit(tree, parents, testSignature, testSignature, "step\n")
		if err != nil {
			t.Fatal(err)
		}
		return rev
	}
	assertEntry := func(rev ID, path string, wantID ID, wantMode uint32) {
		t.Helper()
		entry, err := r.Entry(rev, path)
		if err != nil {
			t.Fatalf("Entry(%q): %v", path, err)
		}
		if entry.ID != wantID || entry.Mode != wantMode {
			t.Fatalf("Entry(%q) = %+v, want ID=%s Mode=%o", path, entry, wantID, wantMode)
		}
	}
	assertAbsent := func(rev ID, path string) {
		t.Helper()
		if entry, err := r.Entry(rev, path); !HasCode(err, NotFound) {
			t.Fatalf("Entry(%q) = %+v, %v; want NotFound", path, entry, err)
		}
	}

	// Deleting a missing path from an empty base produces the empty tree.
	emptyDel, err := r.EditTree(ID{}, []TreeEdit{{Path: "no/such/file.txt", Mode: 0}})
	if err != nil || emptyDel.String() != emptyTreeHex {
		t.Fatalf("delete on empty base = %s, %v; want %s", emptyDel, err, emptyTreeHex)
	}

	// Build a multi-level tree from scratch, including executable, symlink, and
	// a gitlink whose commit OID does not exist in this repository's ODB.
	tree1, err := r.EditTree(ID{}, []TreeEdit{
		{Path: "root.txt", ID: blobA, Mode: 0100644},
		{Path: "Case.md", ID: blobA, Mode: 0100644},
		{Path: "a/b/c/only.txt", ID: blobA, Mode: 0100644},
		{Path: "a/keep/stay.txt", ID: blobA, Mode: 0100644},
		{Path: "x/y/one.txt", ID: blobA, Mode: 0100644},
		{Path: "x/y/two.txt", ID: blobB, Mode: 0100755},
		{Path: "submod", ID: foreignCommit, Mode: 0160000},
	})
	if err != nil {
		t.Fatal(err)
	}
	rev1 := commitTreeRev(tree1)
	assertEntry(rev1, "root.txt", blobA, 0100644)
	assertEntry(rev1, "a/b/c/only.txt", blobA, 0100644)
	assertEntry(rev1, "a/keep/stay.txt", blobA, 0100644)
	assertEntry(rev1, "x/y/one.txt", blobA, 0100644)
	assertEntry(rev1, "x/y/two.txt", blobB, 0100755)
	assertEntry(rev1, "submod", foreignCommit, 0160000)

	// Nil edits and no-op edits preserve the exact base tree OID.
	unchanged, err := r.EditTree(rev1, nil)
	if err != nil || unchanged != tree1 {
		t.Fatalf("EditTree(rev1, nil) = %s, %v; want %s", unchanged, err, tree1)
	}
	noopTree, err := r.EditTree(rev1, []TreeEdit{
		{Path: "root.txt", ID: blobA, Mode: 0100644},
		{Path: "missing.txt", Mode: 0},
		{Path: "missing/nested.txt", Mode: 0},
		// Deleting a directory path or a path underneath a file is a no-op.
		{Path: "a", Mode: 0},
		{Path: "a/keep", Mode: 0},
		{Path: "root.txt/child", Mode: 0},
	})
	if err != nil || noopTree != tree1 {
		t.Fatalf("no-op EditTree = %s, %v; want %s", noopTree, err, tree1)
	}

	// Overwrite content, change mode only, add nested file, do case-only rename,
	// delete a file with a surviving sibling, and prune an emptied nested branch.
	tree2, err := r.EditTree(rev1, []TreeEdit{
		{Path: "x/y/one.txt", ID: blobC, Mode: 0100644},
		{Path: "x/y/two.txt", ID: blobB, Mode: 0120000},
		{Path: "newdir/deep/added.txt", ID: blobC, Mode: 0100755},
		{Path: "Case.md", Mode: 0},
		{Path: "case.md", ID: blobB, Mode: 0100644},
		{Path: "a/b/c/only.txt", Mode: 0},
	})
	if err != nil {
		t.Fatal(err)
	}
	rev2 := commitTreeRev(tree2, rev1)
	assertEntry(rev2, "x/y/one.txt", blobC, 0100644)
	assertEntry(rev2, "x/y/two.txt", blobB, 0120000)
	assertEntry(rev2, "newdir/deep/added.txt", blobC, 0100755)
	assertAbsent(rev2, "Case.md")
	assertEntry(rev2, "case.md", blobB, 0100644)
	// a/b/c and a/b must be pruned while a/keep/stay.txt survives.
	assertAbsent(rev2, "a/b/c/only.txt")
	assertAbsent(rev2, "a/b/c")
	assertAbsent(rev2, "a/b")
	assertEntry(rev2, "a/keep/stay.txt", blobA, 0100644)

	// Atomic file -> directory replacement (both edit orders).
	for _, edits := range [][]TreeEdit{
		{{Path: "root.txt", Mode: 0}, {Path: "root.txt/nested.txt", ID: blobB, Mode: 0100644}},
		{{Path: "root.txt/nested.txt", ID: blobB, Mode: 0100644}, {Path: "root.txt", Mode: 0}},
	} {
		replacedTree, err := r.EditTree(rev2, edits)
		if err != nil {
			t.Fatalf("file->dir replacement %+v: %v", edits, err)
		}
		replacedRev := commitTreeRev(replacedTree, rev2)
		assertEntry(replacedRev, "root.txt/nested.txt", blobB, 0100644)
	}

	// Atomic directory -> file replacement when all files in the directory are deleted (both orders).
	for _, edits := range [][]TreeEdit{
		{{Path: "a/keep/stay.txt", Mode: 0}, {Path: "a", ID: blobC, Mode: 0100644}},
		{{Path: "a", ID: blobC, Mode: 0100644}, {Path: "a/keep/stay.txt", Mode: 0}},
	} {
		replacedTree, err := r.EditTree(rev2, edits)
		if err != nil {
			t.Fatalf("dir->file replacement %+v: %v", edits, err)
		}
		replacedRev := commitTreeRev(replacedTree, rev2)
		assertEntry(replacedRev, "a", blobC, 0100644)
		assertAbsent(replacedRev, "a/keep/stay.txt")
	}

	// Deleting the last remaining file in a nested tree collapses all the way to the empty tree.
	singleTree, err := r.EditTree(ID{}, []TreeEdit{{Path: "deep/nested/solo.txt", ID: blobA, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	singleRev := commitTreeRev(singleTree)
	emptiedTree, err := r.EditTree(singleRev, []TreeEdit{{Path: "deep/nested/solo.txt", Mode: 0}})
	if err != nil || emptiedTree.String() != emptyTreeHex {
		t.Fatalf("pruned to empty = %s, %v; want %s", emptiedTree, err, emptyTreeHex)
	}
}

func TestEditTreeValidationAndConflicts(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blobA, err := r.WriteBlob([]byte("alpha\n"))
	if err != nil {
		t.Fatal(err)
	}
	blobB, err := r.WriteBlob([]byte("beta\n"))
	if err != nil {
		t.Fatal(err)
	}

	baseTree, err := r.EditTree(ID{}, []TreeEdit{
		{Path: "file.txt", ID: blobA, Mode: 0100644},
		{Path: "dir/one.txt", ID: blobA, Mode: 0100644},
		{Path: "dir/two.txt", ID: blobA, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	base, err := r.WriteCommit(baseTree, nil, testSignature, testSignature, "base\n")
	if err != nil {
		t.Fatal(err)
	}

	missingOID := ID{0x11, 0x22, 0x33, 0x44, 0x55}
	cases := []struct {
		name  string
		edits []TreeEdit
	}{
		{"empty path", []TreeEdit{{Path: "", ID: blobA, Mode: 0100644}}},
		{"leading slash", []TreeEdit{{Path: "/abs.txt", ID: blobA, Mode: 0100644}}},
		{"trailing slash", []TreeEdit{{Path: "dir/", ID: blobA, Mode: 0100644}}},
		{"empty segment", []TreeEdit{{Path: "a//b", ID: blobA, Mode: 0100644}}},
		{"dot segment", []TreeEdit{{Path: "a/./b", ID: blobA, Mode: 0100644}}},
		{"dotdot segment", []TreeEdit{{Path: "a/../b", ID: blobA, Mode: 0100644}}},
		{"dotgit segment", []TreeEdit{{Path: ".git/config", ID: blobA, Mode: 0100644}}},
		{"dotgit case-insensitive", []TreeEdit{{Path: "sub/.GIT/x", ID: blobA, Mode: 0100644}}},
		{"nul byte", []TreeEdit{{Path: "a\x00b", ID: blobA, Mode: 0100644}}},
		{"duplicate top-level", []TreeEdit{{Path: "dup.txt", ID: blobA, Mode: 0100644}, {Path: "dup.txt", ID: blobB, Mode: 0100644}}},
		{"duplicate nested", []TreeEdit{{Path: "a/b.txt", ID: blobA, Mode: 0100644}, {Path: "a/b.txt", Mode: 0}}},
		{"mode tree", []TreeEdit{{Path: "bad", ID: baseTree, Mode: 0040000}}},
		{"mode invalid", []TreeEdit{{Path: "bad", ID: blobA, Mode: 0100600}}},
		{"zero oid", []TreeEdit{{Path: "missing", ID: ID{}, Mode: 0100644}}},
		{"missing oid", []TreeEdit{{Path: "missing", ID: missingOID, Mode: 0100644}}},
		{"tree oid as blob", []TreeEdit{{Path: "wrong-type", ID: baseTree, Mode: 0100644}}},
		{"commit oid as blob", []TreeEdit{{Path: "wrong-type", ID: base, Mode: 0100644}}},
		{"conflict among edits file then child", []TreeEdit{
			{Path: "conflict", ID: blobA, Mode: 0100644},
			{Path: "conflict/child.txt", ID: blobB, Mode: 0100644},
		}},
		{"conflict among edits child then file", []TreeEdit{
			{Path: "conflict/child.txt", ID: blobB, Mode: 0100644},
			{Path: "conflict", ID: blobA, Mode: 0100644},
		}},
		{"conflict among edits file then deep child", []TreeEdit{
			{Path: "conflict", ID: blobA, Mode: 0100644},
			{Path: "conflict/a/b/c.txt", ID: blobB, Mode: 0100644},
		}},
		{"conflict among edits deep child then file", []TreeEdit{
			{Path: "conflict/a/b/c.txt", ID: blobB, Mode: 0100644},
			{Path: "conflict", ID: blobA, Mode: 0100644},
		}},
		{"conflict base file vs child", []TreeEdit{{Path: "file.txt/child.txt", ID: blobB, Mode: 0100644}}},
		{"conflict base file vs deep child", []TreeEdit{{Path: "file.txt/a/b.txt", ID: blobB, Mode: 0100644}}},
		{"conflict base dir vs file", []TreeEdit{{Path: "dir", ID: blobB, Mode: 0100644}}},
		{"conflict base dir partially emptied vs file", []TreeEdit{
			{Path: "dir/one.txt", Mode: 0},
			{Path: "dir", ID: blobB, Mode: 0100644},
		}},
	}
	for _, tc := range cases {
		if _, err := r.EditTree(base, tc.edits); err == nil {
			t.Fatalf("%s: expected error, got nil", tc.name)
		}
	}

	// Missing base commit fails with both nil and non-nil edits.
	if _, err := r.EditTree(missingOID, nil); err == nil {
		t.Fatal("EditTree(missingBase, nil): expected error, got nil")
	}
	if _, err := r.EditTree(missingOID, []TreeEdit{{Path: "ok.txt", ID: blobA, Mode: 0100644}}); err == nil {
		t.Fatal("EditTree(missingBase, edits): expected error, got nil")
	}

	// Closed repository returns ErrClosed.
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	closed, err := Open(paths.GitDir)
	if err != nil {
		t.Fatal(err)
	}
	closed.Close()
	if _, err := closed.EditTree(base, nil); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed EditTree: got %v, want ErrClosed", err)
	}
}

func TestEditTreeRejectsBaseConflictsWithoutWritingLooseObjects(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	blob, err := r.WriteBlob([]byte("content\n"))
	if err != nil {
		t.Fatal(err)
	}
	subtree, err := r.WriteTree([]TreeEntry{
		{Name: "one.txt", ID: blob, Mode: 0100644},
		{Name: "two.txt", ID: blob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	// Write the root directly so it can also reference an absent tree and a
	// blob mislabeled as a tree.
	baseTree := writeLooseObject(t, paths.CommonDir, "tree", bytes.Join([][]byte{
		rawTreeEntry("40000", "aaa", subtree),
		rawTreeEntry("40000", "zzz-dir", subtree),
		rawTreeEntry("100644", "zzz-file", blob),
		rawTreeEntry("40000", "zzz-missing", ID{0x42}),
		rawTreeEntry("40000", "zzz-wrong-type", blob),
	}, nil))
	base, err := r.WriteCommit(baseTree, nil, testSignature, testSignature, "base\n")
	if err != nil {
		t.Fatal(err)
	}

	objects := filepath.Join(paths.CommonDir, "objects")
	looseFiles := func(t *testing.T) []string {
		t.Helper()
		var files []string
		if err := filepath.WalkDir(objects, func(path string, entry os.DirEntry, err error) error {
			if err == nil && !entry.IsDir() {
				files = append(files, path)
			}
			return err
		}); err != nil {
			t.Fatal(err)
		}
		return files
	}
	for _, tc := range []struct {
		name       string
		edits      []TreeEdit
		wantErr    string
		wantLookup bool
	}{
		{
			name:    "replace-dir",
			edits:   []TreeEdit{{Path: "zzz-dir", ID: blob, Mode: 0100644}},
			wantErr: `file/directory conflict: cannot replace directory "zzz-dir" with file`,
		},
		{
			name:    "replace-partially-emptied-dir",
			edits:   []TreeEdit{{Path: "zzz-dir", ID: blob, Mode: 0100644}, {Path: "zzz-dir/one.txt"}},
			wantErr: `file/directory conflict: cannot replace directory "zzz-dir" with file`,
		},
		{
			name:    "create-dir-over-file",
			edits:   []TreeEdit{{Path: "zzz-file/child.txt", ID: blob, Mode: 0100644}},
			wantErr: `file/directory conflict: cannot create directory "zzz-file" over existing file`,
		},
		{
			name:    "create-nested-dir-over-file",
			edits:   []TreeEdit{{Path: "zzz-dir/one.txt/child.txt", ID: blob, Mode: 0100644}},
			wantErr: `file/directory conflict: cannot create directory "zzz-dir/one.txt" over existing file`,
		},
		{
			name:       "missing-subtree",
			edits:      []TreeEdit{{Path: "zzz-missing/child.txt", ID: blob, Mode: 0100644}},
			wantLookup: true,
		},
		{
			name:       "wrong-subtree-type",
			edits:      []TreeEdit{{Path: "zzz-wrong-type/child.txt", ID: blob, Mode: 0100644}},
			wantLookup: true,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			before := looseFiles(t)
			// The valid sibling sorts first and would write a new subtree
			// before the conflicting edit was reached without prevalidation.
			edits := append([]TreeEdit{{Path: "aaa/" + tc.name + ".txt", ID: blob, Mode: 0100644}}, tc.edits...)
			_, err := r.EditTree(base, edits)
			if tc.wantLookup {
				var native *Error
				if !errors.As(err, &native) || native.Operation != "lookup subtree" {
					t.Errorf("EditTree = %v, want subtree lookup error", err)
				}
			} else if err == nil || err.Error() != tc.wantErr {
				t.Errorf("EditTree = %v, want %q", err, tc.wantErr)
			}
			if after := looseFiles(t); !reflect.DeepEqual(before, after) {
				t.Errorf("EditTree changed loose object files: before %d, after %d", len(before), len(after))
			}
		})
	}
}

func TestEditTreeRetainsUntouchedSiblingSubtreesWithoutODBProbe(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blobA, err := r.WriteBlob([]byte("touched-v1\n"))
	if err != nil {
		t.Fatal(err)
	}
	blobB, err := r.WriteBlob([]byte("touched-v2\n"))
	if err != nil {
		t.Fatal(err)
	}
	untouchedBlob, err := r.WriteBlob([]byte("untouched-secret\n"))
	if err != nil {
		t.Fatal(err)
	}

	baseTree, err := r.EditTree(ID{}, []TreeEdit{
		{Path: "touched/file.txt", ID: blobA, Mode: 0100644},
		{Path: "untouched/sub/secret.txt", ID: untouchedBlob, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	base, err := r.WriteCommit(baseTree, nil, testSignature, testSignature, "seed\n")
	if err != nil {
		t.Fatal(err)
	}
	untouchedEntry, err := r.Entry(base, "untouched")
	if err != nil || untouchedEntry.Mode != 0040000 {
		t.Fatalf("untouched entry: %+v, %v", untouchedEntry, err)
	}

	// Remove the loose objects for the untouched subtree and its nested blob.
	// Any index round-trip or full-tree ODB probe would fail here; targeted
	// treebuilder updates must retain the untouched subtree OID without reading
	// or probing it.
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	for _, oid := range []ID{untouchedEntry.ID, untouchedBlob} {
		hex := oid.String()
		objPath := filepath.Join(paths.GitDir, "objects", hex[:2], hex[2:])
		if err := os.Remove(objPath); err != nil {
			t.Fatalf("remove loose object %s: %v", objPath, err)
		}
	}

	// Reopen repository to avoid any cached object handle in libgit2.
	fresh, err := Open(paths.GitDir)
	if err != nil {
		t.Fatal(err)
	}
	defer fresh.Close()

	updatedTree, err := fresh.EditTree(base, []TreeEdit{
		{Path: "touched/file.txt", ID: blobB, Mode: 0100644},
		{Path: "touched/added.txt", ID: blobA, Mode: 0100644},
	})
	if err != nil {
		t.Fatalf("EditTree with missing untouched sibling objects: %v", err)
	}
	updatedRev, err := fresh.WriteCommit(updatedTree, []ID{base}, testSignature, testSignature, "update touched\n")
	if err != nil {
		t.Fatal(err)
	}
	gotUntouched, err := fresh.Entry(updatedRev, "untouched")
	if err != nil || gotUntouched.ID != untouchedEntry.ID || gotUntouched.Mode != 0040000 {
		t.Fatalf("untouched entry after edit = %+v, %v; want %+v", gotUntouched, err, untouchedEntry)
	}
	gotTouched, err := fresh.Entry(updatedRev, "touched/file.txt")
	if err != nil || gotTouched.ID != blobB {
		t.Fatalf("touched/file.txt = %+v, %v; want %s", gotTouched, err, blobB)
	}
	gotAdded, err := fresh.Entry(updatedRev, "touched/added.txt")
	if err != nil || gotAdded.ID != blobA {
		t.Fatalf("touched/added.txt = %+v, %v; want %s", gotAdded, err, blobA)
	}
}

func TestIsolatedIndexPreservesUnrelatedStaging(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	paths, _ := r.Paths()
	real := filepath.Join(paths.GitDir, "index")
	before := testutil.ReadFile(t, real)
	isolated := filepath.Join(paths.GitDir, "private-index")
	testutil.WriteFile(t, isolated, before)
	blob, err := r.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	if err := r.EditIndexFile(isolated, ID{}, []TreeEdit{{Path: "unrelated", ID: blob, Mode: 0100755}}); err != nil {
		t.Fatal(err)
	}
	if err := r.EditIndexFile(isolated, ID{}, []TreeEdit{{Path: "EXAMPLE-1 task.md", ID: blob, Mode: 0100644}}); err != nil {
		t.Fatal(err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, real)) {
		t.Fatal("isolated edit changed real index")
	}
	if err := os.Rename(isolated, real); err != nil {
		t.Fatal(err)
	}
	entries, err := r.IndexEntries()
	if err != nil || len(entries) != 3 {
		t.Fatalf("entries: %+v %v", entries, err)
	}
	if entries[2].Path != "unrelated" || entries[2].Mode != 0100755 || entries[2].ID != blob {
		t.Fatalf("lost unrelated staged entry: %+v", entries)
	}
	if err := r.EditIndexFile(real, ID{}, nil); err == nil {
		t.Fatal("accepted real index")
	}
	if err := r.EditIndexFile(isolated, first, nil); err != nil {
		t.Fatal(err)
	}
	if err := r.EditIndexFile(isolated, first, nil); err == nil {
		t.Fatal("replaced existing nonempty isolated index")
	}
}

func TestIsolatedIndexPreservesConflictStagesAndFlags(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blob, err := r.WriteBlob([]byte("fixture"))
	if err != nil {
		t.Fatal(err)
	}
	paths, _ := r.Paths()
	real := sparseIndexFixture(t, r, []IndexEntry{
		{Path: "assumed", ID: blob, Mode: 0100644, AssumeValid: true},
		{Path: "conflict", ID: blob, Mode: 0100644, Stage: 1},
		{Path: "conflict", ID: blob, Mode: 0100644, Stage: 2},
		{Path: "conflict", ID: blob, Mode: 0100644, Stage: 3},
		{Path: "skipped", ID: blob, Mode: 0100644, SkipWorktree: true},
		{Path: "zz-intent", ID: blob, Mode: 0100644, IntentToAdd: true},
	})
	before, err := r.IndexEntries()
	if err != nil || len(before) != 6 || !before[5].IntentToAdd || !before[0].AssumeValid || before[1].Stage != 1 || before[2].Stage != 2 || before[3].Stage != 3 || !before[4].SkipWorktree {
		t.Fatalf("fixture: %+v %v", before, err)
	}
	isolated := filepath.Join(paths.GitDir, "isolated")
	testutil.WriteFile(t, isolated, testutil.ReadFile(t, real))
	if err := r.EditIndexFile(isolated, ID{}, []TreeEdit{{Path: "z-task", ID: blob, Mode: 0100644}}); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(isolated, real); err != nil {
		t.Fatal(err)
	}
	after, err := r.IndexEntries()
	if err != nil || len(after) != 7 || !reflect.DeepEqual(before[:5], after[:5]) || !reflect.DeepEqual(before[5], after[6]) {
		t.Fatalf("lost index state: %+v %v", after, err)
	}
}

func TestIsolatedIndexRejectsFilesystemAliases(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	paths, _ := r.Paths()
	real := filepath.Join(paths.GitDir, "index")
	before := testutil.ReadFile(t, real)
	parentAlias := filepath.Join(t.TempDir(), "gitdir")
	if err := os.Symlink(paths.GitDir, parentAlias); err != nil {
		t.Fatal(err)
	}
	symlink := filepath.Join(paths.GitDir, "index-symlink")
	if err := os.Symlink(real, symlink); err != nil {
		t.Fatal(err)
	}
	hardlink := filepath.Join(paths.GitDir, "index-hardlink")
	if err := os.Link(real, hardlink); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{filepath.Join(parentAlias, "index"), symlink, hardlink} {
		if err := r.EditIndexFile(path, ID{}, []TreeEdit{{Path: "content.txt", Mode: 0}}); err == nil {
			t.Fatalf("accepted real index alias: %s", path)
		}
		if !bytes.Equal(before, testutil.ReadFile(t, real)) {
			t.Fatal("modified real index via alias")
		}
	}
	if err := os.Remove(real); err != nil {
		t.Fatal(err)
	}
	if err := r.EditIndexFile(filepath.Join(parentAlias, "index"), first, nil); err == nil {
		t.Fatal("created absent real index through aliased parent")
	}
	if _, err := os.Stat(real); !os.IsNotExist(err) {
		t.Fatalf("created real index: %v", err)
	}
	empty := filepath.Join(paths.GitDir, "empty-index")
	if err := r.EditIndexFile(empty, ID{}, nil); err != nil {
		t.Fatal(err)
	}
	emptyBefore := testutil.ReadFile(t, empty)
	if err := r.EditIndexFile(empty, first, nil); err == nil {
		t.Fatal("replaced existing empty index with a base tree")
	}
	if !bytes.Equal(emptyBefore, testutil.ReadFile(t, empty)) {
		t.Fatal("modified existing empty index on refusal")
	}
}

func TestSafeCheckoutPreservesDirtyAndIgnoredFiles(t *testing.T) {
	t.Parallel()
	for _, obstruction := range []string{"dirty", "untracked", "ignored"} {
		t.Run(obstruction, func(t *testing.T) {
			t.Parallel()
			r, root := fixture(t, false)
			first := commit(t, r, "first")
			publish(t, r, "refs/heads/main", first, ID{})
			checkoutInitial(t, r, first)
			path := "content.txt"
			if obstruction != "dirty" {
				path = "obstruction"
			}
			if obstruction == "ignored" {
				testutil.WriteFile(t, filepath.Join(root, ".gitignore"), []byte("obstruction\n"))
			}
			testutil.WriteFile(t, filepath.Join(root, path), []byte("precious"))
			blob, err := r.WriteBlob([]byte("new"))
			if err != nil {
				t.Fatal(err)
			}
			tree, err := r.EditTree(first, []TreeEdit{{Path: path, ID: blob, Mode: 0100644}})
			if err != nil {
				t.Fatal(err)
			}
			second, err := r.WriteCommit(tree, []ID{first}, testSignature, testSignature, "second\n")
			if err != nil {
				t.Fatal(err)
			}
			paths, _ := r.Paths()
			index := filepath.Join(paths.GitDir, "index")
			before := testutil.ReadFile(t, index)
			if err := r.Checkout(first, second); err == nil {
				t.Fatal("overwrote obstruction")
			}
			if string(testutil.ReadFile(t, filepath.Join(root, path))) != "precious" {
				t.Fatal("lost local content")
			}
			if !bytes.Equal(before, testutil.ReadFile(t, index)) {
				t.Fatal("failed checkout changed index")
			}
			expectRef(t, r, "refs/heads/main", first)
		})
	}
}

func TestStatusPathsAndFlaggedIndexFiltersCleanEntries(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	blob, err := r.WriteBlob([]byte("fixture"))
	if err != nil {
		t.Fatal(err)
	}

	// Clean index returns nil without error.
	cleanEntries := make([]IndexEntry, 0, 20)
	for i := range 20 {
		cleanEntries = append(cleanEntries, IndexEntry{
			Path: fmt.Sprintf("clean-%02d.txt", i),
			ID:   blob,
			Mode: 0100644,
		})
	}
	indexPath := sparseIndexFixture(t, r, cleanEntries)
	before := testutil.ReadFile(t, indexPath)
	changes, flagged, err := r.StatusPathsAndFlaggedIndex(nil, true)
	if err != nil || len(changes) != 0 || len(flagged) != 0 {
		t.Fatalf("clean StatusPathsAndFlaggedIndex: changes=%+v flagged=%+v err=%v", changes, flagged, err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("StatusPathsAndFlaggedIndex modified index bytes")
	}

	// Mixed index with > 64 flagged entries exercises the overflow allocation
	// path while excluding all clean entries.
	mixed := make([]IndexEntry, 0, 160)
	want := make([]IndexEntry, 0, 80)
	for i := range 80 {
		clean := IndexEntry{Path: fmt.Sprintf("a-clean-%03d.txt", i), ID: blob, Mode: 0100644}
		mixed = append(mixed, clean)
		var entry IndexEntry
		switch i % 4 {
		case 0:
			entry = IndexEntry{Path: fmt.Sprintf("b-flagged-%03d.txt", i), ID: blob, Mode: 0100644, AssumeValid: true}
		case 1:
			entry = IndexEntry{Path: fmt.Sprintf("b-flagged-%03d.txt", i), ID: blob, Mode: 0100644, SkipWorktree: true}
		case 2:
			entry = IndexEntry{Path: fmt.Sprintf("b-flagged-%03d.txt", i), ID: blob, Mode: 0100644, IntentToAdd: true}
		case 3:
			entry = IndexEntry{Path: fmt.Sprintf("b-flagged-%03d.txt", i), ID: blob, Mode: 0100644, Stage: 2}
		}
		mixed = append(mixed, entry)
		want = append(want, entry)
	}
	sparseIndexFixture(t, r, mixed)
	changes, flagged, err = r.StatusPathsAndFlaggedIndex(nil, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(changes) != 0 {
		t.Fatalf("empty paths StatusPathsAndFlaggedIndex returned changes: %+v", changes)
	}
	if !reflect.DeepEqual(flagged, want) {
		t.Fatalf("StatusPathsAndFlaggedIndex got %d entries, want %d\ngot:  %+v\nwant: %+v", len(flagged), len(want), flagged[:min(3, len(flagged))], want[:min(3, len(want))])
	}
}

func TestStatusAndIndexAuditReportsFlagsAndGitlinks(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)

	// Missing index on unborn repo reports an empty audit without error.
	changes, audit, err := r.StatusAndIndexAudit(false)
	if err != nil || len(changes) != 0 || audit != (IndexAudit{}) {
		t.Fatalf("missing index StatusAndIndexAudit = changes=%+v audit=%+v err=%v; want zero", changes, audit, err)
	}

	blob, err := r.WriteBlob([]byte("fixture"))
	if err != nil {
		t.Fatal(err)
	}
	subCommit := commit(t, r, "submodule-target")

	// Clean index returns zero audit and leaves index bytes untouched.
	cleanEntries := make([]IndexEntry, 0, 32)
	for i := range 32 {
		cleanEntries = append(cleanEntries, IndexEntry{
			Path: fmt.Sprintf("dir-%02d/clean-%02d.txt", i/4, i),
			ID:   blob,
			Mode: 0100644,
		})
	}
	indexPath := sparseIndexFixture(t, r, cleanEntries)
	before := testutil.ReadFile(t, indexPath)
	_, audit, err = r.StatusAndIndexAudit(false)
	if err != nil || audit != (IndexAudit{}) {
		t.Fatalf("clean StatusAndIndexAudit = %+v, %v; want zero", audit, err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("StatusAndIndexAudit modified index bytes")
	}

	// Individual flags and gitlinks are reported accurately without leaking into
	// unrelated fields, while intent-to-add and conflict entries surface via changes.
	cases := []struct {
		name           string
		entries        []IndexEntry
		wantAudit      IndexAudit
		wantChanged    []string
		wantConflicted []string
	}{
		{
			name: "assume-valid-first-path",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-first-assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
				{Path: "c-second-assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
			},
			wantAudit: IndexAudit{HasAssumeValid: true, AssumeValidPath: "b-first-assumed.txt"},
		},
		{
			name: "skip-worktree",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-skipped.txt", ID: blob, Mode: 0100644, SkipWorktree: true},
			},
			wantAudit: IndexAudit{HasSkipWorktree: true},
		},
		{
			name: "intent-to-add",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-intent.txt", ID: blob, Mode: 0100644, IntentToAdd: true},
			},
			wantAudit:   IndexAudit{},
			wantChanged: []string{"b-intent.txt"},
		},
		{
			name: "conflict-stage",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-conflict.txt", ID: blob, Mode: 0100644, Stage: 2},
			},
			wantAudit:      IndexAudit{},
			wantConflicted: []string{"b-conflict.txt"},
		},
		{
			name: "gitlink",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "submod", ID: subCommit, Mode: 0160000},
			},
			wantAudit: IndexAudit{HasGitlink: true},
		},
		{
			name: "combined",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
				{Path: "c-conflict.txt", ID: blob, Mode: 0100644, Stage: 1},
				{Path: "c-conflict.txt", ID: blob, Mode: 0100644, Stage: 3},
				{Path: "d-intent.txt", ID: blob, Mode: 0100644, IntentToAdd: true},
				{Path: "e-skipped.txt", ID: blob, Mode: 0100644, SkipWorktree: true},
				{Path: "f-submod", ID: subCommit, Mode: 0160000},
			},
			wantAudit: IndexAudit{
				HasAssumeValid:  true,
				AssumeValidPath: "b-assumed.txt",
				HasSkipWorktree: true,
				HasGitlink:      true,
			},
			wantChanged:    []string{"d-intent.txt"},
			wantConflicted: []string{"c-conflict.txt"},
		},
	}
	for _, tc := range cases {
		sparseIndexFixture(t, r, tc.entries)
		gotChanges, gotAudit, err := r.StatusAndIndexAudit(false)
		if err != nil {
			t.Fatalf("%s: StatusAndIndexAudit error: %v", tc.name, err)
		}
		if gotAudit != tc.wantAudit {
			t.Fatalf("%s: StatusAndIndexAudit = %+v, want %+v", tc.name, gotAudit, tc.wantAudit)
		}
		changeByPath := make(map[string]Status, len(gotChanges))
		for _, ch := range gotChanges {
			changeByPath[ch.Path] = ch.Status
		}
		for _, path := range tc.wantChanged {
			if changeByPath[path] == 0 {
				t.Fatalf("%s: StatusAndIndexAudit missing change for %q in %+v", tc.name, path, gotChanges)
			}
		}
		for _, path := range tc.wantConflicted {
			if changeByPath[path]&Conflicted == 0 {
				t.Fatalf("%s: StatusAndIndexAudit missing Conflicted for %q in %+v", tc.name, path, gotChanges)
			}
		}
	}

	// Atomically replacing the index on disk is immediately observed.
	replacement := filepath.Join(filepath.Dir(indexPath), "replacement-audit-index")
	if err := os.WriteFile(replacement, before, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, indexPath); err != nil {
		t.Fatal(err)
	}
	_, audit, err = r.StatusAndIndexAudit(false)
	if err != nil || audit != (IndexAudit{}) {
		t.Fatalf("post-replacement StatusAndIndexAudit = %+v, %v; want zero", audit, err)
	}
}

func TestReadRegularFilePreallocatesIndexBuffer(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	for _, size := range []int{0, 64, 256 << 10} {
		path := filepath.Join(dir, fmt.Sprintf("payload-%d.bin", size))
		want := bytes.Repeat([]byte("a"), size)
		testutil.WriteFile(t, path, want)

		got, err := readRegularFile(path)
		if err != nil {
			t.Fatalf("readRegularFile(size=%d): %v", size, err)
		}
		if !bytes.Equal(got, want) {
			t.Fatalf("readRegularFile(size=%d): content mismatch (len=%d)", size, len(got))
		}
		if cap(got) != size+1 {
			t.Fatalf("readRegularFile(size=%d): cap=%d, want %d", size, cap(got), size+1)
		}
	}

	// Concurrent growth after fstat still reads the entire file.
	growingPath := filepath.Join(dir, "growing.bin")
	initial := bytes.Repeat([]byte("x"), 128)
	testutil.WriteFile(t, growingPath, initial)
	file, staleInfo, err := openRegularFile(growingPath)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	extra := bytes.Repeat([]byte("y"), 4096)
	appended := append(append([]byte(nil), initial...), extra...)
	testutil.WriteFile(t, growingPath, appended)
	got, err := state.ReadPreallocated(file, staleInfo.Size())
	if err != nil {
		t.Fatalf("state.ReadPreallocated(growing): %v", err)
	}
	if !bytes.Equal(got, appended) {
		t.Fatalf("state.ReadPreallocated(growing): got len=%d, want %d", len(got), len(appended))
	}

	// Non-regular files remain rejected without following symlinks.
	target := filepath.Join(dir, "target.bin")
	testutil.WriteFile(t, target, []byte("ok"))
	link := filepath.Join(dir, "link.bin")
	if err := os.Symlink(target, link); err != nil {
		t.Fatal(err)
	}
	if _, err := readRegularFile(link); !errors.Is(err, errNotRegularFile) {
		t.Fatalf("readRegularFile(symlink) = %v, want errNotRegularFile", err)
	}
	if _, err := readRegularFile(dir); !errors.Is(err, errNotRegularFile) {
		t.Fatalf("readRegularFile(dir) = %v, want errNotRegularFile", err)
	}
}

func TestValidateIndexFormatCacheSettledReuseAndInvalidation(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	indexPath := filepath.Join(dir, "index")
	indexFixture(t, indexPath, 2, "", ID{})
	canonical := canonicalIndexFormatPath(indexPath)

	info, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}

	var now time.Time
	cache := &indexFormatCache{now: func() time.Time { return now }}
	readCount := func() uint64 {
		cache.mu.Lock()
		defer cache.mu.Unlock()
		return cache.reads
	}
	hasEntry := func(key string) bool {
		cache.mu.Lock()
		defer cache.mu.Unlock()
		_, ok := cache.entries[key]
		return ok
	}

	// Racy-stat timestamps (age 0, half-margin, exact boundary, and future)
	// must read and validate every time without caching.
	for i, ts := range []time.Time{
		info.ModTime(),
		info.ModTime().Add(state.RacyStatMargin / 2),
		info.ModTime().Add(state.RacyStatMargin),
		info.ModTime().Add(-time.Second),
	} {
		now = ts
		if err := cache.validate(indexPath); err != nil {
			t.Fatalf("racy call %d: %v", i, err)
		}
		if got := readCount(); got != uint64(i+1) {
			t.Fatalf("racy call %d: reads=%d, want %d", i, got, i+1)
		}
		if hasEntry(canonical) {
			t.Fatalf("racy call %d: unexpectedly cached unsettled index", i)
		}
	}

	// Backdating mtime leaves ctime fresh; must still refuse to cache while
	// ctime is within the racy-stat window.
	past := info.ModTime().Add(-time.Hour)
	if err := os.Chtimes(indexPath, past, past); err != nil {
		t.Fatal(err)
	}
	now = time.Now()
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("backdated mtime fresh ctime: %v", err)
	}
	if got := readCount(); got != 5 || hasEntry(canonical) {
		t.Fatalf("backdated mtime fresh ctime: reads=%d cached=%v, want 5/false", got, hasEntry(canonical))
	}

	// Once settled past RacyStatMargin, one full read populates the cache and
	// subsequent calls via direct, uncleaned, and symlinked-parent paths hit.
	chtimedInfo, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("settling validate: %v", err)
	}
	if got := readCount(); got != 6 || !hasEntry(canonical) {
		t.Fatalf("settling validate: reads=%d cached=%v, want 6/true", got, hasEntry(canonical))
	}

	parentAlias := filepath.Join(t.TempDir(), "dir-alias")
	if err := os.Symlink(dir, parentAlias); err != nil {
		t.Fatal(err)
	}
	for _, alias := range []string{
		indexPath,
		filepath.Join(dir, ".", "index"),
		filepath.Join(parentAlias, "index"),
	} {
		if err := cache.validate(alias); err != nil {
			t.Fatalf("settled hit (%s): %v", alias, err)
		}
		if got := readCount(); got != 6 {
			t.Fatalf("settled hit (%s): reads=%d, want 6", alias, got)
		}
	}

	// Clock regression into the racy window forces re-read and evicts entry.
	now = chtimedInfo.ModTime()
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("backward clock validate: %v", err)
	}
	if got := readCount(); got != 7 || hasEntry(canonical) {
		t.Fatalf("backward clock validate: reads=%d cached=%v, want 7/false", got, hasEntry(canonical))
	}

	// Re-settle before testing modification invalidation.
	now = testutil.SettledAfter(chtimedInfo, state.RacyStatMargin)
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("re-settle validate: %v", err)
	}
	if got := readCount(); got != 8 || !hasEntry(canonical) {
		t.Fatalf("re-settle validate: reads=%d cached=%v, want 8/true", got, hasEntry(canonical))
	}

	// In-place overwrite preserving size and restoring old mtime still advances
	// ctime and must immediately invalidate the cache even when settled.
	originalBytes := testutil.ReadFile(t, indexPath)
	f, err := os.OpenFile(indexPath, os.O_WRONLY|os.O_TRUNC, 0600)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.Write(originalBytes); err != nil {
		f.Close()
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(indexPath, past, past); err != nil {
		t.Fatal(err)
	}
	modifiedInfo, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(modifiedInfo, state.RacyStatMargin)
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("post-inplace-edit validate: %v", err)
	}
	if got := readCount(); got != 9 || !hasEntry(canonical) {
		t.Fatalf("post-inplace-edit validate: reads=%d cached=%v, want 9/true", got, hasEntry(canonical))
	}
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("post-inplace-edit settled reuse: %v", err)
	}
	if got := readCount(); got != 9 {
		t.Fatalf("post-inplace-edit settled reuse: reads=%d, want 9", got)
	}

	// Atomic rename replacement with identical bytes and backdated mtime changes
	// inode and ctime, immediately invalidating the cache.
	staged := filepath.Join(dir, "index.next")
	testutil.WriteFile(t, staged, originalBytes)
	if err := os.Chtimes(staged, past, past); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(staged, indexPath); err != nil {
		t.Fatal(err)
	}
	renamedInfo, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(renamedInfo, state.RacyStatMargin)
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("post-rename validate: %v", err)
	}
	if got := readCount(); got != 10 || !hasEntry(canonical) {
		t.Fatalf("post-rename validate: reads=%d cached=%v, want 10/true", got, hasEntry(canonical))
	}

	// Replacing a cached valid index with corrupt or unsupported formats must be
	// rejected immediately and never cached.
	badCases := []struct {
		name    string
		prepare func(string)
		wantErr string
	}{
		{
			name:    "corrupt-header",
			prepare: func(p string) { testutil.WriteFile(t, p, []byte("NOPEnot-a-valid-git-index-payload-at-all")) },
			wantErr: "invalid Git index header",
		},
		{
			name: "malformed-entries",
			prepare: func(p string) {
				// Valid DIRC v2 header claiming 1 entry, but truncated before 62-byte entry.
				bad := make([]byte, 32)
				copy(bad[:4], "DIRC")
				bad[7] = 2
				bad[11] = 1
				testutil.WriteFile(t, p, bad)
			},
			wantErr: "malformed Git index",
		},
		{
			name:    "unsupported-version-5",
			prepare: func(p string) { indexFixture(t, p, 5, "", ID{}) },
			wantErr: "version 5",
		},
		{
			name:    "split-index-link",
			prepare: func(p string) { indexFixture(t, p, 2, "link", ID{}) },
			wantErr: "split Git index",
		},
		{
			name:    "sparse-index-sdir",
			prepare: func(p string) { indexFixture(t, p, 2, "sdir", ID{}) },
			wantErr: "sparse Git index",
		},
		{
			name:    "unknown-extension",
			prepare: func(p string) { indexFixture(t, p, 2, "ZUNK", ID{}) },
			wantErr: "unsupported Git index extension",
		},
	}
	for _, tc := range badCases {
		// Re-prime cache with a settled valid index before each failure case.
		tmpValid := filepath.Join(dir, "valid-"+tc.name)
		indexFixture(t, tmpValid, 2, "", ID{})
		if err := os.Rename(tmpValid, indexPath); err != nil {
			t.Fatal(err)
		}
		validInfo, err := os.Lstat(indexPath)
		if err != nil {
			t.Fatal(err)
		}
		now = testutil.SettledAfter(validInfo, state.RacyStatMargin)
		if err := cache.validate(indexPath); err != nil {
			t.Fatalf("%s: prime valid: %v", tc.name, err)
		}
		if !hasEntry(canonical) {
			t.Fatalf("%s: valid index was not cached", tc.name)
		}

		// Atomically replace with the bad index and settle clock.
		tmpBad := filepath.Join(dir, "bad-"+tc.name)
		tc.prepare(tmpBad)
		if err := os.Rename(tmpBad, indexPath); err != nil {
			t.Fatal(err)
		}
		badInfo, err := os.Lstat(indexPath)
		if err != nil {
			t.Fatal(err)
		}
		now = testutil.SettledAfter(badInfo, state.RacyStatMargin)

		beforeReads := readCount()
		err = cache.validate(indexPath)
		if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
			t.Fatalf("%s: first validate err = %v, want substring %q", tc.name, err, tc.wantErr)
		}
		if hasEntry(canonical) {
			t.Fatalf("%s: failed validation left cached entry", tc.name)
		}
		if readCount() != beforeReads+1 {
			t.Fatalf("%s: first validate reads=%d, want %d", tc.name, readCount(), beforeReads+1)
		}
		// Repeated calls must keep reading and rejecting (never cache failures).
		err = cache.validate(indexPath)
		if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
			t.Fatalf("%s: second validate err = %v, want substring %q", tc.name, err, tc.wantErr)
		}
		if readCount() != beforeReads+2 {
			t.Fatalf("%s: second validate reads=%d, want %d", tc.name, readCount(), beforeReads+2)
		}
	}

	// Replacing a cached valid index with a symlink to a valid regular index
	// must be rejected without following the symlink and must evict the entry.
	tmpValid := filepath.Join(dir, "valid-before-symlink")
	indexFixture(t, tmpValid, 2, "", ID{})
	if err := os.Rename(tmpValid, indexPath); err != nil {
		t.Fatal(err)
	}
	validInfo, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(validInfo, state.RacyStatMargin)
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("prime before symlink: %v", err)
	}
	if !hasEntry(canonical) {
		t.Fatal("expected cached entry before symlink test")
	}
	target := filepath.Join(dir, "symlink-target")
	indexFixture(t, target, 2, "", ID{})
	if err := os.Remove(indexPath); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, indexPath); err != nil {
		t.Fatal(err)
	}
	beforeReads := readCount()
	if err := cache.validate(indexPath); err == nil || !strings.Contains(err.Error(), "regular non-symlink") {
		t.Fatalf("symlink index err = %v, want regular non-symlink error", err)
	}
	if readCount() != beforeReads || hasEntry(canonical) {
		t.Fatalf("symlink index: reads=%d (want %d) cached=%v (want false)", readCount(), beforeReads, hasEntry(canonical))
	}

	// Deleting a cached index returns nil and evicts the stale cache entry.
	if err := os.Remove(indexPath); err != nil {
		t.Fatal(err)
	}
	indexFixture(t, indexPath, 2, "", ID{})
	validInfo, err = os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(validInfo, state.RacyStatMargin)
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("prime before delete: %v", err)
	}
	if err := os.Remove(indexPath); err != nil {
		t.Fatal(err)
	}
	if err := cache.validate(indexPath); err != nil {
		t.Fatalf("deleted index validate: %v", err)
	}
	if hasEntry(canonical) {
		t.Fatal("deleted index left stale entry in cache")
	}

	// Bounded cache never exceeds maxEntries.
	bounded := &indexFormatCache{
		maxEntries: 3,
		now:        func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) },
	}
	for i := range 6 {
		p := filepath.Join(dir, fmt.Sprintf("bounded-%d", i))
		indexFixture(t, p, 2, "", ID{})
		if err := bounded.validate(p); err != nil {
			t.Fatalf("bounded validate %d: %v", i, err)
		}
		bounded.mu.Lock()
		n := len(bounded.entries)
		bounded.mu.Unlock()
		if n > 3 {
			t.Fatalf("bounded cache grew to %d entries, want <= 3", n)
		}
	}

	// Concurrent validations under -race remain consistent and race-free.
	concCache := &indexFormatCache{
		maxEntries: 4,
		now:        func() time.Time { return testutil.SettledAfter(nil, state.RacyStatMargin) },
	}
	goodPath := filepath.Join(dir, "concurrent-good")
	badPath := filepath.Join(dir, "concurrent-bad")
	indexFixture(t, goodPath, 4, "", ID{})
	indexFixture(t, badPath, 2, "link", ID{})
	var wg sync.WaitGroup
	for range 8 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for range 10 {
				if err := concCache.validate(goodPath); err != nil {
					t.Errorf("concurrent good validate: %v", err)
				}
				if err := concCache.validate(badPath); err == nil {
					t.Errorf("concurrent bad validate unexpectedly succeeded")
				}
			}
		}()
	}
	wg.Wait()
}

func TestRepositoryValidateIndexFormatCache(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)

	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	indexPath := filepath.Join(paths.GitDir, "index")
	canonical := canonicalIndexFormatPath(indexPath)

	info, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now := testutil.SettledAfter(info, state.RacyStatMargin)
	cache := &indexFormatCache{now: func() time.Time { return now }}
	r.indexCache = cache

	// Once settled past RacyStatMargin, IndexEntries populates the cache on its
	// first read and reuses the entry on subsequent calls.
	if _, err := r.IndexEntries(); err != nil {
		t.Fatalf("settled IndexEntries: %v", err)
	}
	cache.mu.Lock()
	cached, ok := cache.entries[canonical]
	reads := cache.reads
	cache.mu.Unlock()
	if !ok || !state.SameVersion(cached, info) || reads != 1 {
		t.Fatalf("indexFormatCache missing or mismatched entry for %s: ok=%v reads=%d", canonical, ok, reads)
	}

	// Repeated IndexEntries succeeds with the cached entry intact and no reread.
	if _, err := r.IndexEntries(); err != nil {
		t.Fatalf("cached IndexEntries: %v", err)
	}
	cache.mu.Lock()
	cached, ok = cache.entries[canonical]
	reads = cache.reads
	cache.mu.Unlock()
	if !ok || !state.SameVersion(cached, info) || reads != 1 {
		t.Fatalf("cached IndexEntries changed cache state for %s: ok=%v reads=%d", canonical, ok, reads)
	}

	// Replacing the index with an unsupported format immediately fails and
	// evicts the cached entry.
	bad := filepath.Join(paths.GitDir, "bad-index")
	indexFixture(t, bad, 2, "sdir", ID{})
	if err := os.Rename(bad, indexPath); err != nil {
		t.Fatal(err)
	}
	badInfo, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now = testutil.SettledAfter(badInfo, state.RacyStatMargin)
	if _, err := r.IndexEntries(); err == nil || !strings.Contains(err.Error(), "sparse Git index") {
		t.Fatalf("unsupported index IndexEntries err = %v, want sparse Git index error", err)
	}
	cache.mu.Lock()
	_, stillCached := cache.entries[canonical]
	reads = cache.reads
	cache.mu.Unlock()
	if stillCached || reads != 2 {
		t.Fatalf("unsupported index cache state: stillCached=%v reads=%d, want false/2", stillCached, reads)
	}
}

func TestRepositoryNonIndexOperationsHonorIndexCache(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)

	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	indexPath := filepath.Join(paths.GitDir, "index")
	canonical := canonicalIndexFormatPath(indexPath)

	info, err := os.Lstat(indexPath)
	if err != nil {
		t.Fatal(err)
	}
	now := testutil.SettledAfter(info, state.RacyStatMargin)

	ops := []struct {
		name string
		run  func() error
	}{
		{"Status", func() error { _, err := r.Status(false); return err }},
		{"StatusAndIndexAudit", func() error { _, _, err := r.StatusAndIndexAudit(false); return err }},
		{"StatusPaths", func() error { _, err := r.StatusPaths([]string{"content.txt"}, false); return err }},
		{"StatusPathsAndFlaggedIndex", func() error { _, _, err := r.StatusPathsAndFlaggedIndex([]string{"content.txt"}, false); return err }},
		{"StatusAndIndexFlags", func() error { _, _, err := r.StatusAndIndexFlags([]string{"content.txt"}, false); return err }},
		{"ValidateWorktreePaths", func() error { return r.ValidateWorktreePaths([]string{"content.txt"}) }},
		{"ValidateWorktreeContents", func() error {
			return r.ValidateWorktreeContents(map[string][]byte{"content.txt": []byte("updated\n")})
		}},
		{"WriteWorktreeBlobs", func() error {
			_, err := r.WriteWorktreeBlobs(map[string][]byte{"content.txt": []byte("updated\n")})
			return err
		}},
		{"IndexTree", func() error { _, err := r.IndexTree(); return err }},
		{"ValidateProspectiveWorktreeContents", func() error {
			return r.ValidateProspectiveWorktreeContents("probe", "refs/heads/main", map[string][]byte{"content.txt": []byte("updated\n")})
		}},
	}

	for _, op := range ops {
		cache := &indexFormatCache{now: func() time.Time { return now }}
		r.indexCache = cache

		if err := op.run(); err != nil {
			t.Fatalf("%s first call: %v", op.name, err)
		}
		cache.mu.Lock()
		cached, ok := cache.entries[canonical]
		reads := cache.reads
		cache.mu.Unlock()
		if !ok || !state.SameVersion(cached, info) || reads != 1 {
			t.Fatalf("%s first call cache state: ok=%v reads=%d, want true/1", op.name, ok, reads)
		}

		if err := op.run(); err != nil {
			t.Fatalf("%s cached call: %v", op.name, err)
		}
		cache.mu.Lock()
		cached, ok = cache.entries[canonical]
		reads = cache.reads
		cache.mu.Unlock()
		if !ok || !state.SameVersion(cached, info) || reads != 1 {
			t.Fatalf("%s cached call cache state: ok=%v reads=%d, want true/1", op.name, ok, reads)
		}
	}

	// Verify distinct non-index.go operations share one injected cache entry.
	shared := &indexFormatCache{now: func() time.Time { return now }}
	r.indexCache = shared
	if _, err := r.Status(false); err != nil {
		t.Fatalf("shared Status: %v", err)
	}
	if err := r.ValidateWorktreeContents(map[string][]byte{"content.txt": []byte("updated\n")}); err != nil {
		t.Fatalf("shared ValidateWorktreeContents: %v", err)
	}
	if _, err := r.IndexTree(); err != nil {
		t.Fatalf("shared IndexTree: %v", err)
	}
	shared.mu.Lock()
	cached, ok := shared.entries[canonical]
	reads := shared.reads
	shared.mu.Unlock()
	if !ok || !state.SameVersion(cached, info) || reads != 1 {
		t.Fatalf("shared cache state after cross-operation calls: ok=%v reads=%d, want true/1", ok, reads)
	}
}

func TestIndexEntriesPacked(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	indexPath := filepath.Join(paths.GitDir, "index")

	// Missing index returns nil without creating .git/index on disk.
	missing, err := r.IndexEntries()
	if err != nil || missing != nil {
		t.Fatalf("missing IndexEntries = %#v, %v; want nil, nil", missing, err)
	}
	if _, err := os.Stat(indexPath); !os.IsNotExist(err) {
		t.Fatalf("missing IndexEntries created index file: %v", err)
	}

	// Empty on-disk index returns nil without modifying index bytes.
	sparseIndexFixture(t, r, nil)
	emptyBefore := testutil.ReadFile(t, indexPath)
	emptyEntries, err := r.IndexEntries()
	if err != nil || emptyEntries != nil {
		t.Fatalf("empty IndexEntries = %#v, %v; want nil, nil", emptyEntries, err)
	}
	if !bytes.Equal(emptyBefore, testutil.ReadFile(t, indexPath)) {
		t.Fatal("empty IndexEntries modified index bytes")
	}

	b1, err := r.WriteBlob([]byte("blob-1"))
	if err != nil {
		t.Fatal(err)
	}
	b2, err := r.WriteBlob([]byte("blob-2"))
	if err != nil {
		t.Fatal(err)
	}
	subCommit := commit(t, r, "submodule-target")

	// Build a wide index covering all file modes, safety flags, conflict
	// stages, combined flags, and special path characters.
	const wideCount = 300
	want := make([]IndexEntry, 0, wideCount+10)
	for i := range wideCount {
		blob := b1
		mode := uint32(0100644)
		if i%2 == 1 {
			blob = b2
			mode = 0100755
		}
		want = append(want, IndexEntry{
			Path: fmt.Sprintf("tasks/TASKS-%04d Task title %d.md", i, i),
			ID:   blob,
			Mode: mode,
		})
	}
	want = append(want,
		IndexEntry{Path: "a-assumed.txt", ID: b1, Mode: 0100644, AssumeValid: true},
		IndexEntry{Path: "a-combined.txt", ID: b2, Mode: 0100755, AssumeValid: true, SkipWorktree: true, IntentToAdd: true},
		IndexEntry{Path: "café/résumé.md", ID: b1, Mode: 0100644},
		IndexEntry{Path: "conflict/file.md", ID: b1, Mode: 0100644, Stage: 1},
		IndexEntry{Path: "conflict/file.md", ID: b2, Mode: 0100644, Stage: 2},
		IndexEntry{Path: "conflict/file.md", ID: b1, Mode: 0100755, Stage: 3},
		IndexEntry{Path: "nested/literal[abc]\tname", ID: b2, Mode: 0100644, IntentToAdd: true},
		IndexEntry{Path: "sparse/hidden.txt", ID: b1, Mode: 0100644, SkipWorktree: true},
		IndexEntry{Path: "symlink", ID: b2, Mode: 0120000},
		IndexEntry{Path: "z-submod", ID: subCommit, Mode: 0160000},
	)
	sort.Slice(want, func(i, j int) bool {
		if want[i].Path != want[j].Path {
			return want[i].Path < want[j].Path
		}
		return want[i].Stage < want[j].Stage
	})

	sparseIndexFixture(t, r, want)
	before := testutil.ReadFile(t, indexPath)
	got, err := r.IndexEntries()
	if err != nil {
		t.Fatalf("IndexEntries: %v", err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, indexPath)) {
		t.Fatal("IndexEntries modified index bytes")
	}

	// Force GC so any dangling pointer into freed C slab memory would fail.
	runtime.GC()

	if !reflect.DeepEqual(got, want) {
		t.Fatalf("IndexEntries mismatch: got %d entries, want %d", len(got), len(want))
	}

	// Atomically replacing the index on disk is immediately observed.
	replacement := filepath.Join(paths.GitDir, "replacement-packed-index")
	testutil.WriteFile(t, replacement, emptyBefore)
	if err := os.Rename(replacement, indexPath); err != nil {
		t.Fatal(err)
	}
	afterReplace, err := r.IndexEntries()
	if err != nil || afterReplace != nil {
		t.Fatalf("post-replacement IndexEntries = %#v, %v; want nil, nil", afterReplace, err)
	}

	// Closed repository handles return ErrClosed.
	closed, err := Open(paths.GitDir)
	if err != nil {
		t.Fatal(err)
	}
	closed.Close()
	if _, err := closed.IndexEntries(); !errors.Is(err, ErrClosed) {
		t.Fatalf("closed IndexEntries: got %v, want ErrClosed", err)
	}
}

func BenchmarkIndexEntries(b *testing.B) {
	root := filepath.Join(b.TempDir(), "repository")
	r, err := Init(root, "", false)
	if err != nil {
		b.Fatal(err)
	}
	defer r.Close()
	blob, err := r.WriteBlob([]byte("task content\n"))
	if err != nil {
		b.Fatal(err)
	}
	const width = 500
	edits := make([]TreeEdit, 0, width)
	for i := range width {
		edits = append(edits, TreeEdit{
			Path: fmt.Sprintf("tasks/TASKS-%04d Benchmark task entry title %d.md", i+1, i+1),
			ID:   blob,
			Mode: 0100644,
		})
	}
	tree, err := r.EditTree(ID{}, edits)
	if err != nil {
		b.Fatal(err)
	}
	rev, err := r.WriteCommit(tree, nil, testSignature, testSignature, "bench\n")
	if err != nil {
		b.Fatal(err)
	}
	paths, err := r.Paths()
	if err != nil {
		b.Fatal(err)
	}
	isolated := filepath.Join(paths.GitDir, "bench-index")
	if err := r.EditIndexFile(isolated, rev, nil); err != nil {
		b.Fatal(err)
	}
	real := filepath.Join(paths.GitDir, "index")
	if err := os.Rename(isolated, real); err != nil {
		b.Fatal(err)
	}
	b.ReportAllocs()
	for b.Loop() {
		got, err := r.IndexEntries()
		if err != nil || len(got) != width {
			b.Fatalf("IndexEntries: %d %v", len(got), err)
		}
	}
}

func BenchmarkEditTree(b *testing.B) {
	for _, totalEntries := range []int{100, 1000, 5000} {
		b.Run(fmt.Sprintf("untouched_siblings_%d", totalEntries), func(b *testing.B) {
			root := filepath.Join(b.TempDir(), "repository")
			r, err := Init(root, "", false)
			if err != nil {
				b.Fatal(err)
			}
			defer r.Close()

			blobA, err := r.WriteBlob([]byte("task content A\n"))
			if err != nil {
				b.Fatal(err)
			}
			blobB, err := r.WriteBlob([]byte("task content B\n"))
			if err != nil {
				b.Fatal(err)
			}

			const bucketSize = 100
			buckets := make([]TreeEntry, 0, (totalEntries+bucketSize-1)/bucketSize)
			remaining := totalEntries
			for bucketIdx := 0; remaining > 0; bucketIdx++ {
				n := min(bucketSize, remaining)
				entries := make([]TreeEntry, n)
				for j := range n {
					entries[j] = TreeEntry{
						Name: fmt.Sprintf("TASKS-%05d Archived task %d.md", bucketIdx*bucketSize+j+1, bucketIdx*bucketSize+j+1),
						ID:   blobA,
						Mode: 0100644,
					}
				}
				bucketTree, err := r.WriteTree(entries)
				if err != nil {
					b.Fatal(err)
				}
				buckets = append(buckets, TreeEntry{
					Name: fmt.Sprintf("%d", bucketIdx*bucketSize),
					ID:   bucketTree,
					Mode: 0040000,
				})
				remaining -= n
			}
			archiveTree, err := r.WriteTree(buckets)
			if err != nil {
				b.Fatal(err)
			}
			activeTree, err := r.WriteTree([]TreeEntry{
				{Name: "TASKS-99999 Active task.md", ID: blobA, Mode: 0100644},
			})
			if err != nil {
				b.Fatal(err)
			}
			rootTree, err := r.WriteTree([]TreeEntry{
				{Name: "active", ID: activeTree, Mode: 0040000},
				{Name: "archive", ID: archiveTree, Mode: 0040000},
			})
			if err != nil {
				b.Fatal(err)
			}
			base, err := r.WriteCommit(rootTree, nil, testSignature, testSignature, "seed\n")
			if err != nil {
				b.Fatal(err)
			}

			b.ReportAllocs()
			b.ResetTimer()
			for i := 0; i < b.N; i++ {
				id := blobB
				if i%2 == 1 {
					id = blobA
				}
				if _, err := r.EditTree(base, []TreeEdit{{Path: "active/TASKS-99999 Active task.md", ID: id, Mode: 0100644}}); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}

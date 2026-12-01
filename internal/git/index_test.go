package git

import (
	"bytes"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func TestEditTreeLeavesIndexAndWorktreeUntouched(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	paths, _ := r.Paths()
	indexPath := filepath.Join(paths.GitDir, "index")
	before := readFile(t, indexPath)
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
	if !bytes.Equal(before, readFile(t, indexPath)) || string(readFile(t, filepath.Join(root, "content.txt"))) != "first" {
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

func TestIsolatedIndexPreservesUnrelatedStaging(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	first := commit(t, r, "first")
	publish(t, r, "refs/heads/main", first, ID{})
	checkoutInitial(t, r, first)
	paths, _ := r.Paths()
	real := filepath.Join(paths.GitDir, "index")
	before := readFile(t, real)
	isolated := filepath.Join(paths.GitDir, "private-index")
	writeFile(t, isolated, before)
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
	if !bytes.Equal(before, readFile(t, real)) {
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
	writeFile(t, isolated, readFile(t, real))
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
	before := readFile(t, real)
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
		if !bytes.Equal(before, readFile(t, real)) {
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
	emptyBefore := readFile(t, empty)
	if err := r.EditIndexFile(empty, first, nil); err == nil {
		t.Fatal("replaced existing empty index with a base tree")
	}
	if !bytes.Equal(emptyBefore, readFile(t, empty)) {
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
				writeFile(t, filepath.Join(root, ".gitignore"), []byte("obstruction\n"))
			}
			writeFile(t, filepath.Join(root, path), []byte("precious"))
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
			before := readFile(t, index)
			if err := r.Checkout(first, second); err == nil {
				t.Fatal("overwrote obstruction")
			}
			if string(readFile(t, filepath.Join(root, path))) != "precious" {
				t.Fatal("lost local content")
			}
			if !bytes.Equal(before, readFile(t, index)) {
				t.Fatal("failed checkout changed index")
			}
			expectRef(t, r, "refs/heads/main", first)
		})
	}
}

func TestFlaggedIndexEntriesFiltersCleanEntries(t *testing.T) {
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
	before := readFile(t, indexPath)
	flagged, err := r.FlaggedIndexEntries()
	if err != nil || len(flagged) != 0 {
		t.Fatalf("clean FlaggedIndexEntries: %+v %v", flagged, err)
	}
	if !bytes.Equal(before, readFile(t, indexPath)) {
		t.Fatal("FlaggedIndexEntries modified index bytes")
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
	flagged, err = r.FlaggedIndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(flagged, want) {
		t.Fatalf("FlaggedIndexEntries got %d entries, want %d\ngot:  %+v\nwant: %+v", len(flagged), len(want), flagged[:min(3, len(flagged))], want[:min(3, len(want))])
	}
}

func TestAuditIndexReportsFlagsAndGitlinks(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)

	// Missing index on unborn repo reports an empty audit without error.
	audit, err := r.AuditIndex()
	if err != nil || audit != (IndexAudit{}) {
		t.Fatalf("missing index AuditIndex = %+v, %v; want zero", audit, err)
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
	before := readFile(t, indexPath)
	audit, err = r.AuditIndex()
	if err != nil || audit != (IndexAudit{}) {
		t.Fatalf("clean AuditIndex = %+v, %v; want zero", audit, err)
	}
	if !bytes.Equal(before, readFile(t, indexPath)) {
		t.Fatal("AuditIndex modified index bytes")
	}

	// Individual flags and gitlinks are reported accurately without leaking into
	// unrelated fields.
	cases := []struct {
		name    string
		entries []IndexEntry
		want    IndexAudit
	}{
		{
			name: "assume-valid-first-path",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-first-assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
				{Path: "c-second-assumed.txt", ID: blob, Mode: 0100644, AssumeValid: true},
			},
			want: IndexAudit{HasAssumeValid: true, AssumeValidPath: "b-first-assumed.txt"},
		},
		{
			name: "skip-worktree",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-skipped.txt", ID: blob, Mode: 0100644, SkipWorktree: true},
			},
			want: IndexAudit{HasSkipWorktree: true},
		},
		{
			name: "intent-to-add",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-intent.txt", ID: blob, Mode: 0100644, IntentToAdd: true},
			},
			want: IndexAudit{HasIntentToAdd: true},
		},
		{
			name: "conflict-stage",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "b-conflict.txt", ID: blob, Mode: 0100644, Stage: 2},
			},
			want: IndexAudit{HasConflicts: true},
		},
		{
			name: "gitlink",
			entries: []IndexEntry{
				{Path: "a-clean.txt", ID: blob, Mode: 0100644},
				{Path: "submod", ID: subCommit, Mode: 0160000},
			},
			want: IndexAudit{HasGitlink: true},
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
			want: IndexAudit{
				HasAssumeValid:  true,
				AssumeValidPath: "b-assumed.txt",
				HasSkipWorktree: true,
				HasIntentToAdd:  true,
				HasConflicts:    true,
				HasGitlink:      true,
			},
		},
	}
	for _, tc := range cases {
		sparseIndexFixture(t, r, tc.entries)
		got, err := r.AuditIndex()
		if err != nil {
			t.Fatalf("%s: AuditIndex error: %v", tc.name, err)
		}
		if got != tc.want {
			t.Fatalf("%s: AuditIndex = %+v, want %+v", tc.name, got, tc.want)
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
	audit, err = r.AuditIndex()
	if err != nil || audit != (IndexAudit{}) {
		t.Fatalf("post-replacement AuditIndex = %+v, %v; want zero", audit, err)
	}
}

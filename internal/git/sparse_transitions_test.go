package git

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestSparseCheckoutCleanFlaggedAndPatternTransitions(t *testing.T) {
	t.Parallel()
	r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
	// A present clean skipped file may safely be removed; assume-valid does not
	// prevent a clean included file from being updated.
	testutil.WriteFile(t, filepath.Join(root, "omit/file"), []byte("base"))
	next := commitFiles(t, r, base, map[string]string{"assumed": "next", "omit/file": "next"})
	if err := r.Checkout(base, next); err != nil {
		t.Fatal(err)
	}
	if string(testutil.ReadFile(t, filepath.Join(root, "assumed"))) != "next" {
		t.Fatal("assume-valid not updated")
	}
	if _, err := os.Lstat(filepath.Join(root, "omit/file")); !os.IsNotExist(err) {
		t.Fatal("present skipped file not omitted", err)
	}
	testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info/sparse-checkout"), []byte("/*\n!/*/\n/omit/\n"))
	if err := r.Checkout(next, next); err != nil {
		t.Fatal(err)
	}
	if string(testutil.ReadFile(t, filepath.Join(root, "omit/file"))) != "next" {
		t.Fatal("expanded file missing")
	}
	if _, err := os.Lstat(filepath.Join(root, "keep/file")); !os.IsNotExist(err) {
		t.Fatal("contracted file remains", err)
	}
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range entries {
		if e.Path == "omit/file" && e.SkipWorktree || e.Path == "keep/file" && !e.SkipWorktree {
			t.Fatalf("transition flags: %+v", e)
		}
	}
}

func TestSparsePatternTransitionProtectsDirtyAndStaged(t *testing.T) {
	t.Parallel()
	for _, staged := range []bool{false, true} {
		t.Run(map[bool]string{false: "dirty", true: "staged"}[staged], func(t *testing.T) {
			t.Parallel()
			r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
			testutil.WriteFile(t, filepath.Join(root, "keep/file"), []byte("precious"))
			if staged {
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				id, err := r.WriteBlob([]byte("precious"))
				if err != nil {
					t.Fatal(err)
				}
				for i := range entries {
					if entries[i].Path == "keep/file" {
						entries[i].ID = id
					}
				}
				sparseIndexFixture(t, r, entries)
			}
			before := testutil.ReadFile(t, index)
			testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info/sparse-checkout"), []byte("/assumed\n/unrelated\n"))
			if err := r.Checkout(base, base); err == nil {
				t.Fatal("discarded protected transition")
			}
			if !bytes.Equal(before, testutil.ReadFile(t, index)) || string(testutil.ReadFile(t, filepath.Join(root, "keep/file"))) != "precious" {
				t.Fatal("failed transition mutated state")
			}
		})
	}
}

func TestSparseMergeRefusesConflictsOutsideSelection(t *testing.T) {
	t.Parallel()
	r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
	ours := commitFiles(t, r, base, map[string]string{"omit/file": "ours\n"})
	theirs := commitFiles(t, r, base, map[string]string{"omit/file": "theirs\n"})
	if err := r.Checkout(base, ours); err != nil {
		t.Fatal(err)
	}
	publish(t, r, "refs/heads/main", ours, base)
	before := testutil.ReadFile(t, index)
	if err := r.MergeCleanIntoIndex(theirs); !errors.Is(err, ErrMergeConflict) {
		t.Fatalf("conflict: %v", err)
	}
	if _, err := os.Lstat(filepath.Join(root, "omit/file")); !os.IsNotExist(err) {
		t.Fatalf("omitted conflict materialized: %v", err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, index)) {
		t.Fatal("changed index on conflicted merge")
	}
	if _, err := os.Lstat(filepath.Join(filepath.Dir(index), "MERGE_HEAD")); !os.IsNotExist(err) {
		t.Fatalf("created merge state: %v", err)
	}
}

func TestSparseMergeDirtyPreflightDoesNotMutate(t *testing.T) {
	t.Parallel()
	r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
	tip := commitFiles(t, r, base, map[string]string{"omit/file": "theirs"})
	testutil.WriteFile(t, filepath.Join(root, "omit/file"), []byte("precious"))
	before := testutil.ReadFile(t, index)
	if err := r.MergeCleanIntoIndex(tip); err == nil {
		t.Fatal("overwrote hidden dirty file")
	}
	if !bytes.Equal(before, testutil.ReadFile(t, index)) {
		t.Fatal("changed index")
	}
	if _, err := os.Lstat(filepath.Join(filepath.Dir(index), "MERGE_HEAD")); !os.IsNotExist(err) {
		t.Fatal("created merge state", err)
	}
}

func TestSparseLinkedWorktreePatternLocationAndInheritedConfig(t *testing.T) {
	t.Parallel()
	r, _ := fixture(t, false)
	base := commitFiles(t, r, ID{}, map[string]string{"keep/file": "base", "omit/file": "base"})
	publish(t, r, "refs/heads/main", base, ID{})
	publish(t, r, "refs/heads/linked", base, ID{})
	root := filepath.Join(t.TempDir(), "linked")
	if err := r.AddWorktree("linked", root, "refs/heads/linked"); err != nil {
		t.Fatal(err)
	}
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(paths.GitDir, "info"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.GitDir, "info/sparse-checkout"), []byte("/omit/\n"))
	if err := r.SetLocalConfig("core.sparseCheckout", "true"); err != nil {
		t.Fatal(err)
	}
	linked, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer linked.Close()
	lp, err := linked.Paths()
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(lp.GitDir, "info"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(lp.GitDir, "info/sparse-checkout"), []byte("/keep/\n"))
	next := commitFiles(t, r, base, map[string]string{"keep/new": "included", "omit/new": "excluded"})
	if err := linked.Checkout(base, next); err != nil {
		t.Fatal(err)
	}
	if string(testutil.ReadFile(t, filepath.Join(root, "keep/new"))) != "included" {
		t.Fatal("ignored linked patterns")
	}
	if _, err := os.Lstat(filepath.Join(root, "omit/new")); !os.IsNotExist(err) {
		t.Fatal("used common patterns", err)
	}
}

func TestSparseOmittedEncodingDoesNotBlockCheckout(t *testing.T) {
	t.Parallel()
	r, root, base, _ := setupSparse(t, "/*\n!/*/\n/keep/\n")
	next := commitFiles(t, r, base, map[string]string{".gitattributes": "omit/* working-tree-encoding=UNKNOWN-TEST-ENCODING\n", "omit/file": "unconvertible", "keep/file": "next"})
	if err := r.Checkout(base, next); err != nil {
		t.Fatal(err)
	}
	if string(testutil.ReadFile(t, filepath.Join(root, "keep/file"))) != "next" {
		t.Fatal("included content unchanged")
	}
}

func openWithIgnoreCase(t *testing.T, r *Repository, root string, ignoreCase bool) *Repository {
	t.Helper()
	value := "false"
	if ignoreCase {
		value = "true"
	}
	if err := r.SetLocalConfig("core.ignoreCase", value); err != nil {
		t.Fatal(err)
	}
	r.Close()
	reopened, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { reopened.Close() })
	return reopened
}

func TestSparseMergeWalkCaseSensitivityAndStagedChecks(t *testing.T) {
	t.Parallel()
	for _, ignoreCase := range []bool{false, true} {
		name := "case-sensitive"
		if ignoreCase {
			name = "ignore-case"
		}
		t.Run(name, func(t *testing.T) {
			t.Parallel()

			setupMixed := func(t *testing.T) (*Repository, string, ID, string) {
				t.Helper()
				r, root := fixture(t, false)
				files := map[string]string{
					"README.md":      "base readme\n",
					"Alpha/File.txt": "alpha\n",
					"Zeta.txt":       "zeta\n",
					"a.txt":          "a\n",
					"b/nested.txt":   "b\n",
					"z.txt":          "z\n",
				}
				for i := range 3 {
					files[fmt.Sprintf("dir/file-%02d.txt", i)] = fmt.Sprintf("static %d\n", i)
				}
				base := commitFiles(t, r, ID{}, files)
				publish(t, r, "refs/heads/main", base, ID{})
				checkoutInitial(t, r, base)
				r = openWithIgnoreCase(t, r, root, ignoreCase)
				paths, err := r.Paths()
				if err != nil {
					t.Fatal(err)
				}
				return r, root, base, filepath.Join(paths.GitDir, "index")
			}

			t.Run("mixed-case-clean-merge", func(t *testing.T) {
				t.Parallel()
				r, root, base, _ := setupMixed(t)
				ours := commitFiles(t, r, base, map[string]string{"b/nested.txt": "ours\n"})
				theirs := commitFiles(t, r, base, map[string]string{
					"a.txt":            "theirs\n",
					"Middle/Added.txt": "added\n",
				}, "Alpha/File.txt")
				if err := r.Checkout(base, ours); err != nil {
					t.Fatal(err)
				}
				publish(t, r, "refs/heads/main", ours, base)
				if err := r.MergeCleanIntoIndex(theirs); err != nil {
					t.Fatalf("MergeCleanIntoIndex: %v", err)
				}
				tree, err := r.IndexTree()
				if err != nil || tree == (ID{}) {
					t.Fatalf("IndexTree: tree=%s err=%v", tree, err)
				}
				if got := string(testutil.ReadFile(t, filepath.Join(root, "a.txt"))); got != "theirs\n" {
					t.Fatalf("a.txt = %q", got)
				}
				if got := string(testutil.ReadFile(t, filepath.Join(root, "Middle/Added.txt"))); got != "added\n" {
					t.Fatalf("Middle/Added.txt = %q", got)
				}
				if got := string(testutil.ReadFile(t, filepath.Join(root, "b/nested.txt"))); got != "ours\n" {
					t.Fatalf("b/nested.txt = %q", got)
				}
				if _, err := os.Lstat(filepath.Join(root, "Alpha/File.txt")); !os.IsNotExist(err) {
					t.Fatalf("Alpha/File.txt still exists: %v", err)
				}
			})

			t.Run("refuses-staged-modification-on-unchanged-file", func(t *testing.T) {
				t.Parallel()
				r, root, base, index := setupMixed(t)
				tip := commitFiles(t, r, base, map[string]string{"a.txt": "theirs\n"})
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				stagedID, err := r.WriteBlob([]byte("staged\n"))
				if err != nil {
					t.Fatal(err)
				}
				for i := range entries {
					if entries[i].Path == "README.md" {
						entries[i].ID = stagedID
					}
				}
				sparseIndexFixture(t, r, entries)
				before := testutil.ReadFile(t, index)
				err = r.MergeCleanIntoIndex(tip)
				if err == nil || !strings.Contains(err.Error(), `merge would overwrite staged changes at "README.md"`) {
					t.Fatalf("got err=%v, want staged changes error for README.md", err)
				}
				if !bytes.Equal(before, testutil.ReadFile(t, index)) {
					t.Fatal("failed merge mutated index")
				}
				if _, err := os.Lstat(filepath.Join(filepath.Dir(index), "MERGE_HEAD")); !os.IsNotExist(err) {
					t.Fatalf("created MERGE_HEAD: %v", err)
				}
				if got := string(testutil.ReadFile(t, filepath.Join(root, "a.txt"))); got != "a\n" {
					t.Fatalf("mutated worktree: %q", got)
				}
			})

			t.Run("refuses-newly-staged-file-only-in-current", func(t *testing.T) {
				t.Parallel()
				r, _, base, index := setupMixed(t)
				tip := commitFiles(t, r, base, map[string]string{"a.txt": "theirs\n"})
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				stagedID, err := r.WriteBlob([]byte("brand new\n"))
				if err != nil {
					t.Fatal(err)
				}
				entries = append(entries, IndexEntry{Path: "StagedOnly.txt", ID: stagedID, Mode: 0100644})
				sparseIndexFixture(t, r, entries)
				before := testutil.ReadFile(t, index)
				err = r.MergeCleanIntoIndex(tip)
				if err == nil || !strings.Contains(err.Error(), `merge would overwrite staged changes at "StagedOnly.txt"`) {
					t.Fatalf("got err=%v, want staged changes error for StagedOnly.txt", err)
				}
				if !bytes.Equal(before, testutil.ReadFile(t, index)) {
					t.Fatal("failed merge mutated index")
				}
				if _, err := os.Lstat(filepath.Join(filepath.Dir(index), "MERGE_HEAD")); !os.IsNotExist(err) {
					t.Fatalf("created MERGE_HEAD: %v", err)
				}
			})

			t.Run("allows-staged-change-already-matching-merge-result", func(t *testing.T) {
				t.Parallel()
				r, root, base, _ := setupMixed(t)
				tip := commitFiles(t, r, base, map[string]string{"a.txt": "theirs\n"})
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				targetID, err := r.WriteBlob([]byte("theirs\n"))
				if err != nil {
					t.Fatal(err)
				}
				for i := range entries {
					if entries[i].Path == "a.txt" {
						entries[i].ID = targetID
					}
				}
				sparseIndexFixture(t, r, entries)
				testutil.WriteFile(t, filepath.Join(root, "a.txt"), []byte("theirs\n"))
				if err := r.MergeCleanIntoIndex(tip); err != nil {
					t.Fatalf("expected clean merge with matching staged change, got err=%v", err)
				}
				tree, err := r.IndexTree()
				if err != nil || tree == (ID{}) {
					t.Fatalf("IndexTree: tree=%s err=%v", tree, err)
				}
			})

			t.Run("refuses-staged-change-before-merge-conflict", func(t *testing.T) {
				t.Parallel()
				r, _, base, index := setupMixed(t)
				ours := commitFiles(t, r, base, map[string]string{"a.txt": "ours\n"})
				theirs := commitFiles(t, r, base, map[string]string{"a.txt": "theirs\n"})
				if err := r.Checkout(base, ours); err != nil {
					t.Fatal(err)
				}
				publish(t, r, "refs/heads/main", ours, base)
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				stagedID, err := r.WriteBlob([]byte("staged\n"))
				if err != nil {
					t.Fatal(err)
				}
				entries = append(entries, IndexEntry{Path: "StagedOnly.txt", ID: stagedID, Mode: 0100644})
				sparseIndexFixture(t, r, entries)
				before := testutil.ReadFile(t, index)
				err = r.MergeCleanIntoIndex(theirs)
				if err == nil || !strings.Contains(err.Error(), `merge would overwrite staged changes at "StagedOnly.txt"`) {
					t.Fatalf("got err=%v, want staged changes error before merge conflict", err)
				}
				if !bytes.Equal(before, testutil.ReadFile(t, index)) {
					t.Fatal("failed merge mutated index")
				}
			})

			t.Run("refuses-conflicted-current-index", func(t *testing.T) {
				t.Parallel()
				r, _, base, index := setupMixed(t)
				tip := commitFiles(t, r, base, map[string]string{"a.txt": "theirs\n"})
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				conflictID, err := r.WriteBlob([]byte("conflict\n"))
				if err != nil {
					t.Fatal(err)
				}
				entries = append(entries,
					IndexEntry{Path: "ConflictOnly.txt", ID: conflictID, Mode: 0100644, Stage: 2},
					IndexEntry{Path: "ConflictOnly.txt", ID: conflictID, Mode: 0100644, Stage: 3},
				)
				sparseIndexFixture(t, r, entries)
				before := testutil.ReadFile(t, index)
				err = r.MergeCleanIntoIndex(tip)
				if err == nil || !strings.Contains(err.Error(), "checkout requires an index without conflicts") {
					t.Fatalf("got err=%v, want conflict index error", err)
				}
				if !bytes.Equal(before, testutil.ReadFile(t, index)) {
					t.Fatal("failed merge mutated index")
				}
			})

			t.Run("sparse-pattern-transitions-during-merge", func(t *testing.T) {
				t.Parallel()
				r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
				r = openWithIgnoreCase(t, r, root, ignoreCase)
				tip := commitFiles(t, r, base, map[string]string{"unrelated": "theirs"})
				// Flip sparse patterns before merge: omit/file expands, keep/file contracts.
				testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info/sparse-checkout"), []byte("/*\n!/*/\n/omit/\n"))
				if err := r.MergeCleanIntoIndex(tip); err != nil {
					t.Fatalf("MergeCleanIntoIndex: %v", err)
				}
				if got := string(testutil.ReadFile(t, filepath.Join(root, "omit/file"))); got != "base" {
					t.Fatalf("expanded omit/file = %q", got)
				}
				if _, err := os.Lstat(filepath.Join(root, "keep/file")); !os.IsNotExist(err) {
					t.Fatalf("contracted keep/file still exists: %v", err)
				}
				if got := string(testutil.ReadFile(t, filepath.Join(root, "unrelated"))); got != "theirs" {
					t.Fatalf("unrelated = %q", got)
				}
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				for _, e := range entries {
					if e.Path == "omit/file" && e.SkipWorktree {
						t.Fatalf("omit/file retained skip-worktree: %+v", e)
					}
					if e.Path == "keep/file" && !e.SkipWorktree {
						t.Fatalf("keep/file missing skip-worktree: %+v", e)
					}
				}
			})

			t.Run("per-file-flags-checkout-preserves-unrelated-staged-add", func(t *testing.T) {
				t.Parallel()
				r, root, base, _ := setupSparse(t, "")
				r = openWithIgnoreCase(t, r, root, ignoreCase)
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				stagedID, err := r.WriteBlob([]byte("new staged"))
				if err != nil {
					t.Fatal(err)
				}
				entries = append(entries, IndexEntry{Path: "StagedOnly.txt", ID: stagedID, Mode: 0100644})
				sparseIndexFixture(t, r, entries)
				next := commitFiles(t, r, base, map[string]string{"keep/file": "next"})
				if err := r.Checkout(base, next); err != nil {
					t.Fatalf("Checkout: %v", err)
				}
				after, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				found := false
				for _, e := range after {
					if e.Path == "StagedOnly.txt" && e.ID == stagedID {
						found = true
					}
				}
				if !found {
					t.Fatal("lost unrelated staged addition during sparse checkout")
				}
			})
		})
	}
}

func TestSparseMergeFlagsPreservesExistingAssumeValidOnSkipped(t *testing.T) {
	t.Parallel()
	r, root := fixture(t, false)
	base := commitFiles(t, r, ID{}, map[string]string{
		"keep/file": "base",
		"omit/file": "base",
		"omit/both": "both",
		"unrelated": "base",
	})
	publish(t, r, "refs/heads/main", base, ID{})
	checkoutInitial(t, r, base)
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for i := range entries {
		if entries[i].Path == "omit/file" {
			entries[i].SkipWorktree = true
			entries[i].AssumeValid = false
		}
		if entries[i].Path == "omit/both" {
			entries[i].SkipWorktree = true
			entries[i].AssumeValid = true
		}
	}
	index := sparseIndexFixture(t, r, entries)
	if err := os.Remove(filepath.Join(root, "omit", "file")); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(root, "omit", "both")); err != nil {
		t.Fatal(err)
	}
	if err := r.SetLocalConfig("core.sparseCheckout", "true"); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(filepath.Dir(index), "info"), 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info", "sparse-checkout"), []byte("/*\n!/*/\n/keep/\n"))

	tip := commitFiles(t, r, base, map[string]string{"keep/file": "theirs"})
	if err := r.MergeCleanIntoIndex(tip); err != nil {
		t.Fatalf("MergeCleanIntoIndex: %v", err)
	}
	after, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range after {
		if e.Path == "omit/file" && (!e.SkipWorktree || e.AssumeValid) {
			t.Fatalf("omit/file flags corrupted: %+v", e)
		}
		if e.Path == "omit/both" && (!e.SkipWorktree || !e.AssumeValid) {
			t.Fatalf("omit/both lost assume-valid or skip-worktree: %+v", e)
		}
	}
}

func BenchmarkMergeCleanIntoIndexNonSparse(b *testing.B) {
	for _, ignoreCase := range []bool{false, true} {
		name := "case-sensitive"
		if ignoreCase {
			name = "ignore-case"
		}
		b.Run(name, func(b *testing.B) {
			root := filepath.Join(b.TempDir(), "repository")
			repo, err := Init(root, "", false)
			if err != nil {
				b.Fatal(err)
			}
			value := "false"
			if ignoreCase {
				value = "true"
			}
			if err := repo.SetLocalConfig("core.ignoreCase", value); err != nil {
				repo.Close()
				b.Fatal(err)
			}
			repo.Close()
			repo, err = Open(root)
			if err != nil {
				b.Fatal(err)
			}
			b.Cleanup(repo.Close)

			baseBlob, err := repo.WriteBlob([]byte("content\n"))
			if err != nil {
				b.Fatal(err)
			}
			oursBlob, err := repo.WriteBlob([]byte("ours\n"))
			if err != nil {
				b.Fatal(err)
			}
			theirsBlob, err := repo.WriteBlob([]byte("theirs\n"))
			if err != nil {
				b.Fatal(err)
			}
			const fileCount = 500
			edits := make([]TreeEdit, 0, fileCount)
			for i := range fileCount {
				edits = append(edits, TreeEdit{
					Path: fmt.Sprintf("Pkg%02d/file-%03d.txt", i%20, i),
					ID:   baseBlob,
					Mode: 0100644,
				})
			}
			baseTree, err := repo.EditTree(ID{}, edits)
			if err != nil {
				b.Fatal(err)
			}
			base, err := repo.WriteCommit(baseTree, nil, testSignature, testSignature, "base\n")
			if err != nil {
				b.Fatal(err)
			}
			oursTree, err := repo.EditTree(base, []TreeEdit{{Path: "Pkg00/file-000.txt", ID: oursBlob, Mode: 0100644}})
			if err != nil {
				b.Fatal(err)
			}
			ours, err := repo.WriteCommit(oursTree, []ID{base}, testSignature, testSignature, "ours\n")
			if err != nil {
				b.Fatal(err)
			}
			theirsTree, err := repo.EditTree(base, []TreeEdit{{Path: "Pkg01/file-001.txt", ID: theirsBlob, Mode: 0100644}})
			if err != nil {
				b.Fatal(err)
			}
			theirs, err := repo.WriteCommit(theirsTree, []ID{base}, testSignature, testSignature, "theirs\n")
			if err != nil {
				b.Fatal(err)
			}
			tx, err := repo.Prepare("refs/heads/main", ours, map[string]ID{"refs/heads/main": {}}, testSignature, "publish")
			if err != nil {
				b.Fatal(err)
			}
			if err := tx.Commit(); err != nil {
				tx.Close()
				b.Fatal(err)
			}
			tx.Close()
			if err := repo.Checkout(ours, ours); err != nil {
				b.Fatal(err)
			}

			b.ReportAllocs()
			b.ResetTimer()
			for b.Loop() {
				if err := repo.MergeCleanIntoIndex(theirs); err != nil {
					b.Fatal(err)
				}
				b.StopTimer()
				if err := repo.CleanupOperation(); err != nil {
					b.Fatal(err)
				}
				if err := repo.Checkout(theirs, ours); err != nil {
					b.Fatal(err)
				}
				b.StartTimer()
			}
		})
	}
}

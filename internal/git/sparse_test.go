package git

import (
	"bytes"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/testutil"
)

// Raw full-index fixture, independent of Git CLI and libgit2 flag setters.
func sparseIndexFixture(t *testing.T, r *Repository, entries []IndexEntry) string {
	t.Helper()
	raw := make([]testutil.GitIndexEntry, len(entries))
	for i, entry := range entries {
		raw[i] = testutil.GitIndexEntry{
			Path:         entry.Path,
			ID:           entry.ID,
			Mode:         entry.Mode,
			Stage:        entry.Stage,
			AssumeValid:  entry.AssumeValid,
			SkipWorktree: entry.SkipWorktree,
			IntentToAdd:  entry.IntentToAdd,
		}
	}
	paths, err := r.Paths()
	if err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(paths.GitDir, "index")
	testutil.WriteGitIndex(t, file, raw)
	return file
}

func setupSparse(t *testing.T, patterns string) (*Repository, string, ID, string) {
	t.Helper()
	r, root := fixture(t, false)
	base := commitFiles(t, r, ID{}, map[string]string{"keep/file": "base", "omit/file": "base", "assumed": "base", "unrelated": "base"})
	publish(t, r, "refs/heads/main", base, ID{})
	checkoutInitial(t, r, base)
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for i := range entries {
		entries[i].SkipWorktree = strings.HasPrefix(entries[i].Path, "omit/")
		entries[i].AssumeValid = entries[i].Path == "assumed"
	}
	index := sparseIndexFixture(t, r, entries)
	if err := os.Remove(filepath.Join(root, "omit", "file")); err != nil {
		t.Fatal(err)
	}
	if patterns != "" {
		if err := r.SetLocalConfig("core.sparseCheckout", "true"); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(filepath.Join(filepath.Dir(index), "info"), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info", "sparse-checkout"), []byte(patterns))
	}
	return r, root, base, index
}

func TestSparsePatterns(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name, patterns    string
		included, omitted []string
	}{
		{"cone", "/*\n!/*/\n/keep/\n", []string{"root", "keep/a", "keep/nested/a"}, []string{"omit/a", "other/new"}},
		{"noncone", "/keep/*.go\n!/keep/private*\n/docs/**/readme?\n", []string{"keep/a.go", "docs/readme1", "docs/a/b/readme2"}, []string{"keep/private.go", "keep/a.txt", "keep/sub/a.go", "else/readme1"}},
		{"ancestors", "/*\n!/omit/\n/omit/keep\n", []string{"root", "other/file", "omit/keep"}, []string{"omit/file"}},
		{"escaped", "# comment\n\\#literal\n\\!literal\nspace\\ \n", []string{"#literal", "!literal", "space "}, []string{"comment", "space"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			rules, err := parseSparsePatterns(tc.patterns, false)
			if err != nil {
				t.Fatal(err)
			}
			matcher := newSparseMatcher(rules)
			for _, path := range tc.included {
				if got, ref := matcher.includes(path), referenceSparseIncludes(rules, path); !got || got != ref {
					t.Errorf("path %q: matcher=%v reference=%v, want true", path, got, ref)
				}
			}
			for _, path := range tc.omitted {
				if got, ref := matcher.includes(path), referenceSparseIncludes(rules, path); got || got != ref {
					t.Errorf("path %q: matcher=%v reference=%v, want false", path, got, ref)
				}
			}
		})
	}
	for _, tc := range []struct{ pattern, yes, no string }{
		{"[[:alpha:]][0-9]", "a9", "99"}, {"[!a-c]", "d", "b"}, {"[]-]", "]", "a"},
		{"[[:upper:]]", "A", "9"}, {"[[:space:]]", "\t", "x"}, {"[a-c]", "B", "z"},
	} {
		rules, err := parseSparsePatterns(tc.pattern, true)
		matcher := newSparseMatcher(rules)
		if err != nil || !matcher.includes(tc.yes) || matcher.includes(tc.no) || !referenceSparseIncludes(rules, tc.yes) || referenceSparseIncludes(rules, tc.no) {
			t.Fatalf("bracket %+v: %v", tc, err)
		}
	}
	for _, pattern := range []string{"[", "[[:unknown:]]", "[abc"} {
		rules, err := parseSparsePatterns(pattern, false)
		matcher := newSparseMatcher(rules)
		if err != nil || matcher.includes("a") || referenceSparseIncludes(rules, "a") {
			t.Fatalf("malformed bracket %q: %v", pattern, err)
		}
	}
	// Pin Git wildmatch.c WM_CASEFOLD semantics for bracket expressions:
	// standalone uppercase literals do not fold (matching nothing on folded
	// input), while ranges keep raw endpoints and fold uppercase bytes
	// covered by the range, and POSIX [:upper:] folds to ASCII letters.
	for _, tc := range []struct {
		pattern    string
		ignoreCase bool
		included   []string
		omitted    []string
	}{
		{"[D]", true, nil, []string{"d", "D", "a", "A"}},
		{"[!D]", true, []string{"d", "D", "a", "A", "9"}, nil},
		{`[\D]`, true, nil, []string{"d", "D", `\`}},
		{"[AD]", true, nil, []string{"a", "A", "d", "D"}},
		{"[Ad]", true, []string{"d", "D"}, []string{"a", "A"}},
		{"[D-]", true, []string{"-"}, []string{"d", "D", "a"}},
		{"[-D]", true, []string{"-"}, []string{"d", "D", "a"}},
		{"[D-A]", true, nil, []string{"a", "A", "b", "B", "c", "C", "d", "D"}},
		{"[d-a]", true, []string{"d", "D"}, []string{"a", "A", "b", "B", "c", "C"}},
		{"[a-C]", true, []string{"a", "A"}, []string{"b", "B", "c", "C"}},
		{"[c-A]", true, []string{"c", "C"}, []string{"a", "A", "b", "B"}},
		{"[z-a]", true, []string{"z", "Z"}, []string{"a", "A", "m", "M"}},
		{"[a-D]", true, []string{"a", "A"}, []string{"b", "B", "c", "C", "d", "D"}},
		{"[a-Z]", true, []string{"a", "A"}, []string{"b", "B", "z", "Z"}},
		{"[D-D]", true, []string{"d", "D"}, []string{"c", "C", "e", "E"}},
		{"[A-c]", true, []string{"a", "A", "b", "B", "c", "C", "d", "D", "z", "Z", "[", "^", "_", "`"}, []string{"@", "0", "{"}},
		{"[Z-a]", true, []string{"a", "A", "z", "Z", "[", "^", "_", "`"}, []string{"b", "B", "y", "Y"}},
		{"[B-a]", true, []string{"a", "A", "b", "B", "z", "Z", "[", "_"}, []string{"@", "0"}},
		{"[Z-y]", true, []string{"a", "A", "y", "Y", "z", "Z", "[", "_"}, []string{"@", "0"}},
		{"[A-_]", true, []string{"a", "A", "m", "M", "z", "Z", "[", "_"}, []string{"`", "@", "0"}},
		{"[D-a]", true, []string{"a", "A", "d", "D", "z", "Z", "[", "_"}, []string{"b", "B", "c", "C"}},
		{"[[:upper:]]", true, []string{"a", "A", "z", "Z"}, []string{"0", "_"}},
		{"[![:upper:]]", true, []string{"0", "_"}, []string{"a", "A", "z", "Z"}},
		{"[D]", false, []string{"D"}, []string{"d", "a"}},
		{"[!D]", false, []string{"d", "a"}, []string{"D"}},
		{"[D-A]", false, []string{"D"}, []string{"d", "A", "a"}},
		{"[A-c]", false, []string{"A", "D", "Z", "_", "a", "c"}, []string{"d", "z"}},
		{"[Z-a]", false, []string{"Z", "_", "a"}, []string{"A", "z"}},
		{"[[:upper:]]", false, []string{"A", "Z"}, []string{"a", "z", "0"}},
	} {
		rules, err := parseSparsePatterns("/"+tc.pattern, tc.ignoreCase)
		if err != nil {
			t.Fatalf("bracket %q (ignoreCase=%v): %v", tc.pattern, tc.ignoreCase, err)
		}
		matcher := newSparseMatcher(rules)
		for _, path := range tc.included {
			if got, ref := matcher.includes(path), referenceSparseIncludes(rules, path); !got || got != ref {
				t.Errorf("pattern %q (ignoreCase=%v) path %q: matcher=%v reference=%v, want true", tc.pattern, tc.ignoreCase, path, got, ref)
			}
		}
		for _, path := range tc.omitted {
			if got, ref := matcher.includes(path), referenceSparseIncludes(rules, path); got || got != ref {
				t.Errorf("pattern %q (ignoreCase=%v) path %q: matcher=%v reference=%v, want false", tc.pattern, tc.ignoreCase, path, got, ref)
			}
		}
	}
	// Non-ASCII and raw high bytes must still match byte-by-byte with optional
	// ASCII case folding and directory/ancestor slicing.
	for _, tc := range []struct {
		name       string
		patterns   string
		ignoreCase bool
		included   []string
		omitted    []string
	}{
		{
			name:       "utf8-and-high-bytes",
			patterns:   "/café/\n!/café/SKIP*\n/\xff/ok\n",
			ignoreCase: true,
			included:   []string{"CAFé/file", "café/nested/file", "\xff/OK"},
			omitted:    []string{"café/skip.txt", "CAFé/SKIP/child", "\xfe/ok"},
		},
		{
			name:       "empty-and-slashes",
			patterns:   "/*\n!/*/\n/a//b\n",
			ignoreCase: false,
			included:   []string{"", "root", "a//b"},
			omitted:    []string{"a/", "a/b"},
		},
		{
			name:       "empty-rules",
			patterns:   "",
			ignoreCase: false,
			included:   nil,
			omitted:    []string{"", "a", "a/b"},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			rules, err := parseSparsePatterns(tc.patterns, tc.ignoreCase)
			if err != nil {
				t.Fatal(err)
			}
			matcher := newSparseMatcher(rules)
			for _, path := range tc.included {
				if got, ref := matcher.includes(path), referenceSparseIncludes(rules, path); !got || got != ref {
					t.Errorf("path %q: matcher=%v reference=%v, want true", path, got, ref)
				}
			}
			for _, path := range tc.omitted {
				if got, ref := matcher.includes(path), referenceSparseIncludes(rules, path); got || got != ref {
					t.Errorf("path %q: matcher=%v reference=%v, want false", path, got, ref)
				}
			}
		})
	}
}

func BenchmarkSparsePatternsIncludes(b *testing.B) {
	patterns := "/*\n!/*/\n/cmd/\n/internal/\n!/internal/vendor/\n/docs/**/README*\n*.go\n!secret*\n"
	paths := []string{
		"internal/git/sparse_patterns.go",
		"internal/vendor/pkg/nested/file.go",
		"docs/a/b/c/README.md",
		"other/deep/nested/path/file.txt",
		"café/nested/UPPER/file.go",
	}
	for _, ignoreCase := range []bool{false, true} {
		name := "case-sensitive"
		if ignoreCase {
			name = "ignore-case"
		}
		rules, err := parseSparsePatterns(patterns, ignoreCase)
		if err != nil {
			b.Fatal(err)
		}
		b.Run(name, func(b *testing.B) {
			matcher := newSparseMatcher(rules)
			b.ResetTimer()
			for b.Loop() {
				for _, path := range paths {
					_ = matcher.includes(path)
				}
			}
		})
	}
}

func TestSparseStatusMissingAndStaged(t *testing.T) {
	t.Parallel()
	r, _, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
	before := testutil.ReadFile(t, index)
	if changes, err := r.Status(false); err != nil || len(changes) != 0 {
		t.Fatalf("clean sparse status: %+v %v", changes, err)
	}
	if !bytes.Equal(before, testutil.ReadFile(t, index)) {
		t.Fatal("status rewrote index")
	}
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	id, err := r.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	for i := range entries {
		if entries[i].Path == "omit/file" {
			entries[i].ID = id
		}
	}
	sparseIndexFixture(t, r, entries)
	changes, err := r.Status(false)
	if err != nil || len(changes) != 1 || changes[0].Path != "omit/file" || changes[0].Status != IndexModified {
		t.Fatalf("staged sparse status: %+v %v (base %s)", changes, err, base)
	}
}

func TestSparseCheckoutPreservesOmissionsFlagsAndUnrelatedState(t *testing.T) {
	t.Parallel()
	r, root, base, _ := setupSparse(t, "/*\n!/*/\n/keep/\n")
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	staged, err := r.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	for i := range entries {
		if entries[i].Path == "unrelated" {
			entries[i].ID = staged
		}
	}
	sparseIndexFixture(t, r, entries)
	testutil.WriteFile(t, filepath.Join(root, "unrelated"), []byte("unstaged"))
	testutil.WriteFile(t, filepath.Join(root, "untracked"), []byte("precious"))
	testutil.WriteFile(t, filepath.Join(root, ".gitignore"), []byte("ignored\n"))
	testutil.WriteFile(t, filepath.Join(root, "ignored"), []byte("ignored precious"))
	next := commitFiles(t, r, base, map[string]string{"keep/file": "next", "keep/new": "new", "omit/file": "next", "omit/new": "new", "newdir/file": "new"})
	if err := r.Checkout(base, next); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{"omit/file", "omit/new", "newdir/file"} {
		if _, err := os.Lstat(filepath.Join(root, path)); !os.IsNotExist(err) {
			t.Fatalf("materialized %s: %v", path, err)
		}
	}
	for path, want := range map[string]string{"keep/file": "next", "keep/new": "new", "unrelated": "unstaged", "untracked": "precious", "ignored": "ignored precious"} {
		if got := string(testutil.ReadFile(t, filepath.Join(root, path))); got != want {
			t.Fatalf("%s: %q", path, got)
		}
	}
	after, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range after {
		if entry.Path == "assumed" && !entry.AssumeValid {
			t.Fatal("lost assume-valid")
		}
		if (strings.HasPrefix(entry.Path, "omit/") || strings.HasPrefix(entry.Path, "newdir/")) && !entry.SkipWorktree {
			t.Fatalf("lost omission: %+v", entry)
		}
		if entry.Path == "unrelated" && entry.ID != staged {
			t.Fatal("lost staging")
		}
	}
}

func TestSparseCheckoutRenamesAcrossSelectionAndDeletes(t *testing.T) {
	t.Parallel()
	r, root, base, _ := setupSparse(t, "/keep/\n/assumed\n/unrelated\n")
	next := commitFiles(t, r, base, map[string]string{"keep/from-omit": "base", "omit/from-keep": "base"}, "keep/file", "omit/file")
	if err := r.Checkout(base, next); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{"keep/file", "omit/file", "omit/from-keep"} {
		if _, err := os.Lstat(filepath.Join(root, path)); !os.IsNotExist(err) {
			t.Fatalf("unexpected %s: %v", path, err)
		}
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "keep/from-omit"))); got != "base" {
		t.Fatal(got)
	}
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if entry.Path == "keep/file" || entry.Path == "omit/file" {
			t.Fatalf("retained deleted entry: %+v", entry)
		}
	}
}

func TestSparseCheckoutProtectsDirtyIgnoredAndStagedPaths(t *testing.T) {
	t.Parallel()
	for _, kind := range []string{"dirty", "ignored", "staged", "present-skipped"} {
		t.Run(kind, func(t *testing.T) {
			t.Parallel()
			r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
			path := "keep/file"
			if kind == "ignored" {
				path = "keep/new"
				testutil.WriteFile(t, filepath.Join(root, ".gitignore"), []byte("keep/new\n"))
			}
			if kind == "present-skipped" {
				path = "omit/file"
			}
			testutil.WriteFile(t, filepath.Join(root, path), []byte("precious"))
			if kind == "staged" {
				entries, err := r.IndexEntries()
				if err != nil {
					t.Fatal(err)
				}
				id, err := r.WriteBlob([]byte("staged"))
				if err != nil {
					t.Fatal(err)
				}
				for i := range entries {
					if entries[i].Path == path {
						entries[i].ID = id
					}
				}
				sparseIndexFixture(t, r, entries)
			}
			before := testutil.ReadFile(t, index)
			next := commitFiles(t, r, base, map[string]string{path: "replacement"})
			if err := r.Checkout(base, next); err == nil {
				t.Fatal("overwrote protected path")
			}
			if !bytes.Equal(before, testutil.ReadFile(t, index)) || string(testutil.ReadFile(t, filepath.Join(root, path))) != "precious" {
				t.Fatal("failed checkout changed state")
			}
		})
	}
}

func TestSparsePerFileFlagsWithoutSparseConfiguration(t *testing.T) {
	t.Parallel()
	r, root, base, _ := setupSparse(t, "")
	next := commitFiles(t, r, base, map[string]string{"omit/file": "next", "newdir/file": "new"})
	if err := r.Checkout(base, next); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Lstat(filepath.Join(root, "omit/file")); !os.IsNotExist(err) {
		t.Fatalf("materialized skipped path: %v", err)
	}
	if string(testutil.ReadFile(t, filepath.Join(root, "newdir/file"))) != "new" {
		t.Fatal("per-file flags incorrectly excluded new path")
	}
}

func TestSparseMergePreservesOmissions(t *testing.T) {
	t.Parallel()
	r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
	tip := commitFiles(t, r, base, map[string]string{"omit/file": "theirs"})
	if err := r.MergeCleanIntoIndex(tip); err != nil {
		t.Fatalf("sparse merge: %v", err)
	}
	merged, err := r.IndexTree()
	if err != nil || merged == (ID{}) {
		t.Fatalf("IndexTree: %s %v", merged, err)
	}
	after, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range after {
		if entry.Path == "omit/file" && !entry.SkipWorktree {
			t.Fatal("lost skip-worktree")
		}
	}
	if _, err := os.Stat(filepath.Join(filepath.Dir(index), "MERGE_HEAD")); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{filepath.Join(root, "omit/file")} {
		if _, err := os.Lstat(path); !os.IsNotExist(err) {
			t.Fatalf("merge guard changed %s: %v", path, err)
		}
	}
}

func TestSparseCheckoutFilemodeBooleans(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name        string
		configLine  string
		unset       bool
		wantErrText string
	}{
		{name: "false", configLine: "[core]\n\tfilemode = false\n"},
		{name: "zero", configLine: "[core]\n\tfilemode = 0\n"},
		{name: "no", configLine: "[core]\n\tfilemode = no\n"},
		{name: "off", configLine: "[core]\n\tfilemode = off\n"},
		{name: "False-mixed-case", configLine: "[core]\n\tfilemode = False\n"},
		{name: "empty", configLine: "[core]\n\tfilemode =\n"},
		{name: "unset-defaults-true", unset: true, wantErrText: "checkout would overwrite dirty mode"},
		{name: "true", configLine: "[core]\n\tfilemode = true\n", wantErrText: "checkout would overwrite dirty mode"},
		{name: "one", configLine: "[core]\n\tfilemode = 1\n", wantErrText: "checkout would overwrite dirty mode"},
		{name: "valueless-is-true", configLine: "[core]\n\tfilemode\n", wantErrText: "checkout would overwrite dirty mode"},
		{name: "invalid", configLine: "[core]\n\tfilemode = bogus\n", wantErrText: "read core.filemode"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			r, root, base, _ := setupSparse(t, "/*\n!/*/\n/keep/\n")
			paths, err := r.Paths()
			if err != nil {
				t.Fatal(err)
			}
			configPath := filepath.Join(paths.CommonDir, "config")
			if tc.unset {
				raw := string(testutil.ReadFile(t, configPath))
				var kept []string
				for _, line := range strings.Split(raw, "\n") {
					if strings.Contains(strings.ToLower(line), "filemode") {
						continue
					}
					kept = append(kept, line)
				}
				testutil.WriteFile(t, configPath, []byte(strings.Join(kept, "\n")))
			} else {
				raw := testutil.ReadFile(t, configPath)
				testutil.WriteFile(t, configPath, append(raw, []byte("\n"+tc.configLine)...))
			}
			if err := os.Chmod(filepath.Join(root, "keep/file"), 0755); err != nil {
				t.Fatal(err)
			}
			next := commitFiles(t, r, base, map[string]string{"keep/file": "next"})
			err = r.Checkout(base, next)
			if tc.wantErrText != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErrText) {
					t.Fatalf("got err=%v, want substring %q", err, tc.wantErrText)
				}
				return
			}
			if err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if got := string(testutil.ReadFile(t, filepath.Join(root, "keep/file"))); got != "next" {
				t.Fatalf("keep/file = %q, want %q", got, "next")
			}
		})
	}
}

func TestReadSparsePolicyRejectsSymlinkFIFOAndDirectory(t *testing.T) {
	t.Parallel()
	for _, kind := range []string{"symlink", "dangling", "fifo", "directory", "missing"} {
		t.Run(kind, func(t *testing.T) {
			t.Parallel()
			r, _, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
			next := commitFiles(t, r, base, map[string]string{"keep/file": "next"})
			sparsePath := filepath.Join(filepath.Dir(index), "info", "sparse-checkout")
			if err := os.Remove(sparsePath); err != nil {
				t.Fatal(err)
			}
			switch kind {
			case "symlink":
				target := filepath.Join(t.TempDir(), "patterns")
				testutil.WriteFile(t, target, []byte("/*\n"))
				if err := os.Symlink(target, sparsePath); err != nil {
					t.Fatal(err)
				}
			case "dangling":
				if err := os.Symlink(filepath.Join(t.TempDir(), "absent"), sparsePath); err != nil {
					t.Fatal(err)
				}
			case "fifo":
				if err := syscall.Mkfifo(sparsePath, 0600); err != nil {
					t.Fatal(err)
				}
			case "directory":
				if err := os.Mkdir(sparsePath, 0700); err != nil {
					t.Fatal(err)
				}
			case "missing":
				// Already removed.
			}
			err := r.Checkout(base, next)
			if kind == "missing" {
				if err == nil || !errors.Is(err, os.ErrNotExist) || !strings.Contains(err.Error(), "read sparse-checkout patterns") {
					t.Fatalf("missing sparse-checkout: got %v", err)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), "sparse-checkout patterns must be a regular file") {
				t.Fatalf("%s sparse-checkout: got %v", kind, err)
			}
		})
	}
}

func TestCheckoutRefreshesExternalIndexAndPreservesAttributes(t *testing.T) {
	t.Parallel()
	t.Run("sparse-policy", func(t *testing.T) {
		t.Parallel()
		r, root, base, _ := setupSparse(t, "/*\n!/*/\n/keep/\n")
		// Prime libgit2's cached index handle, then rewrite the index on disk so
		// Checkout must refresh it before validation and checkout.
		entries, err := r.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		for i := range entries {
			entries[i].SkipWorktree = entries[i].Path == "omit/file"
		}
		sparseIndexFixture(t, r, entries)

		next := commitFiles(t, r, base, map[string]string{
			".gitattributes": "keep/file text\n",
			"keep/file":      "updated-keep\n",
			"omit/file":      "updated-omit\n",
		})
		if err := r.Checkout(base, next); err != nil {
			t.Fatalf("Checkout: %v", err)
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "keep/file"))); got != "updated-keep\n" {
			t.Fatalf("keep/file = %q, want %q", got, "updated-keep\n")
		}
		if _, err := os.Lstat(filepath.Join(root, "omit/file")); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("omit/file materialized: %v", err)
		}
		after, err := r.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		var sawKeep, sawOmit bool
		for _, e := range after {
			if e.Path == "keep/file" {
				sawKeep = true
				if e.SkipWorktree {
					t.Fatalf("keep/file unexpectedly skip-worktree: %+v", e)
				}
			}
			if e.Path == "omit/file" {
				sawOmit = true
				if !e.SkipWorktree {
					t.Fatalf("omit/file missing skip-worktree: %+v", e)
				}
			}
		}
		if !sawKeep || !sawOmit {
			t.Fatalf("missing entries: sawKeep=%v sawOmit=%v", sawKeep, sawOmit)
		}
	})

	t.Run("sparse-flags-only", func(t *testing.T) {
		t.Parallel()
		r, root := fixture(t, false)
		base := commitFiles(t, r, ID{}, map[string]string{
			"keep/file": "base-keep\n",
			"omit/file": "base-omit\n",
		})
		publish(t, r, "refs/heads/main", base, ID{})
		checkoutInitial(t, r, base)
		// Prime libgit2's cached index with no skip-worktree flags, then add
		// skip-worktree on disk without touching r.
		entries, err := r.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		for i := range entries {
			entries[i].SkipWorktree = entries[i].Path == "omit/file"
		}
		sparseIndexFixture(t, r, entries)
		if err := os.Remove(filepath.Join(root, "omit/file")); err != nil {
			t.Fatal(err)
		}

		next := commitFiles(t, r, base, map[string]string{
			".gitattributes": "keep/file text\n",
			"keep/file":      "next-keep\n",
			"omit/file":      "next-omit\n",
		})
		if err := r.Checkout(base, next); err != nil {
			t.Fatalf("Checkout: %v", err)
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "keep/file"))); got != "next-keep\n" {
			t.Fatalf("keep/file = %q, want %q", got, "next-keep\n")
		}
		if _, err := os.Lstat(filepath.Join(root, "omit/file")); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("omit/file materialized despite refreshed skip-worktree flag: %v", err)
		}
		after, err := r.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		for _, e := range after {
			if e.Path == "omit/file" && !e.SkipWorktree {
				t.Fatalf("omit/file lost skip-worktree: %+v", e)
			}
		}
	})

	t.Run("ordinary", func(t *testing.T) {
		t.Parallel()
		r, root := fixture(t, false)
		base := commitFiles(t, r, ID{}, map[string]string{"keep/file": "base\n"})
		publish(t, r, "refs/heads/main", base, ID{})
		checkoutInitial(t, r, base)

		next := commitFiles(t, r, base, map[string]string{
			".gitattributes": "keep/file text\n",
			"keep/file":      "next\n",
		})
		if err := r.Checkout(base, next); err != nil {
			t.Fatalf("Checkout: %v", err)
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "keep/file"))); got != "next\n" {
			t.Fatalf("keep/file = %q, want %q", got, "next\n")
		}
	})
}

func BenchmarkCheckoutSparse(b *testing.B) {
	dir := b.TempDir()
	r, err := Init(dir, "", false)
	if err != nil {
		b.Fatal(err)
	}
	b.Cleanup(func() { r.Close() })

	buildCommit := func(parent ID, keepValue, omitValue string) ID {
		var keepEntries, omitEntries []TreeEntry
		for i := range 50 {
			keepBlob, err := r.WriteBlob([]byte(fmt.Sprintf("%s-%02d\n", keepValue, i)))
			if err != nil {
				b.Fatal(err)
			}
			keepEntries = append(keepEntries, TreeEntry{
				Name: fmt.Sprintf("file-%02d.txt", i),
				ID:   keepBlob,
				Mode: 0100644,
			})
			omitBlob, err := r.WriteBlob([]byte(fmt.Sprintf("%s-%02d\n", omitValue, i)))
			if err != nil {
				b.Fatal(err)
			}
			omitEntries = append(omitEntries, TreeEntry{
				Name: fmt.Sprintf("file-%02d.txt", i),
				ID:   omitBlob,
				Mode: 0100644,
			})
		}
		keepTree, err := r.WriteTree(keepEntries)
		if err != nil {
			b.Fatal(err)
		}
		omitTree, err := r.WriteTree(omitEntries)
		if err != nil {
			b.Fatal(err)
		}
		rootTree, err := r.WriteTree([]TreeEntry{
			{Name: "keep", ID: keepTree, Mode: 0040000},
			{Name: "omit", ID: omitTree, Mode: 0040000},
		})
		if err != nil {
			b.Fatal(err)
		}
		var parents []ID
		if parent != (ID{}) {
			parents = []ID{parent}
		}
		id, err := r.WriteCommit(rootTree, parents, testSignature, testSignature, "bench\n")
		if err != nil {
			b.Fatal(err)
		}
		return id
	}

	emptyTree, err := r.WriteTree(nil)
	if err != nil {
		b.Fatal(err)
	}
	emptyCommit, err := r.WriteCommit(emptyTree, nil, testSignature, testSignature, "empty\n")
	if err != nil {
		b.Fatal(err)
	}
	first := buildCommit(ID{}, "first", "first")
	second := buildCommit(first, "second", "second")
	tx, err := r.Prepare("refs/heads/main", first, map[string]ID{"refs/heads/main": ID{}}, testSignature, "bench")
	if err != nil {
		b.Fatal(err)
	}
	if err := tx.Commit(); err != nil {
		tx.Close()
		b.Fatal(err)
	}
	tx.Close()
	if err := r.Checkout(emptyCommit, first); err != nil {
		b.Fatal(err)
	}
	if err := r.SetLocalConfig("core.sparseCheckout", "true"); err != nil {
		b.Fatal(err)
	}
	paths, err := r.Paths()
	if err != nil {
		b.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(paths.GitDir, "info"), 0700); err != nil {
		b.Fatal(err)
	}
	var patterns strings.Builder
	patterns.WriteString("/*\n!/*/\n/keep/\n")
	for i := range 50 {
		fmt.Fprintf(&patterns, "/extra-pattern-%02d/**/*.go\n", i)
	}
	if err := os.WriteFile(filepath.Join(paths.GitDir, "info", "sparse-checkout"), []byte(patterns.String()), 0600); err != nil {
		b.Fatal(err)
	}
	if err := r.Checkout(first, first); err != nil {
		b.Fatal(err)
	}

	from, to := first, second
	b.ReportAllocs()
	b.ResetTimer()
	for b.Loop() {
		if err := r.Checkout(from, to); err != nil {
			b.Fatal(err)
		}
		from, to = to, from
	}
}

func TestReadPreallocated(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	cases := []struct {
		name     string
		content  []byte
		sizeHint int64
	}{
		{name: "empty-zero-hint", content: nil, sizeHint: 0},
		{name: "small-exact", content: []byte("hello, world\n"), sizeHint: 13},
		{name: "large-exact", content: bytes.Repeat([]byte("abcdef0123456789"), 256), sizeHint: 4096},
		{name: "grew-from-zero", content: bytes.Repeat([]byte("x"), 1024), sizeHint: 0},
		{name: "grew-from-small", content: bytes.Repeat([]byte("y"), 1024), sizeHint: 4},
		{name: "shrunk", content: []byte("short"), sizeHint: 4096},
		{name: "negative-hint", content: []byte("fallback"), sizeHint: -1},
		{name: "max-int-hint", content: []byte("overflow-guard"), sizeHint: math.MaxInt},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			path := filepath.Join(dir, tc.name)
			testutil.WriteFile(t, path, tc.content)
			f, _, err := openRegularFile(path)
			if err != nil {
				t.Fatal(err)
			}
			defer f.Close()
			got, err := state.ReadPreallocated(f, tc.sizeHint)
			if err != nil {
				t.Fatalf("state.ReadPreallocated: %v", err)
			}
			if !bytes.Equal(got, tc.content) {
				t.Fatalf("got %d bytes (%q), want %d bytes (%q)", len(got), got, len(tc.content), tc.content)
			}
		})
	}
}

func TestSparseCheckCleanMultiFileMergeAndValidation(t *testing.T) {
	t.Parallel()

	t.Run("mixed-clean-merge", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		attrs := "crlf.txt text eol=crlf\nempty-crlf.txt text eol=crlf\nutf16.txt working-tree-encoding=UTF-16LE -text\n"
		base := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": attrs,
			"plain.txt":      "base-plain\n",
			"empty.txt":      "",
			"empty-crlf.txt": "",
			"crlf.txt":       "line1\nline2\n",
			"utf16.txt":      "hello\n",
			"delete.txt":     "gone\n",
			"ours.txt":       "base-ours\n",
		})
		linkBlob, err := repo.WriteBlob([]byte("plain.txt"))
		if err != nil {
			t.Fatal(err)
		}
		baseTree, err := repo.EditTree(base, []TreeEdit{{Path: "link", ID: linkBlob, Mode: 0120000}})
		if err != nil {
			t.Fatal(err)
		}
		base, err = repo.WriteCommit(baseTree, nil, testSignature, testSignature, "base-with-link\n")
		if err != nil {
			t.Fatal(err)
		}
		ours := commitFiles(t, repo, base, map[string]string{
			"ours.txt": "ours-updated\n",
		})
		theirs := commitFiles(t, repo, base, map[string]string{
			"plain.txt":      "theirs-plain\n",
			"empty.txt":      "now-nonempty\n",
			"empty-crlf.txt": "crlf-now\n",
			"crlf.txt":       "line1\nline2-theirs\n",
			"utf16.txt":      "world\n",
			"added.txt":      "brand-new\n",
		})
		theirsTree, err := repo.EditTree(theirs, []TreeEdit{{Path: "delete.txt", Mode: 0}})
		if err != nil {
			t.Fatal(err)
		}
		theirs, err = repo.WriteCommit(theirsTree, []ID{base}, testSignature, testSignature, "theirs-delete\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/main", ours, ID{})
		checkoutInitial(t, repo, ours)

		// Verify CRLF and UTF-16LE files were actually materialized in their working-tree encodings.
		if got := testutil.ReadFile(t, filepath.Join(root, "crlf.txt")); !bytes.Equal(got, []byte("line1\r\nline2\r\n")) {
			t.Fatalf("crlf.txt = %q, want CRLF", got)
		}
		if got := testutil.ReadFile(t, filepath.Join(root, "utf16.txt")); !bytes.Equal(got, []byte{'h', 0, 'e', 0, 'l', 0, 'l', 0, 'o', 0, '\n', 0}) {
			t.Fatalf("utf16.txt = %x, want UTF-16LE", got)
		}

		if err := repo.MergeCleanIntoIndex(theirs); err != nil {
			t.Fatalf("MergeCleanIntoIndex: %v", err)
		}
		if got := testutil.ReadFile(t, filepath.Join(root, "crlf.txt")); !bytes.Equal(got, []byte("line1\r\nline2-theirs\r\n")) {
			t.Fatalf("merged crlf.txt = %q", got)
		}
		if got := testutil.ReadFile(t, filepath.Join(root, "utf16.txt")); !bytes.Equal(got, []byte{'w', 0, 'o', 0, 'r', 0, 'l', 0, 'd', 0, '\n', 0}) {
			t.Fatalf("merged utf16.txt = %x", got)
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "added.txt"))); got != "brand-new\n" {
			t.Fatalf("added.txt = %q", got)
		}
		if _, err := os.Lstat(filepath.Join(root, "delete.txt")); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("delete.txt still present: %v", err)
		}
	})

	t.Run("dirty-and-validation-errors", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name    string
			mutate  func(t *testing.T, repo *Repository, root string)
			wantErr string
		}{
			{
				name: "dirty-unfiltered",
				mutate: func(t *testing.T, _ *Repository, root string) {
					testutil.WriteFile(t, filepath.Join(root, "plain.txt"), []byte("dirty\n"))
				},
				wantErr: `checkout would overwrite dirty path "plain.txt"`,
			},
			{
				name: "dirty-filtered",
				mutate: func(t *testing.T, _ *Repository, root string) {
					testutil.WriteFile(t, filepath.Join(root, "crlf.txt"), []byte("dirty\r\n"))
				},
				wantErr: `checkout would overwrite dirty path "crlf.txt"`,
			},
			{
				name: "dirty-utf16",
				mutate: func(t *testing.T, _ *Repository, root string) {
					testutil.WriteFile(t, filepath.Join(root, "utf16.txt"), []byte{'x', 0, '\n', 0})
				},
				wantErr: `checkout would overwrite dirty path "utf16.txt"`,
			},
			{
				name: "invalid-utf16-worktree-comparison",
				mutate: func(t *testing.T, _ *Repository, root string) {
					testutil.WriteFile(t, filepath.Join(root, "utf16.txt"), []byte("odd"))
				},
				wantErr: `checkout would overwrite dirty path "utf16.txt"`,
			},
			{
				name: "invalid-boolean-worktree-encoding-attribute",
				mutate: func(t *testing.T, _ *Repository, root string) {
					testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("crlf.txt text eol=crlf\nutf16.txt working-tree-encoding -text\n"))
				},
				wantErr: "true/false and empty assignments are unsupported",
			},
			{
				name: "dirty-filemode-enforced",
				mutate: func(t *testing.T, repo *Repository, root string) {
					if err := repo.SetLocalConfig("core.filemode", "true"); err != nil {
						t.Fatal(err)
					}
					if err := os.Chmod(filepath.Join(root, "plain.txt"), 0755); err != nil {
						t.Fatal(err)
					}
				},
				wantErr: `checkout would overwrite dirty mode at "plain.txt"`,
			},
			{
				name: "dirty-filemode-ignored-when-false",
				mutate: func(t *testing.T, repo *Repository, root string) {
					if err := repo.SetLocalConfig("core.filemode", "false"); err != nil {
						t.Fatal(err)
					}
					if err := os.Chmod(filepath.Join(root, "plain.txt"), 0755); err != nil {
						t.Fatal(err)
					}
				},
			},
			{
				name: "refreshed-worktree-gitattributes-external-clean-filter",
				mutate: func(t *testing.T, repo *Repository, root string) {
					// Prime attribute cache first via a read-only validation call, then
					// add an external clean filter in worktree .gitattributes so only the
					// hoisted attribute flush in planSparseIndexWithDiff detects it.
					if err := repo.ValidateWorktreePaths([]string{"plain.txt"}); err != nil {
						t.Fatal(err)
					}
					if err := repo.SetLocalConfig("filter.custom.clean", "never-run"); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("plain.txt filter=custom\ncrlf.txt text eol=crlf\nutf16.txt working-tree-encoding=UTF-16LE -text\n"))
				},
				wantErr: "external filter",
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				repo, root := fixture(t, false)
				base := commitFiles(t, repo, ID{}, map[string]string{
					".gitattributes": "crlf.txt text eol=crlf\nutf16.txt working-tree-encoding=UTF-16LE -text\n",
					"plain.txt":      "base-plain\n",
					"crlf.txt":       "line1\n",
					"utf16.txt":      "hello\n",
					"ours.txt":       "base-ours\n",
				})
				ours := commitFiles(t, repo, base, map[string]string{"ours.txt": "ours\n"})
				theirs := commitFiles(t, repo, base, map[string]string{
					"plain.txt": "theirs-plain\n",
					"crlf.txt":  "line2\n",
					"utf16.txt": "world\n",
				})
				publish(t, repo, "refs/heads/main", ours, ID{})
				checkoutInitial(t, repo, ours)

				tc.mutate(t, repo, root)
				err := repo.MergeCleanIntoIndex(theirs)
				if tc.wantErr == "" {
					if err != nil {
						t.Fatalf("unexpected error: %v", err)
					}
					return
				}
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("got err=%v, want substring %q", err, tc.wantErr)
				}
			})
		}
	})
}

func TestSparseCaseOnlyRenameIgnoreCase(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name        string
		from        string
		to          string
		baseContent string
		newContent  string
		omitted     bool
	}{
		{name: "materialized-lower-to-upper-unchanged", from: "keep/foo.txt", to: "keep/Foo.txt", baseContent: "same\n", newContent: "same\n", omitted: false},
		{name: "materialized-upper-to-lower-unchanged", from: "keep/Foo.txt", to: "keep/foo.txt", baseContent: "same\n", newContent: "same\n", omitted: false},
		{name: "materialized-lower-to-upper-modified", from: "keep/foo.txt", to: "keep/Foo.txt", baseContent: "before\n", newContent: "after\n", omitted: false},
		{name: "materialized-upper-to-lower-modified", from: "keep/Foo.txt", to: "keep/foo.txt", baseContent: "before\n", newContent: "after\n", omitted: false},
		{name: "omitted-lower-to-upper-unchanged", from: "omit/foo.txt", to: "omit/Foo.txt", baseContent: "same\n", newContent: "same\n", omitted: true},
		{name: "omitted-upper-to-lower-unchanged", from: "omit/Foo.txt", to: "omit/foo.txt", baseContent: "same\n", newContent: "same\n", omitted: true},
		{name: "omitted-lower-to-upper-modified", from: "omit/foo.txt", to: "omit/Foo.txt", baseContent: "before\n", newContent: "after\n", omitted: true},
		{name: "omitted-upper-to-lower-modified", from: "omit/Foo.txt", to: "omit/foo.txt", baseContent: "before\n", newContent: "after\n", omitted: true},
	}

	setupSparseCaseRepo := func(t *testing.T, initialPath, initialContent string) (*Repository, string, ID) {
		t.Helper()
		r, root := fixture(t, false)
		files := map[string]string{
			"keep/other.txt": "base\n",
			"omit/other.txt": "base\n",
			initialPath:      initialContent,
		}
		base := commitFiles(t, r, ID{}, files)
		publish(t, r, "refs/heads/main", base, ID{})
		checkoutInitial(t, r, base)
		entries, err := r.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		for i := range entries {
			entries[i].SkipWorktree = strings.HasPrefix(entries[i].Path, "omit/")
		}
		index := sparseIndexFixture(t, r, entries)
		if err := os.RemoveAll(filepath.Join(root, "omit")); err != nil {
			t.Fatal(err)
		}
		if err := r.SetLocalConfig("core.sparseCheckout", "true"); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(filepath.Join(filepath.Dir(index), "info"), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info", "sparse-checkout"), []byte("/*\n!/*/\n/keep/\n"))
		r = openWithIgnoreCase(t, r, root, true)
		return r, root, base
	}

	verifyState := func(t *testing.T, r *Repository, root string, commitID ID, from, to, wantContent string, wantOmitted bool) {
		t.Helper()
		entries, err := r.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		var foundFrom, foundTo bool
		var toSkip bool
		for _, e := range entries {
			switch e.Path {
			case from:
				foundFrom = true
			case to:
				foundTo = true
				toSkip = e.SkipWorktree
			}
		}
		if foundFrom || !foundTo {
			t.Fatalf("index entries mismatch: foundFrom=%v foundTo=%v entries=%+v", foundFrom, foundTo, entries)
		}
		if toSkip != wantOmitted {
			t.Fatalf("index %q SkipWorktree=%v, want %v", to, toSkip, wantOmitted)
		}
		if entry, err := r.Entry(commitID, from); err == nil {
			t.Fatalf("tree still has %q: %+v", from, entry)
		}
		entry, err := r.Entry(commitID, to)
		if err != nil {
			t.Fatalf("tree missing %q: %v", to, err)
		}
		data, err := r.Blob(entry.ID)
		if err != nil || string(data) != wantContent {
			t.Fatalf("tree %q = (%q, %v), want %q", to, data, err, wantContent)
		}
		if wantOmitted {
			if _, err := os.Lstat(filepath.Join(root, filepath.FromSlash(to))); !os.IsNotExist(err) {
				t.Fatalf("omitted path %q exists on disk: %v", to, err)
			}
			if _, err := os.Lstat(filepath.Join(root, filepath.FromSlash(from))); !os.IsNotExist(err) {
				t.Fatalf("old omitted path %q exists on disk: %v", from, err)
			}
		} else {
			if got := string(testutil.ReadFile(t, filepath.Join(root, filepath.FromSlash(to)))); got != wantContent {
				t.Fatalf("worktree %q = %q, want %q", to, got, wantContent)
			}
			assertExactDiskPath(t, root, to)
		}
		assertCleanRepo(t, r)
	}

	for _, tc := range cases {
		t.Run("merge/"+tc.name, func(t *testing.T) {
			t.Parallel()
			r, root, base := setupSparseCaseRepo(t, tc.from, tc.baseContent)
			ours := commitFiles(t, r, base, map[string]string{"keep/other.txt": "ours\n"})
			theirs := commitFiles(t, r, base, map[string]string{tc.to: tc.newContent}, tc.from)
			if err := r.Checkout(base, ours); err != nil {
				t.Fatal(err)
			}
			publish(t, r, "refs/heads/main", ours, base)

			if err := r.MergeCleanIntoIndex(theirs); err != nil {
				t.Fatalf("MergeCleanIntoIndex: %v", err)
			}
			mergedTree, err := r.IndexTree()
			if err != nil {
				t.Fatalf("IndexTree: %v", err)
			}
			merged, err := r.WriteCommit(mergedTree, []ID{ours, theirs}, testSignature, testSignature, "merge\n")
			if err != nil {
				t.Fatal(err)
			}
			publish(t, r, "refs/heads/main", merged, ours)
			if err := r.CleanupOperation(); err != nil {
				t.Fatal(err)
			}
			verifyState(t, r, root, merged, tc.from, tc.to, tc.newContent, tc.omitted)
		})

		t.Run("checkout/"+tc.name, func(t *testing.T) {
			t.Parallel()
			r, root, base := setupSparseCaseRepo(t, tc.from, tc.baseContent)
			target := commitFiles(t, r, base, map[string]string{tc.to: tc.newContent}, tc.from)
			if err := r.Checkout(base, target); err != nil {
				t.Fatalf("Checkout: %v", err)
			}
			publish(t, r, "refs/heads/main", target, base)
			verifyState(t, r, root, target, tc.from, tc.to, tc.newContent, tc.omitted)
		})
	}

	t.Run("checkout/refuses-dirty-materialized-case-only-rename", func(t *testing.T) {
		t.Parallel()
		r, root, base := setupSparseCaseRepo(t, "keep/foo.txt", "before\n")
		target := commitFiles(t, r, base, map[string]string{"keep/Foo.txt": "after\n"}, "keep/foo.txt")
		paths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		indexPath := filepath.Join(paths.GitDir, "index")
		beforeIndex := testutil.ReadFile(t, indexPath)

		testutil.WriteFile(t, filepath.Join(root, "keep/foo.txt"), []byte("dirty\n"))
		if err := r.Checkout(base, target); err == nil || !strings.Contains(err.Error(), "dirty") {
			t.Fatalf("expected dirty error, got %v", err)
		}
		if !bytes.Equal(beforeIndex, testutil.ReadFile(t, indexPath)) {
			t.Fatal("failed checkout mutated index")
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "keep/foo.txt"))); got != "dirty\n" {
			t.Fatalf("failed checkout mutated worktree: %q", got)
		}
	})

	t.Run("merge/refuses-untracked-at-target-for-omitted-case-only-rename", func(t *testing.T) {
		t.Parallel()
		r, root, base := setupSparseCaseRepo(t, "omit/foo.txt", "before\n")
		ours := commitFiles(t, r, base, map[string]string{"keep/other.txt": "ours\n"})
		theirs := commitFiles(t, r, base, map[string]string{"omit/Foo.txt": "after\n"}, "omit/foo.txt")
		if err := r.Checkout(base, ours); err != nil {
			t.Fatal(err)
		}
		publish(t, r, "refs/heads/main", ours, base)
		paths, err := r.Paths()
		if err != nil {
			t.Fatal(err)
		}
		indexPath := filepath.Join(paths.GitDir, "index")
		beforeIndex := testutil.ReadFile(t, indexPath)

		if err := os.MkdirAll(filepath.Join(root, "omit"), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(root, "omit/Foo.txt"), []byte("precious\n"))
		if err := r.MergeCleanIntoIndex(theirs); err == nil {
			t.Fatal("expected error protecting untracked file at omitted rename target")
		}
		if !bytes.Equal(beforeIndex, testutil.ReadFile(t, indexPath)) {
			t.Fatal("failed merge mutated index")
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "omit/Foo.txt"))); got != "precious\n" {
			t.Fatalf("failed merge mutated worktree: %q", got)
		}
	})

	t.Run("merge/preserves-already-staged-omitted-case-only-rename", func(t *testing.T) {
		t.Parallel()
		r, root, base := setupSparseCaseRepo(t, "omit/foo.txt", "before\n")
		ours := commitFiles(t, r, base, map[string]string{"keep/other.txt": "ours\n"})
		theirs := commitFiles(t, r, base, map[string]string{"omit/Foo.txt": "after\n"}, "omit/foo.txt")
		if err := r.Checkout(base, ours); err != nil {
			t.Fatal(err)
		}
		publish(t, r, "refs/heads/main", ours, base)

		entries, err := r.IndexEntries()
		if err != nil {
			t.Fatal(err)
		}
		afterID, err := r.WriteBlob([]byte("after\n"))
		if err != nil {
			t.Fatal(err)
		}
		for i := range entries {
			if entries[i].Path == "omit/foo.txt" {
				entries[i].Path = "omit/Foo.txt"
				entries[i].ID = afterID
			}
		}
		sparseIndexFixture(t, r, entries)

		if err := r.MergeCleanIntoIndex(theirs); err != nil {
			t.Fatalf("MergeCleanIntoIndex: %v", err)
		}
		mergedTree, err := r.IndexTree()
		if err != nil {
			t.Fatalf("IndexTree: %v", err)
		}
		merged, err := r.WriteCommit(mergedTree, []ID{ours, theirs}, testSignature, testSignature, "merge\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, r, "refs/heads/main", merged, ours)
		if err := r.CleanupOperation(); err != nil {
			t.Fatal(err)
		}
		verifyState(t, r, root, merged, "omit/foo.txt", "omit/Foo.txt", "after\n", true)
	})
}

const (
	sparseUpperPath = "omit/Foo.txt"
	sparseLowerPath = "omit/foo.txt"
)

var sparseCaseCollisionEdits = []struct {
	name    string
	updates map[string]string
	deletes []string
}{
	{name: "delete-lower", deletes: []string{sparseLowerPath}},
	{name: "delete-upper", deletes: []string{sparseUpperPath}},
	{name: "update-lower", updates: map[string]string{sparseLowerPath: "lower after\n"}},
	{name: "update-upper", updates: map[string]string{sparseUpperPath: "upper after\n"}},
	{name: "update-both", updates: map[string]string{sparseLowerPath: "lower after\n", sparseUpperPath: "upper after\n"}},
}

func setupSparseCaseCollision(t *testing.T) (*Repository, string, ID) {
	t.Helper()
	r, root := fixture(t, false)
	visible := commitFiles(t, r, ID{}, map[string]string{"keep/file": "base\n"})
	publish(t, r, "refs/heads/main", visible, ID{})
	checkoutInitial(t, r, visible)
	base := commitFiles(t, r, visible, map[string]string{
		sparseUpperPath: "upper before\n",
		sparseLowerPath: "lower before\n",
	})
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	// Seed both paths without ever materializing them; the filesystem may
	// be case-insensitive.
	for _, path := range []string{sparseUpperPath, sparseLowerPath} {
		entry, err := r.Entry(base, path)
		if err != nil {
			t.Fatal(err)
		}
		entries = append(entries, IndexEntry{Path: path, ID: entry.ID, Mode: entry.Mode, SkipWorktree: true})
	}
	index := sparseIndexFixture(t, r, entries)
	publish(t, r, "refs/heads/main", base, visible)
	if err := r.SetLocalConfig("core.sparseCheckout", "true"); err != nil {
		t.Fatal(err)
	}
	info := filepath.Join(filepath.Dir(index), "info")
	if err := os.MkdirAll(info, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(info, "sparse-checkout"), []byte("/*\n!/*/\n/keep/\n"))
	return openWithIgnoreCase(t, r, root, true), root, base
}

func assertSparseCaseCollisionIndex(t *testing.T, r *Repository, root string, want ID) {
	t.Helper()
	matches, err := r.IndexMatches(want)
	if err != nil || !matches {
		t.Errorf("IndexMatches(%s) = (%v, %v), want (true, nil)", want, matches, err)
	}
	entries, err := r.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if strings.HasPrefix(entry.Path, "omit/") && (!entry.SkipWorktree || entry.AssumeValid || entry.Stage != 0) {
			t.Errorf("incorrect sparse index flags: %+v", entry)
		}
	}
	if _, err := os.Lstat(filepath.Join(root, "omit")); !os.IsNotExist(err) {
		t.Errorf("omitted directory unexpectedly present: %v", err)
	}
}

func TestSparseCheckoutCaseCollidingOmissions(t *testing.T) {
	t.Parallel()
	for _, tc := range sparseCaseCollisionEdits {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			r, root, base := setupSparseCaseCollision(t)
			target := commitFiles(t, r, base, tc.updates, tc.deletes...)
			if err := r.Checkout(base, target); err != nil {
				t.Fatalf("Checkout: %v", err)
			}
			assertSparseCaseCollisionIndex(t, r, root, target)
		})
	}
}

// Forward-scanning, unmemoized reference oracle for sparse pattern evaluation.
func referenceSparseIncludes(p sparsePatterns, path string) bool {
	if len(p.rules) == 0 {
		return false
	}
	var encoded strings.Builder
	for i := 0; i < len(path); i++ {
		encoded.WriteRune(rune(path[i]))
	}
	raw := encoded.String()
	folded := sparseFoldASCII(raw)
	included := false
	for start := 0; ; {
		slash := strings.IndexByte(raw[start:], '/')
		directory := slash >= 0
		end := len(raw)
		if directory {
			end = start + slash
		}
		candidate := raw[:end]
		if p.ignoreCase {
			candidate = folded[:end]
		}
		for _, rule := range p.rules {
			if rule.directory && !directory {
				continue
			}
			if rule.match.MatchString(candidate) {
				included = rule.include
			}
		}
		if !directory {
			break
		}
		start = end + 1
	}
	return included
}

func TestSparseMatcherParityAndReverseScan(t *testing.T) {
	t.Parallel()

	suites := []struct {
		name     string
		patterns string
		paths    []string
	}{
		{
			name:     "cone-and-shadowed-negations",
			patterns: "/*\n!/*/\n/a/\n/a/b/\n!/a/b/c/\n/a/b/c/d/\n!/a/b/c/d/skip.txt\n/a/b/c/d/skip.txt\n!/a/b/c/d/skip.txt\n",
			paths: []string{
				"root.txt",
				"a",
				"a-other/file.txt",
				"a.txt",
				"a/file.txt",
				"a/b",
				"a/b-other/file.txt",
				"a/b.txt",
				"a/b/file.txt",
				"a/b/c/file.txt",
				"a/b/c/d/keep.txt",
				"a/b/c/d/skip.txt",
				"a/b/c/d/sub/deep.txt",
				"a/b/c/e/file.txt",
				"a/b/z.txt",
				"a/b2/file.txt",
				"other/file.txt",
			},
		},
		{
			name:     "noncone-complex-negated-and-wildcards",
			patterns: "/*\n!/vendor/\n/vendor/keep/\n!/vendor/keep/secret*\n/vendor/keep/secret-allow.go\n*.go\n!*.gen.go\n/docs/**/README*\n!/docs/private/\n/docs/private/public.md\n",
			paths: []string{
				"main.go",
				"main.gen.go",
				"docs/README.md",
				"docs/a/b/README.txt",
				"docs/a/b/other.txt",
				"docs/private/README.md",
				"docs/private/public.md",
				"docs/private/sub/code.go",
				"docs/private/sub/code.gen.go",
				"vendor/a.txt",
				"vendor/a.go",
				"vendor/keep/file.txt",
				"vendor/keep/secret.txt",
				"vendor/keep/secret.go",
				"vendor/keep/secret/nested.txt",
				"vendor/keep/secret/nested.go",
				"vendor/keep/secret-allow.go",
				"vendor-extra/file.txt",
			},
		},
		{
			name:     "directory-vs-file-shadowing",
			patterns: "/*\n!/*/\n/foo\n!/foo/\n/bar/\n!/bar\nfoo\n!foo/\n/sub/item/\n!/sub/item\n",
			paths: []string{
				"foo",
				"foo/a",
				"foo/sub/b",
				"bar",
				"bar/a",
				"sub/item",
				"sub/item/a",
				"sub/item/b",
				"sub/item2/a",
				"other/foo",
				"other/foo/a",
			},
		},
		{
			name:     "edge-slashes-empty-and-high-bytes",
			patterns: "/*\n!/*/\n/a//b\n/café/\n!/café/SKIP*\n/\xff/\n!/\xff/no\n",
			paths: []string{
				"",
				"/",
				"/a",
				"/b",
				"a",
				"a/",
				"a//b",
				"a//c",
				"a/b",
				"café/a.txt",
				"café/b.txt",
				"CAFé/SKIP/child.txt",
				"CAFé/SKIP/other.txt",
				"café/nested/file.txt",
				"\xfe/ok",
				"\xff/ok",
				"\xff/no",
				"\xff/sub/ok",
			},
		},
		{
			name:     "case-interleaving",
			patterns: "/*\n!/*/\n/alpha/\n!/alpha/beta/\n/alpha/beta/keep.txt\n",
			paths: []string{
				"ALPHA/a.txt",
				"alpha/b.txt",
				"Alpha/BETA/drop.txt",
				"alpha/beta/KEEP.txt",
				"ALPHA/Beta/keep.txt",
				"alpha/BETA/other.txt",
				"Alpha/c.txt",
			},
		},
		{
			name:     "empty-rules",
			patterns: "",
			paths:    []string{"", "a", "a/b", "a/b/c"},
		},
	}

	for _, suite := range suites {
		for _, ignoreCase := range []bool{false, true} {
			name := fmt.Sprintf("%s/ignoreCase=%v", suite.name, ignoreCase)
			t.Run(name, func(t *testing.T) {
				t.Parallel()
				rules, err := parseSparsePatterns(suite.patterns, ignoreCase)
				if err != nil {
					t.Fatal(err)
				}

				sorted := slices.Clone(suite.paths)
				slices.Sort(sorted)
				reversed := slices.Clone(sorted)
				slices.Reverse(reversed)

				orders := []struct {
					label string
					paths []string
				}{
					{"sorted", sorted},
					{"reversed", reversed},
					{"original", suite.paths},
				}

				for _, order := range orders {
					matcher := newSparseMatcher(rules)
					for _, path := range order.paths {
						want := referenceSparseIncludes(rules, path)
						if got := matcher.includes(path); got != want {
							t.Errorf("%s: matcher.includes(%q) = %v, want %v", order.label, path, got, want)
						}
					}
				}
			})
		}
	}
}

func TestSparseCheckoutPreflightParity(t *testing.T) {
	t.Parallel()

	t.Run("external-filters-on-modified-kept-file", func(t *testing.T) {
		t.Parallel()
		for _, sparseConfig := range []bool{true, false} {
			for _, command := range []string{"clean", "smudge", "process"} {
				name := fmt.Sprintf("sparseConfig=%v/%s", sparseConfig, command)
				t.Run(name, func(t *testing.T) {
					t.Parallel()
					patterns := ""
					if sparseConfig {
						patterns = "/*\n!/*/\n/keep/\n"
					}
					r, root, base, _ := setupSparse(t, patterns)
					withAttr := commitFiles(t, r, base, map[string]string{
						".gitattributes": "keep/file filter=custom\n",
					})
					if err := r.Checkout(base, withAttr); err != nil {
						t.Fatal(err)
					}
					next := commitFiles(t, r, withAttr, map[string]string{
						"keep/file": "updated\n",
					})
					if err := r.SetLocalConfig("filter.custom."+command, "never-run"); err != nil {
						t.Fatal(err)
					}
					before := testutil.SnapshotTree(t, root)
					err := r.Checkout(withAttr, next)
					if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "keep/file") || !strings.Contains(err.Error(), "("+command+")") {
						t.Fatalf("Checkout(%s) = %v, want external filter error on keep/file (%s)", name, err, command)
					}
					if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
						t.Fatal("rejected sparse checkout mutated repository state")
					}
				})
			}
		}
	})

	t.Run("target-nested-gitattributes-smudge-and-process", func(t *testing.T) {
		t.Parallel()
		for _, command := range []string{"smudge", "process"} {
			t.Run(command, func(t *testing.T) {
				t.Parallel()
				r, root, base, _ := setupSparse(t, "/*\n!/*/\n/keep/\n")
				next := commitFiles(t, r, base, map[string]string{
					"keep/.gitattributes": "file filter=custom\n",
					"keep/file":           "updated\n",
				})
				if err := r.SetLocalConfig("filter.custom."+command, "never-run"); err != nil {
					t.Fatal(err)
				}
				before := testutil.SnapshotTree(t, root)
				err := r.Checkout(base, next)
				if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "keep/file") {
					t.Fatalf("got err=%v, want external filter on keep/file", err)
				}
				if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
					t.Fatal("rejected sparse checkout mutated repository state")
				}
			})
		}
	})

	t.Run("clean-only-filter-add-vs-delete-and-smudge-only-delete", func(t *testing.T) {
		t.Parallel()
		r, root, base, _ := setupSparse(t, "/*\n!/*/\n/keep/\n")
		withAttr := commitFiles(t, r, base, map[string]string{
			".gitattributes":      "keep/cleanonly.txt filter=cleanonly\nkeep/smudgeonly.txt filter=smudgeonly\n",
			"keep/smudgeonly.txt": "existing\n",
		})
		if err := r.Checkout(base, withAttr); err != nil {
			t.Fatal(err)
		}
		if err := r.SetLocalConfig("filter.cleanonly.clean", "never-run"); err != nil {
			t.Fatal(err)
		}
		if err := r.SetLocalConfig("filter.smudgeonly.smudge", "never-run"); err != nil {
			t.Fatal(err)
		}

		// Adding an absent clean-only file and deleting a smudge-only file both succeed.
		added := commitFiles(t, r, withAttr, map[string]string{
			"keep/cleanonly.txt": "created\n",
		}, "keep/smudgeonly.txt")
		if err := r.Checkout(withAttr, added); err != nil {
			t.Fatalf("Checkout adding clean-only / deleting smudge-only failed: %v", err)
		}
		if got := string(testutil.ReadFile(t, filepath.Join(root, "keep/cleanonly.txt"))); got != "created\n" {
			t.Fatalf("keep/cleanonly.txt = %q", got)
		}
		if _, err := os.Lstat(filepath.Join(root, "keep/smudgeonly.txt")); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("keep/smudgeonly.txt still exists: %v", err)
		}

		// Now keep/cleanonly.txt exists as a regular file; deleting it requires clean
		// validation and must fail closed.
		deleted := commitFiles(t, r, added, nil, "keep/cleanonly.txt")
		before := testutil.SnapshotTree(t, root)
		err := r.Checkout(added, deleted)
		if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "keep/cleanonly.txt") {
			t.Fatalf("Checkout deleting existing clean-only file = %v, want external filter error", err)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
			t.Fatal("rejected sparse checkout mutated repository state")
		}
	})

	t.Run("pattern-transitions-enforce-clean-smudge-and-encoding", func(t *testing.T) {
		t.Parallel()

		t.Run("contract-clean-filter", func(t *testing.T) {
			t.Parallel()
			r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
			withAttr := commitFiles(t, r, base, map[string]string{
				".gitattributes": "keep/file filter=custom\n",
			})
			if err := r.Checkout(base, withAttr); err != nil {
				t.Fatal(err)
			}
			if err := r.SetLocalConfig("filter.custom.clean", "never-run"); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info/sparse-checkout"), []byte("/*\n!/*/\n"))
			before := testutil.SnapshotTree(t, root)
			err := r.Checkout(withAttr, withAttr)
			if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "keep/file") {
				t.Fatalf("contract transition = %v, want external filter on keep/file", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("rejected contraction mutated repository state")
			}
		})

		t.Run("expand-smudge-filter", func(t *testing.T) {
			t.Parallel()
			r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
			withAttr := commitFiles(t, r, base, map[string]string{
				".gitattributes": "omit/file filter=custom\n",
			})
			if err := r.Checkout(base, withAttr); err != nil {
				t.Fatal(err)
			}
			if err := r.SetLocalConfig("filter.custom.smudge", "never-run"); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info/sparse-checkout"), []byte("/*\n!/*/\n/keep/\n/omit/\n"))
			before := testutil.SnapshotTree(t, root)
			err := r.Checkout(withAttr, withAttr)
			if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "omit/file") {
				t.Fatalf("expand transition = %v, want external filter on omit/file", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("rejected expansion mutated repository state")
			}
		})

		t.Run("expand-unknown-encoding", func(t *testing.T) {
			t.Parallel()
			r, root, base, index := setupSparse(t, "/*\n!/*/\n/keep/\n")
			withAttr := commitFiles(t, r, base, map[string]string{
				".gitattributes": "omit/file working-tree-encoding=UNKNOWN-TEST-ENCODING\n",
			})
			if err := r.Checkout(base, withAttr); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, filepath.Join(filepath.Dir(index), "info/sparse-checkout"), []byte("/*\n!/*/\n/keep/\n/omit/\n"))
			before := testutil.SnapshotTree(t, root)
			err := r.Checkout(withAttr, withAttr)
			if err == nil || !strings.Contains(err.Error(), "UNKNOWN-TEST-ENCODING") {
				t.Fatalf("expand unknown encoding = %v, want encoding error", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("rejected expansion mutated repository state")
			}
		})

		t.Run("worktree-boolean-encoding-attribute", func(t *testing.T) {
			t.Parallel()
			r, root, base, _ := setupSparse(t, "/*\n!/*/\n/keep/\n")
			next := commitFiles(t, r, base, map[string]string{"keep/file": "updated\n"})
			testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("keep/file working-tree-encoding\n"))
			before := testutil.SnapshotTree(t, root)
			err := r.Checkout(base, next)
			if err == nil || !strings.Contains(err.Error(), "true/false and empty assignments are unsupported") {
				t.Fatalf("boolean working-tree-encoding = %v, want unsupported assignment error", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("rejected checkout mutated repository state")
			}
		})
	})
}

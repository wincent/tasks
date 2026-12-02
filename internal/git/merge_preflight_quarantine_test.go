package git

import (
	"crypto/sha1"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func mergePreflightBlobID(content string) ID {
	return ID(sha1.Sum([]byte(fmt.Sprintf("blob %d\x00%s", len(content), content))))
}

func TestNativeMergePreflightQuarantinesEarlierBlobs(t *testing.T) {
	t.Parallel()
	// Factor orthogonally: cover all 3 object layouts with driver rejection
	// plus filter and existing-object rejections on loose objects, and verify
	// repeat-attempt idempotency once.
	cases := []struct {
		layout    string
		rejection string
		attempts  int
	}{
		{layout: "loose", rejection: "driver", attempts: 2},
		{layout: "packed", rejection: "driver", attempts: 1},
		{layout: "alternate", rejection: "driver", attempts: 1},
		{layout: "loose", rejection: "filter", attempts: 1},
		{layout: "loose", rejection: "existing-object", attempts: 1},
	}
	for _, tc := range cases {
		layout, rejection, attempts := tc.layout, tc.rejection, tc.attempts
		t.Run(layout+"/"+rejection, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			attributes := "z.txt merge=custom\n"
			if rejection != "driver" {
				attributes = "z.txt filter=custom\n"
			}
			base := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": attributes, "a.txt": "one\ntwo\nthree\nfour\nfive\n", "z.txt": "one\ntwo\nthree\nfour\nfive\n"})
			left := commitFiles(t, repo, base, map[string]string{"a.txt": "left\ntwo\nthree\nfour\nfive\n", "z.txt": "left\ntwo\nthree\nfour\nfive\n"})
			right := commitFiles(t, repo, base, map[string]string{"a.txt": "one\ntwo\nthree\nfour\nright\n", "z.txt": "one\ntwo\nthree\nfour\nright\n"})
			publish(t, repo, "refs/heads/main", left, ID{})
			publish(t, repo, "refs/heads/source", right, ID{})
			checkoutInitial(t, repo, left)
			key, want := "merge.custom.driver", "external merge driver"
			if rejection != "driver" {
				key, want = "filter.custom.smudge", "external filter"
			}
			if err := repo.SetLocalConfig(key, "never-execute-this"); err != nil {
				t.Fatal(err)
			}
			merged := "left\ntwo\nthree\nfour\nright\n"
			id := mergePreflightBlobID(merged)
			if rejection == "existing-object" {
				if _, err := repo.WriteBlob([]byte(merged)); err != nil {
					t.Fatal(err)
				}
			} else if _, err := repo.Blob(id); err == nil {
				t.Fatal("fixture already contains merged blob")
			}
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			roots := []string{root}
			if layout == "packed" {
				repo.Close()
				mergePreflightPack(t, filepath.Join(paths.CommonDir, "objects"))
				repo, err = Open(root)
				if err != nil {
					t.Fatal(err)
				}
				defer repo.Close()
			}
			if layout == "alternate" {
				// Reopen cold, so all object reads must traverse the alternate.
				repo.Close()
				alternate := filepath.Join(t.TempDir(), "objects")
				objects := filepath.Join(paths.CommonDir, "objects")
				if err := os.Rename(objects, alternate); err != nil {
					t.Fatal(err)
				}
				if err := os.MkdirAll(filepath.Join(objects, "info"), 0700); err != nil {
					t.Fatal(err)
				}
				testutil.WriteFile(t, filepath.Join(objects, "info", "alternates"), []byte(alternate+"\n"))
				roots = append(roots, alternate)
				repo, err = Open(root)
				if err != nil {
					t.Fatal(err)
				}
				defer repo.Close()
			}
			before := testutil.SnapshotTree(t, roots...)
			for attempt := 0; attempt < attempts; attempt++ {
				_, err := repo.MergeCleanIntoIndex(right)
				if err == nil || !strings.Contains(err.Error(), want) || !strings.Contains(err.Error(), "z.txt") {
					t.Fatalf("%v", err)
				}
				if after := testutil.SnapshotTree(t, roots...); !reflect.DeepEqual(before, after) {
					t.Fatal("rejection changed ODB/index/worktree/refs/operation state")
				}
				if rejection != "existing-object" {
					if _, err := repo.Blob(id); err == nil {
						t.Fatal("quarantined blob leaked into live ODB/cache")
					}
				}
			}
			expectRef(t, repo, "refs/heads/main", left)
			expectRef(t, repo, "refs/heads/source", right)
			// The original ODB/config remain usable after rejection. A later
			// ordinary merge persists its blobs instead of relying on a cache.
			if err := repo.SetLocalConfig(key, ""); err != nil {
				t.Fatal(err)
			}
			if _, err = repo.MergeCleanIntoIndex(right); err != nil {
				t.Fatalf("%v", err)
			}
			opened, err := Open(root)
			if err != nil {
				t.Fatal(err)
			}
			defer opened.Close()
			if got, err := opened.Blob(id); err != nil || string(got) != merged {
				t.Fatalf("persisted merged blob: %q %v", got, err)
			}
		})
	}
}

func TestNativeMergePreflightDefaultAndBuiltinDrivers(t *testing.T) {
	t.Parallel()
	// Factor orthogonally: cover all 4 drivers for named and default
	// attributes, plus one representative each for boolean (overrides named
	// and merge.default) and one-sided (never runs a 3-way merge).
	type driverCase struct {
		driver    string
		attribute string
	}
	cases := make([]driverCase, 0, 10)
	for _, driver := range []string{"custom", "text", "binary", "union"} {
		for _, attribute := range []string{"named", "default"} {
			cases = append(cases, driverCase{driver: driver, attribute: attribute})
		}
	}
	cases = append(cases,
		driverCase{driver: "custom", attribute: "boolean"},
		driverCase{driver: "custom", attribute: "one-sided"},
	)
	for _, tc := range cases {
		driver, attribute := tc.driver, tc.attribute
		t.Run(driver+"/"+attribute, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			attributes := "content merge=" + driver + "\n"
			if attribute == "default" {
				attributes = ""
			}
			if attribute == "boolean" {
				attributes = "content merge\n"
			}
			base := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": attributes, "content": "one\ntwo\nthree\nfour\nfive\n"})
			leftFiles := map[string]string{"content": "left\ntwo\nthree\nfour\nfive\n"}
			if attribute == "one-sided" {
				leftFiles = map[string]string{"unrelated": "left\n"}
			}
			left := commitFiles(t, repo, base, leftFiles)
			right := commitFiles(t, repo, base, map[string]string{"content": "one\ntwo\nthree\nfour\nright\n"})
			publish(t, repo, "refs/heads/main", left, ID{})
			checkoutInitial(t, repo, left)
			if err := repo.SetLocalConfig("merge."+driver+".driver", "never-execute-this"); err != nil {
				t.Fatal(err)
			}
			if err := repo.SetLocalConfig("merge.default", driver); err != nil {
				t.Fatal(err)
			}
			if attribute == "boolean" || attribute == "one-sided" {
				if _, err := repo.MergeCleanIntoIndex(right); err != nil {
					t.Fatal(err)
				}
				return
			}
			before := testutil.SnapshotTree(t, root)
			_, err := repo.MergeCleanIntoIndex(right)
			if err == nil || !strings.Contains(err.Error(), "external merge driver") {
				t.Fatalf("%v", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("driver refusal mutated state")
			}
		})
	}
}

func TestNativeMergePreflightUsesRenameDriverPath(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	content := strings.Repeat("stable line\n", 30)
	base := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": "renamed merge=custom\n", "original": content})
	left := commitFiles(t, repo, base, map[string]string{"original": "left\n" + content})
	blob, err := repo.WriteBlob([]byte(content + "right\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.EditTree(base, []TreeEdit{{Path: "original"}, {Path: "renamed", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	right, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "rename")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, repo, "refs/heads/main", left, ID{})
	checkoutInitial(t, repo, left)
	if err := repo.SetLocalConfig("merge.custom.driver", "never-execute-this"); err != nil {
		t.Fatal(err)
	}
	before := testutil.SnapshotTree(t, root)
	_, err = repo.MergeCleanIntoIndex(right)
	if err == nil || !strings.Contains(err.Error(), "external merge driver") {
		t.Fatalf("%v", err)
	}
	if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
		t.Fatal("rename rejection mutated state")
	}
}

func TestNativeMergePreflightTargetNestedAttributes(t *testing.T) {
	t.Parallel()
	for _, scenario := range []string{"new-filter", "nested-override", "merged-attributes"} {
		t.Run(scenario, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			baseFiles := map[string]string{".gitattributes": "* -filter\n", "dir/content": "base\n", "a.txt": "one\ntwo\nthree\nfour\nfive\n"}
			if scenario == "nested-override" {
				baseFiles[".gitattributes"] = "* filter=custom\n"
				baseFiles["dir/.gitattributes"] = "* -filter\n"
			}
			if scenario == "merged-attributes" {
				baseFiles["dir/.gitattributes"] = "# one\n# two\n# three\n# four\n# five\n"
			}
			base := commitFiles(t, repo, ID{}, baseFiles)
			leftFiles := map[string]string{"a.txt": "left\ntwo\nthree\nfour\nfive\n"}
			rightFiles := map[string]string{"dir/content": "right\n", "a.txt": "one\ntwo\nthree\nfour\nright\n"}
			if scenario == "new-filter" {
				rightFiles["dir/.gitattributes"] = "content filter=custom\n"
			}
			if scenario == "merged-attributes" {
				leftFiles["dir/.gitattributes"] = "# left\n# two\n# three\n# four\n# five\n"
				rightFiles["dir/.gitattributes"] = "# one\n# two\n# three\n# four\ncontent filter=custom\n"
			}
			// Keep other paths native in the nested override success case.
			if scenario == "nested-override" {
				delete(leftFiles, "a.txt")
				leftFiles["dir/other"] = "left\n"
				delete(rightFiles, "a.txt")
			}
			left, right := commitFiles(t, repo, base, leftFiles), commitFiles(t, repo, base, rightFiles)
			publish(t, repo, "refs/heads/main", left, ID{})
			checkoutInitial(t, repo, left)
			if err := repo.SetLocalConfig("filter.custom.smudge", "never-execute-this"); err != nil {
				t.Fatal(err)
			}
			before := testutil.SnapshotTree(t, root)
			_, err := repo.MergeCleanIntoIndex(right)
			if scenario == "nested-override" {
				if err != nil {
					t.Fatal(err)
				}
			} else {
				if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "dir/content") {
					t.Fatalf("%v", err)
				}
				if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
					t.Fatal("target attribute refusal mutated state")
				}
			}
		})
	}
}

func TestCleanupMergeQuarantinesTreeAndBlob(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	base := commitFiles(t, repo, ID{}, map[string]string{"file": "one\ntwo\nthree\nfour\nfive\n"})
	ours := commitFiles(t, repo, base, map[string]string{"file": "left\ntwo\nthree\nfour\nfive\n"})
	theirs := commitFiles(t, repo, base, map[string]string{"file": "one\ntwo\nthree\nfour\nright\n"})
	publish(t, repo, "refs/heads/main", ours, ID{})
	publish(t, repo, "refs/heads/source", theirs, ID{})
	checkoutInitial(t, repo, ours)
	before := testutil.SnapshotTree(t, root)
	if same, err := repo.MergeWouldKeepTree(theirs, ours, "refs/heads/main"); same || err != nil {
		t.Fatalf("expected a clean but different result, got %v, %v", same, err)
	}
	if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
		t.Fatal("simulation changed ODB/index/worktree/refs/operation state")
	}
	id := mergePreflightBlobID("left\ntwo\nthree\nfour\nright\n")
	if _, err := repo.Blob(id); !HasCode(err, NotFound) {
		t.Fatalf("merged blob accessible in live ODB: %v", err)
	}
}

func TestCleanupMergeConfigAllowlist(t *testing.T) {
	t.Parallel()
	newSquashed := func(t *testing.T) (*Repository, ID, ID) {
		t.Helper()
		repo, _ := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{"file": "base\n"})
		ours := commitFiles(t, repo, base, map[string]string{"file": "updated\n"})
		theirs := commitFiles(t, repo, base, map[string]string{"file": "updated\n"})
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)
		return repo, theirs, ours
	}

	t.Run("benign-keys-allowed", func(t *testing.T) {
		t.Parallel()
		repo, theirs, ours := newSquashed(t)
		for key, value := range map[string]string{
			"merge.autoStash":         "true",
			"merge.branchdesc":        "true",
			"merge.conflictStyle":     "zdiff3",
			"merge.defaultToUpstream": "true",
			"merge.ff":                "only",
			"merge.guitool":           "meld",
			"merge.log":               "true",
			"merge.stat":              "false",
			"merge.summary":           "true",
			"merge.suppressDest":      "main",
			"merge.tool":              "vimdiff",
			"merge.verbosity":         "1",
			"merge.verifySignatures":  "true",
		} {
			if err := repo.SetLocalConfig(key, value); err != nil {
				t.Fatal(err)
			}
		}
		if same, err := repo.MergeWouldKeepTree(theirs, ours, "refs/heads/main"); !same || err != nil {
			t.Fatalf("expected benign merge.* config to succeed, got same=%v err=%v", same, err)
		}
	})

	for _, tc := range []struct {
		key, value, want string
	}{
		{"merge.gitsign", "true", "merge.gitsign"},
		{"merge.default", "custom", "merge.default"},
		{"merge.custom.driver", "true", "merge.custom.driver"},
		{"merge.renames", "false", "merge.renames"},
		{"merge.renormalize", "true", "merge.renormalize"},
		{"merge.directoryRenames", "false", "merge.directoryrenames"},
		{"branch.main.mergeoptions", "--no-ff", "branch.main.mergeoptions"},
	} {
		t.Run("reject-"+tc.key, func(t *testing.T) {
			t.Parallel()
			repo, theirs, ours := newSquashed(t)
			if err := repo.SetLocalConfig(tc.key, tc.value); err != nil {
				t.Fatal(err)
			}
			same, err := repo.MergeWouldKeepTree(theirs, ours, "refs/heads/main")
			if same || err == nil || !strings.Contains(err.Error(), "unsupported cleanup merge policy: "+tc.want) {
				t.Fatalf("got same=%v err=%v, want unsupported cleanup merge policy: %s", same, err, tc.want)
			}
		})
	}
}

func commitDistinctPair(t *testing.T, repo *Repository, base ID, changes map[string]string) (ours, theirs ID) {
	t.Helper()
	var edits []TreeEdit
	for path, content := range changes {
		id, err := repo.WriteBlob([]byte(content))
		if err != nil {
			t.Fatal(err)
		}
		edits = append(edits, TreeEdit{Path: path, ID: id, Mode: 0100644})
	}
	tree, err := repo.EditTree(base, edits)
	if err != nil {
		t.Fatal(err)
	}
	ours, err = repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "squash ours")
	if err != nil {
		t.Fatal(err)
	}
	theirs, err = repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "squash theirs")
	if err != nil {
		t.Fatal(err)
	}
	return ours, theirs
}

func TestCleanupMergePrunesUnchangedSubtreesAndDetectsChangedAttrs(t *testing.T) {
	t.Parallel()

	t.Run("prunes-unchanged-subtrees", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		baseFiles := map[string]string{
			".gitattributes":         "unchanged/** merge=custom\nchanged/sibling.txt merge=custom\n",
			"changed/target.txt":     "base\n",
			"changed/sibling.txt":    "untouched sibling\n",
			"foo-bar":                "dash sorts before slash\n",
			"foo.txt":                "dot sorts before slash\n",
			"foo/nested.txt":         "dir sorts as foo/\n",
			"foo0":                   "zero sorts after slash\n",
			"unchanged/a/one.txt":    "1\n",
			"unchanged/a/two.txt":    "2\n",
			"unchanged/b/deep/x.txt": "x\n",
			"unchanged/b/deep/y.txt": "y\n",
			"unchanged/c/z.txt":      "z\n",
		}
		for i := range 20 {
			baseFiles[fmt.Sprintf("unchanged/many/file-%02d.txt", i)] = "static\n"
		}
		base := commitFiles(t, repo, ID{}, baseFiles)
		ours, theirs := commitDistinctPair(t, repo, base, map[string]string{"changed/target.txt": "updated\n"})
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)

		same, checks, err := repo.mergeWouldKeepTree(theirs, ours, "refs/heads/main", true)
		if !same || err != nil {
			t.Fatalf("mergeWouldKeepTree = (%v, %v), want (true, nil)", same, err)
		}
		// Only changed/target.txt differs from base: checked once per pass (flags=0 and INDEX_ONLY).
		if checks != 2 {
			t.Fatalf("attr checks = %d, want 2 (unchanged subtrees/files must be pruned)", checks)
		}
	})

	t.Run("zero-diff-skips-attr-checks", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "file.txt merge=custom\n",
			"file.txt":       "same\n",
		})
		baseEntry, err := repo.Entry(base, "file.txt")
		if err != nil {
			t.Fatal(err)
		}
		tree, err := repo.EditTree(base, []TreeEdit{{Path: "file.txt", ID: baseEntry.ID, Mode: baseEntry.Mode}})
		if err != nil {
			t.Fatal(err)
		}
		ours, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "empty ours")
		if err != nil {
			t.Fatal(err)
		}
		theirs, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "empty theirs")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)

		same, checks, err := repo.mergeWouldKeepTree(theirs, ours, "refs/heads/main", true)
		if !same || err != nil || checks != 0 {
			t.Fatalf("mergeWouldKeepTree = (%v, %d, %v), want (true, 0, nil)", same, checks, err)
		}
	})

	t.Run("rejects-workdir-attr-on-changed-file", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{"dir/file.txt": "base\n"})
		ours, theirs := commitDistinctPair(t, repo, base, map[string]string{"dir/file.txt": "updated\n"})
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)
		// Uncommitted workdir .gitattributes must still reject changed files.
		testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("dir/file.txt merge=union\n"))

		same, err := repo.MergeWouldKeepTree(theirs, ours, "refs/heads/main")
		if same || err == nil || !strings.Contains(err.Error(), "unsupported cleanup merge attribute at 'dir/file.txt'") {
			t.Fatalf("got (%v, %v), want unsupported cleanup merge attribute at 'dir/file.txt'", same, err)
		}
	})

	t.Run("rejects-committed-index-attr-when-unchecked-out", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{"feature.txt": "base\n"})
		ours := commitFiles(t, repo, base, map[string]string{
			".gitattributes": "feature.txt merge=ours\n",
			"feature.txt":    "updated\n",
		})
		theirs := commitFiles(t, repo, base, map[string]string{"feature.txt": "updated\n"})
		publish(t, repo, "refs/heads/main", base, ID{})
		publish(t, repo, "refs/heads/topic", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		// Check out base (no .gitattributes in workdir) while evaluating topic.
		checkoutInitial(t, repo, base)

		same, err := repo.BranchMergeWouldKeepTree(theirs, ours, "refs/heads/topic")
		if same || err == nil || !strings.Contains(err.Error(), "unsupported cleanup merge attribute at 'feature.txt'") {
			t.Fatalf("got (%v, %v), want unsupported cleanup merge attribute at 'feature.txt'", same, err)
		}
	})

	t.Run("rejects-mode-only-change-with-attr", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "script.sh merge=custom\n",
			"script.sh":      "#!/bin/sh\necho hi\n",
		})
		entry, err := repo.Entry(base, "script.sh")
		if err != nil {
			t.Fatal(err)
		}
		execTree, err := repo.EditTree(base, []TreeEdit{{Path: "script.sh", ID: entry.ID, Mode: 0100755}})
		if err != nil {
			t.Fatal(err)
		}
		ours, err := repo.WriteCommit(execTree, []ID{base}, testSignature, testSignature, "chmod ours")
		if err != nil {
			t.Fatal(err)
		}
		theirs, err := repo.WriteCommit(execTree, []ID{base}, testSignature, testSignature, "chmod theirs")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)

		same, err := repo.MergeWouldKeepTree(theirs, ours, "refs/heads/main")
		if same || err == nil || !strings.Contains(err.Error(), "unsupported cleanup merge attribute at 'script.sh'") {
			t.Fatalf("got (%v, %v), want unsupported cleanup merge attribute at 'script.sh'", same, err)
		}
	})

	t.Run("rejects-added-deep-path-with-attr", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		longPath := strings.Repeat("segment1234567890/", 18) + "added.txt"
		base := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "*.txt merge=custom\n",
			"keep.md":        "base\n",
		})
		ours, theirs := commitDistinctPair(t, repo, base, map[string]string{longPath: "new\n"})
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)

		same, err := repo.MergeWouldKeepTree(theirs, ours, "refs/heads/main")
		if same || err == nil || !strings.Contains(err.Error(), "unsupported cleanup merge attribute at '"+longPath+"'") {
			t.Fatalf("got (%v, %v), want unsupported cleanup merge attribute at %q", same, err, longPath)
		}
	})
}

func TestBranchMergeWouldKeepTreeIsolation(t *testing.T) {
	t.Parallel()
	const destRef = "refs/heads/release/topic"

	newUncheckedOutSquashed := func(t *testing.T) (*Repository, string, ID, ID, ID) {
		t.Helper()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{"file.txt": "base\n"})
		blob, err := repo.WriteBlob([]byte("updated\n"))
		if err != nil {
			t.Fatal(err)
		}
		tree, err := repo.EditTree(base, []TreeEdit{{Path: "file.txt", ID: blob, Mode: 0100644}})
		if err != nil {
			t.Fatal(err)
		}
		ours, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "squash destination")
		if err != nil {
			t.Fatal(err)
		}
		theirs, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "task commit")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/main", base, ID{})
		publish(t, repo, destRef, ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, base)
		return repo, root, base, ours, theirs
	}

	t.Run("enforces-onbranch-include-merge-policy", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name   string
			policy func(t *testing.T, common string) string
			want   string
		}{
			{
				name: "merge-renames",
				policy: func(*testing.T, string) string {
					return "[merge]\n\trenames = false\n"
				},
				want: "unsupported cleanup merge policy: merge.renames",
			},
			{
				name: "branch-mergeoptions",
				policy: func(*testing.T, string) string {
					return "[branch \"release/topic\"]\n\tmergeOptions = --no-ff\n"
				},
				want: "unsupported cleanup merge policy: branch.release/topic.mergeoptions",
			},
			{
				name: "core-attributesfile",
				policy: func(t *testing.T, common string) string {
					attrs := filepath.Join(common, "topic-attrs")
					testutil.WriteFile(t, attrs, []byte("file.txt merge=union\n"))
					return fmt.Sprintf("[core]\n\tattributesFile = %s\n", filepath.ToSlash(attrs))
				},
				want: "unsupported cleanup merge attribute at 'file.txt'",
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				repo, root, _, ours, theirs := newUncheckedOutSquashed(t)
				paths, err := repo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				testutil.WriteFile(t, filepath.Join(paths.CommonDir, "topic-policy"), []byte(tc.policy(t, paths.CommonDir)))
				if err := repo.SetLocalConfig("includeIf.onbranch:release/.path", "topic-policy"); err != nil {
					t.Fatal(err)
				}
				before := testutil.SnapshotTree(t, root)
				same, err := repo.BranchMergeWouldKeepTree(theirs, ours, destRef)
				if same || err == nil || !strings.Contains(err.Error(), tc.want) {
					t.Fatalf("BranchMergeWouldKeepTree = (%v, %v), want %q", same, err, tc.want)
				}
				if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
					t.Fatal("branch merge simulation mutated repository state")
				}
			})
		}
	})

	t.Run("ignores-caller-onbranch-include-policy", func(t *testing.T) {
		t.Parallel()
		repo, root, _, ours, theirs := newUncheckedOutSquashed(t)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		attrs := filepath.Join(paths.CommonDir, "main-attrs")
		testutil.WriteFile(t, attrs, []byte("file.txt merge=union\n"))
		testutil.WriteFile(t, filepath.Join(paths.CommonDir, "main-policy"), []byte(fmt.Sprintf("[merge]\n\trenames = false\n[core]\n\tattributesFile = %s\n", filepath.ToSlash(attrs))))
		if err := repo.SetLocalConfig("includeIf.onbranch:main.path", "main-policy"); err != nil {
			t.Fatal(err)
		}
		before := testutil.SnapshotTree(t, root)
		same, checks, err := repo.mergeWouldKeepTree(theirs, ours, destRef, false)
		if !same || err != nil || checks != 1 {
			t.Fatalf("mergeWouldKeepTree(false) = (%v, %d, %v), want (true, 1, nil)", same, checks, err)
		}
		if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
			t.Fatal("branch merge simulation mutated repository state")
		}
	})

	t.Run("ignores-caller-worktree-config", func(t *testing.T) {
		t.Parallel()
		for _, linked := range []bool{false, true} {
			name := "main-checkout"
			if linked {
				name = "linked-worktree"
			}
			t.Run(name, func(t *testing.T) {
				t.Parallel()
				repo, root, base, ours, theirs := newUncheckedOutSquashed(t)
				paths, err := repo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				if err := repo.SetLocalConfig("extensions.worktreeConfig", "true"); err != nil {
					t.Fatal(err)
				}
				caller := repo
				callerGitDir := paths.GitDir
				roots := []string{root}
				if linked {
					wtPath := filepath.Join(t.TempDir(), "caller-wt")
					publish(t, repo, "refs/heads/caller", base, ID{})
					if err := repo.AddWorktree("caller-wt", wtPath, "refs/heads/caller"); err != nil {
						t.Fatal(err)
					}
					opened, err := Open(wtPath)
					if err != nil {
						t.Fatal(err)
					}
					defer opened.Close()
					wtPaths, err := opened.Paths()
					if err != nil {
						t.Fatal(err)
					}
					caller = opened
					callerGitDir = wtPaths.GitDir
					roots = append(roots, wtPath)
				}
				attrs := filepath.Join(paths.CommonDir, "wt-attrs")
				testutil.WriteFile(t, attrs, []byte("file.txt merge=union\n"))
				testutil.WriteFile(t, filepath.Join(callerGitDir, "config.worktree"), []byte(fmt.Sprintf(
					"[merge]\n\trenames = false\n[branch \"release/topic\"]\n\tmergeOptions = --no-ff\n[core]\n\tattributesFile = %s\n",
					filepath.ToSlash(attrs),
				)))
				before := testutil.SnapshotTree(t, roots...)
				same, checks, err := caller.mergeWouldKeepTree(theirs, ours, destRef, false)
				if !same || err != nil || checks != 1 {
					t.Fatalf("mergeWouldKeepTree(false) = (%v, %d, %v), want (true, 1, nil)", same, checks, err)
				}
				if after := testutil.SnapshotTree(t, roots...); !reflect.DeepEqual(before, after) {
					t.Fatal("branch merge simulation mutated repository state")
				}
			})
		}
	})

	t.Run("ignores-caller-workdir-and-index-gitattributes", func(t *testing.T) {
		t.Parallel()
		for _, linked := range []bool{false, true} {
			name := "main-checkout"
			if linked {
				name = "linked-worktree"
			}
			t.Run(name, func(t *testing.T) {
				t.Parallel()
				repo, root, base, ours, theirs := newUncheckedOutSquashed(t)
				// Commit a custom merge attribute on the caller's checked-out branch
				// (affecting both the on-disk index and working directory) AND
				// overwrite the working directory with an uncommitted .gitattributes.
				callerTip := commitFiles(t, repo, base, map[string]string{
					".gitattributes": "file.txt merge=custom\n",
				})
				publish(t, repo, "refs/heads/main", callerTip, base)
				if err := repo.Checkout(base, callerTip); err != nil {
					t.Fatal(err)
				}
				testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("* merge=union\n"))

				caller := repo
				roots := []string{root}
				if linked {
					wtPath := filepath.Join(t.TempDir(), "caller-wt")
					publish(t, repo, "refs/heads/caller", callerTip, ID{})
					if err := repo.AddWorktree("caller-wt", wtPath, "refs/heads/caller"); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, filepath.Join(wtPath, ".gitattributes"), []byte("* merge=union\n"))
					opened, err := Open(wtPath)
					if err != nil {
						t.Fatal(err)
					}
					defer opened.Close()
					caller = opened
					roots = append(roots, wtPath)
				}
				before := testutil.SnapshotTree(t, roots...)
				same, checks, err := caller.mergeWouldKeepTree(theirs, ours, destRef, false)
				if !same || err != nil || checks != 1 {
					t.Fatalf("mergeWouldKeepTree(false) = (%v, %d, %v), want (true, 1, nil)", same, checks, err)
				}
				if after := testutil.SnapshotTree(t, roots...); !reflect.DeepEqual(before, after) {
					t.Fatal("branch merge simulation mutated repository state")
				}
			})
		}
	})

	t.Run("ignores-caller-binary-gitattributes-during-merge-simulation", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			"file.txt": "one\ntwo\nthree\nfour\nfive\n",
		})
		// Simulate cherry-picking theirs onto a destination that also edited line 1.
		ours := commitFiles(t, repo, base, map[string]string{
			"file.txt": "left\ntwo\nthree\nfour\nright\n",
		})
		theirs := commitFiles(t, repo, base, map[string]string{
			"file.txt": "one\ntwo\nthree\nfour\nright\n",
		})
		callerTip := commitFiles(t, repo, base, map[string]string{
			".gitattributes": "file.txt binary\n",
		})
		publish(t, repo, "refs/heads/main", callerTip, ID{})
		publish(t, repo, destRef, ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, callerTip)
		testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("file.txt binary\n"))

		same, err := repo.BranchMergeWouldKeepTree(theirs, ours, destRef)
		if !same || err != nil {
			t.Fatalf("BranchMergeWouldKeepTree = (%v, %v), want (true, nil)", same, err)
		}
	})

	t.Run("enforces-info-attributes", func(t *testing.T) {
		t.Parallel()
		repo, _, _, ours, theirs := newUncheckedOutSquashed(t)
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(filepath.Join(paths.CommonDir, "info"), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(paths.CommonDir, "info", "attributes"), []byte("file.txt merge=union\n"))
		same, err := repo.BranchMergeWouldKeepTree(theirs, ours, destRef)
		if same || err == nil || !strings.Contains(err.Error(), "unsupported cleanup merge attribute at 'file.txt'") {
			t.Fatalf("BranchMergeWouldKeepTree = (%v, %v), want unsupported cleanup merge attribute", same, err)
		}
	})

	t.Run("rejects-invalid-branch-ref", func(t *testing.T) {
		t.Parallel()
		repo, _, _, ours, theirs := newUncheckedOutSquashed(t)
		for _, bad := range []string{"", "main", "refs/heads/", "refs/tags/v1"} {
			if same, err := repo.BranchMergeWouldKeepTree(theirs, ours, bad); same || err == nil {
				t.Fatalf("BranchMergeWouldKeepTree(%q) = (%v, %v), want error", bad, same, err)
			}
		}
	})
}

func writeNestedTree(t *testing.T, repo *Repository, depth int, content string) ID {
	t.Helper()
	blob, err := repo.WriteBlob([]byte(content))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.WriteTree([]TreeEntry{{Name: "file.txt", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	for range depth {
		tree, err = repo.WriteTree([]TreeEntry{{Name: "d", ID: tree, Mode: 0040000}})
		if err != nil {
			t.Fatal(err)
		}
	}
	return tree
}

func writePackedNestedTree(t *testing.T, objects string, depth int, content string) ID {
	t.Helper()
	rawObjects := make([]rawPackObject, 0, depth+2)
	blob := newPackObject(t, packObjectBlob, []byte(content))
	rawObjects = append(rawObjects, blob)

	leaf := make([]byte, 0, len("100644 file.txt\x00")+len(blob.id))
	leaf = append(leaf, "100644 file.txt\x00"...)
	leaf = append(leaf, blob.id[:]...)
	tree := newPackObject(t, packObjectTree, leaf)
	rawObjects = append(rawObjects, tree)

	for range depth {
		entry := make([]byte, 0, len("40000 d\x00")+len(tree.id))
		entry = append(entry, "40000 d\x00"...)
		entry = append(entry, tree.id[:]...)
		tree = newPackObject(t, packObjectTree, entry)
		rawObjects = append(rawObjects, tree)
	}
	writePackfile(t, objects, rawObjects)
	return tree.id
}

func TestCleanupMergeAttrTreeDepthCap(t *testing.T) {
	t.Parallel()

	t.Run("exact-boundary", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{"d0/d1/d2/file.txt": "base\n"})
		ours, theirs := commitDistinctPair(t, repo, base, map[string]string{"d0/d1/d2/file.txt": "updated\n"})
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)

		for _, checkedOut := range []bool{true, false} {
			same, checks, err := repo.mergeWouldKeepTreeWithMaxDepth(theirs, ours, "refs/heads/main", checkedOut, 3)
			wantChecks := uint64(1)
			if checkedOut {
				wantChecks = 2
			}
			if !same || err != nil || checks != wantChecks {
				t.Fatalf("checkedOut=%v maxDepth=3: got (%v, %d, %v), want (true, %d, nil)", checkedOut, same, checks, err, wantChecks)
			}

			same, _, err = repo.mergeWouldKeepTreeWithMaxDepth(theirs, ours, "refs/heads/main", checkedOut, 2)
			if same || err == nil || !strings.Contains(err.Error(), "exceeds maximum depth (2)") {
				t.Fatalf("checkedOut=%v maxDepth=2: got (%v, %v), want exceeds maximum depth (2)", checkedOut, same, err)
			}
		}
	})

	t.Run("unchanged-deep-subtree-pruned", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			"changed.txt":             "base\n",
			"deep/d1/d2/d3/d4/st.txt": "static\n",
		})
		ours, theirs := commitDistinctPair(t, repo, base, map[string]string{"changed.txt": "updated\n"})
		publish(t, repo, "refs/heads/main", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})
		checkoutInitial(t, repo, ours)

		same, checks, err := repo.mergeWouldKeepTreeWithMaxDepth(theirs, ours, "refs/heads/main", true, 2)
		if !same || err != nil || checks != 2 {
			t.Fatalf("got (%v, %d, %v), want (true, 2, nil)", same, checks, err)
		}
	})

	t.Run("grows-heap-stack-and-detects-deep-attr", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		const depth = 32
		baseTree := writeNestedTree(t, repo, depth, "base\n")
		updatedTree := writeNestedTree(t, repo, depth, "updated\n")
		base, err := repo.WriteCommit(baseTree, nil, testSignature, testSignature, "base\n")
		if err != nil {
			t.Fatal(err)
		}
		ours, err := repo.WriteCommit(updatedTree, []ID{base}, testSignature, testSignature, "ours\n")
		if err != nil {
			t.Fatal(err)
		}
		theirs, err := repo.WriteCommit(updatedTree, []ID{base}, testSignature, testSignature, "theirs\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/main", base, ID{})
		publish(t, repo, "refs/heads/topic", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})

		same, checks, err := repo.mergeWouldKeepTreeWithMaxDepth(theirs, ours, "refs/heads/topic", false, depth)
		if !same || err != nil || checks != 1 {
			t.Fatalf("depth=%d: got (%v, %d, %v), want (true, 1, nil)", depth, same, checks, err)
		}

		// Adding a root .gitattributes matching the deep file must fail cleanly while unwinding the stack.
		attrBlob, err := repo.WriteBlob([]byte("file.txt merge=union\n"))
		if err != nil {
			t.Fatal(err)
		}
		oursWithAttrTree, err := repo.WriteTree([]TreeEntry{
			{Name: ".gitattributes", ID: attrBlob, Mode: 0100644},
			{Name: "d", ID: func() ID {
				entries, err := repo.Tree(ours)
				if err != nil {
					t.Fatal(err)
				}
				return entries[0].ID
			}(), Mode: 0040000},
		})
		if err != nil {
			t.Fatal(err)
		}
		oursWithAttr, err := repo.WriteCommit(oursWithAttrTree, []ID{base}, testSignature, testSignature, "ours attr\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/topic-attr", oursWithAttr, ID{})

		wantAttrErr := fmt.Sprintf("unsupported cleanup merge attribute at '%sfile.txt'", strings.Repeat("d/", depth))
		same, _, err = repo.mergeWouldKeepTreeWithMaxDepth(theirs, oursWithAttr, "refs/heads/topic-attr", false, depth)
		if same || err == nil || !strings.Contains(err.Error(), wantAttrErr) {
			t.Fatalf("deep attr: got (%v, %v), want %q", same, err, wantAttrErr)
		}
	})

	t.Run("default-depth-cap-fails-closed", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		depth := maxCleanupMergeAttrTreeDepth + 1
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		repo.Close()
		updatedTree := writePackedNestedTree(t, filepath.Join(paths.CommonDir, "objects"), depth, "updated\n")
		repo, err = Open(root)
		if err != nil {
			t.Fatal(err)
		}
		defer repo.Close()
		base := commit(t, repo, "base")
		ours, err := repo.WriteCommit(updatedTree, []ID{base}, testSignature, testSignature, "ours\n")
		if err != nil {
			t.Fatal(err)
		}
		theirs, err := repo.WriteCommit(updatedTree, []ID{base}, testSignature, testSignature, "theirs\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/main", base, ID{})
		publish(t, repo, "refs/heads/topic", ours, ID{})
		publish(t, repo, "refs/heads/source", theirs, ID{})

		same, err := repo.BranchMergeWouldKeepTree(theirs, ours, "refs/heads/topic")
		if same || err == nil || !strings.Contains(err.Error(), fmt.Sprintf("exceeds maximum depth (%d)", maxCleanupMergeAttrTreeDepth)) {
			t.Fatalf("depth=%d: got (%v, %v), want exceeds maximum depth (%d)", depth, same, err, maxCleanupMergeAttrTreeDepth)
		}
	})
}

package git

import (
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestProspectiveContentsUseProposedAttributesWithoutMutation(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"encoding", "clean", "process", "safecrlf"} {
		for _, unborn := range []bool{false, true} {
			t.Run(mode+map[bool]string{false: "/existing", true: "/unborn"}[unborn], func(t *testing.T) {
				t.Parallel()
				repo, root := fixture(t, false)
				if !unborn {
					tip := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": "*.txt -text\n", "old.txt": "old\n"})
					publish(t, repo, "refs/heads/tasks", tip, ID{})
				}
				attrs, invalid, want := "*.txt working-tree-encoding=UTF-16LE\n", []byte("x"), "working-tree-encoding"
				switch mode {
				case "clean", "process":
					attrs, want = "*.txt filter=proposed\n", "external filter"
					if err := repo.SetLocalConfig("filter.proposed."+mode, "must-not-run"); err != nil {
						t.Fatal(err)
					}
				case "safecrlf":
					attrs, invalid, want = "*.txt text eol=lf\n", []byte("line\r\n"), "CRLF"
					if err := repo.SetLocalConfig("core.safecrlf", "true"); err != nil {
						t.Fatal(err)
					}
				}
				contents := map[string][]byte{".gitattributes": []byte(attrs), "a.md": []byte("valid\n"), "z.txt": invalid}
				// Preexisting identical objects must not be freshened even on
				// rejection after the attribute blob has been staged privately.
				for _, data := range contents {
					if _, err := repo.WriteBlob(data); err != nil {
						t.Fatal(err)
					}
				}
				before := testutil.SnapshotTree(t, root)
				err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", contents)
				if err == nil || !strings.Contains(strings.ToLower(err.Error()), strings.ToLower(want)) {
					t.Fatalf("expected %s: %v", want, err)
				}
				if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
					t.Fatal("rejection changed source contents, modes, directories or mtimes")
				}
			})
		}
	}
}

func TestProspectiveContentsNestedPaths(t *testing.T) {
	t.Parallel()
	for _, unborn := range []bool{false, true} {
		suffix := map[bool]string{false: "existing", true: "unborn"}[unborn]
		t.Run("accept/"+suffix, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			if !unborn {
				tip := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": "*.txt -text\n", "old.txt": "old\n"})
				publish(t, repo, "refs/heads/tasks", tip, ID{})
			}
			contents := map[string][]byte{
				"storage/EXAMPLE-1/result.json": []byte("{}\n"),
				"storage/EXAMPLE-1/raw.bin":     {0, 0xff, 1},
				"nested/.gitattributes":         []byte("encoded.txt working-tree-encoding=UTF-16LE\n"),
				"nested/encoded.txt":            {'A', 0, '\n', 0},
			}
			for _, data := range contents {
				if _, err := repo.WriteBlob(data); err != nil {
					t.Fatal(err)
				}
			}
			before := testutil.SnapshotTree(t, root)
			if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", contents); err != nil {
				t.Fatalf("nested prospective contents failed: %v", err)
			}
			if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
				t.Fatal("nested admission mutated source")
			}
		})

		for _, mode := range []string{"encoding", "clean", "process", "safecrlf"} {
			t.Run("nested-gitattributes-"+mode+"/"+suffix, func(t *testing.T) {
				t.Parallel()
				repo, root := fixture(t, false)
				if !unborn {
					tip := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": "*.txt -text\n", "old.txt": "old\n"})
					publish(t, repo, "refs/heads/tasks", tip, ID{})
				}
				attrs, invalid, want := "*.txt working-tree-encoding=UTF-16LE\n", []byte("x"), "working-tree-encoding"
				switch mode {
				case "clean", "process":
					attrs, want = "*.txt filter=proposed\n", "external filter"
					if err := repo.SetLocalConfig("filter.proposed."+mode, "must-not-run"); err != nil {
						t.Fatal(err)
					}
				case "safecrlf":
					attrs, invalid, want = "*.txt text eol=lf\n", []byte("line\r\n"), "CRLF"
					if err := repo.SetLocalConfig("core.safecrlf", "true"); err != nil {
						t.Fatal(err)
					}
				}
				contents := map[string][]byte{
					"storage/EXAMPLE-1/.gitattributes": []byte(attrs),
					"storage/EXAMPLE-1/z.txt":          invalid,
				}
				for _, data := range contents {
					if _, err := repo.WriteBlob(data); err != nil {
						t.Fatal(err)
					}
				}
				before := testutil.SnapshotTree(t, root)
				err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", contents)
				if err == nil || !strings.Contains(strings.ToLower(err.Error()), strings.ToLower(want)) {
					t.Fatalf("expected %s: %v", want, err)
				}
				if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
					t.Fatal("rejection changed source contents, modes, directories or mtimes")
				}
			})
		}
	}
}

func TestProspectiveContentsRejectUnsafePaths(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{"old.txt": "old\n"})
	publish(t, repo, "refs/heads/tasks", tip, ID{})
	before := testutil.SnapshotTree(t, root)
	for _, bad := range []string{
		"",
		"/abs.txt",
		"../escape.txt",
		"a/../b.txt",
		"a/./b.txt",
		"a//b.txt",
		"a/",
		".git",
		"a/.git/config",
		"a/.GIT/hook",
		"a/b\x00c",
	} {
		err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", map[string][]byte{bad: []byte("x")})
		if err == nil {
			t.Fatalf("accepted unsafe path %q", bad)
		}
	}
	if after := testutil.SnapshotTree(t, root); !reflect.DeepEqual(before, after) {
		t.Fatal("unsafe path rejection mutated source")
	}
}

func TestProspectiveContentsDoNotSmudgeOldTreeUnderFutureAttributes(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": "*.txt -text\n", "old.txt": "old\n"})
	publish(t, repo, "refs/heads/tasks", tip, ID{})
	if err := repo.SetLocalConfig("filter.future.smudge", "must-not-run"); err != nil {
		t.Fatal(err)
	}
	before := testutil.SnapshotTree(t, root)
	contents := map[string][]byte{".gitattributes": []byte("old.txt filter=future\nnew.txt working-tree-encoding=UTF-16LE\n"), "new.txt": {'A', 0, '\n', 0}}
	if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", contents); err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
		t.Fatal("successful admission mutated source")
	}
}

func TestProspectiveContentsStillPreflightOriginalAttributes(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": "old.txt filter=original\n", "old.txt": "old\n"})
	publish(t, repo, "refs/heads/tasks", tip, ID{})
	if err := repo.SetLocalConfig("filter.original.smudge", "must-not-run"); err != nil {
		t.Fatal(err)
	}
	before := testutil.SnapshotTree(t, root)
	err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/tasks", map[string][]byte{".gitattributes": []byte("* -filter\n"), "new.txt": []byte("new\n")})
	if err == nil || !strings.Contains(err.Error(), "external filter") {
		t.Fatalf("bypassed original checkout: %v", err)
	}
	if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
		t.Fatal("rejection mutated source")
	}
}

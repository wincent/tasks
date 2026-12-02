package store

import (
	"bytes"
	"compress/zlib"
	"crypto/sha1"
	"fmt"
	"os"
	"path/filepath"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func TestNumberingReadsFetchedMergedAwayHistoryWithoutAdvancingLocal(t *testing.T) {
	t.Parallel()
	for _, checkout := range []bool{false, true} {
		t.Run(map[bool]string{false: "without-checkout", true: "with-checkout"}[checkout], func(t *testing.T) {
			t.Parallel()
			remote, remoteStore, _ := fixture(t)
			original, err := remoteStore.Repository.Head()
			if err != nil {
				t.Fatal(err)
			}
			blob, err := remote.WriteBlob([]byte("historical"))
			if err != nil {
				t.Fatal(err)
			}
			tree, err := remote.EditTree(original.ID, []git.TreeEdit{{Path: "EXAMPLE-71 Side.md", ID: blob, Mode: 0100644}, {Path: "nested/EXAMPLE-99 Ignore.md", ID: blob, Mode: 0100644}})
			if err != nil {
				t.Fatal(err)
			}
			side, err := remote.WriteCommit(tree, []git.ID{original.ID}, signature, signature, "side\n")
			if err != nil {
				t.Fatal(err)
			}
			empty, err := remote.WriteTree(nil)
			if err != nil {
				t.Fatal(err)
			}
			merged, err := remote.WriteCommit(empty, []git.ID{original.ID, side}, signature, signature, "merge away task\n")
			if err != nil {
				t.Fatal(err)
			}
			gittest.PublishRef(t, remote, Branch, merged, original.ID)
			local := emptyRepository(t)
			remotePaths, _ := remote.Paths()
			if err := local.SetLocalConfig("remote.origin.url", remotePaths.WorkDir); err != nil {
				t.Fatal(err)
			}
			copyFixtureTasks(t, remote, local)
			var localTip git.ID
			if checkout {
				gittest.PublishRef(t, local, Branch, merged, git.ID{})
				withSession(t, local, func(s *Session) {
					store, err := s.Ensure()
					if err != nil {
						t.Fatal(err)
					}
					defer store.Close()
					head, _ := store.Repository.Head()
					localTip = head.ID
				})
			}
			// Fetch later deletion-only history; ledger must visit all parents, not
			// just paths still visible in either local or remote tip trees.
			tree, err = remote.EditTree(merged, []git.TreeEdit{{Path: "EXAMPLE-82 Later.md", ID: blob, Mode: 0100644}})
			if err != nil {
				t.Fatal(err)
			}
			later, err := remote.WriteCommit(tree, []git.ID{merged}, signature, signature, "later\n")
			if err != nil {
				t.Fatal(err)
			}
			deleted, err := remote.WriteCommit(empty, []git.ID{later}, signature, signature, "delete\n")
			if err != nil {
				t.Fatal(err)
			}
			gittest.PublishRef(t, remote, Branch, deleted, merged)
			copyFixtureTasks(t, remote, local)
			withSession(t, local, func(s *Session) {
				n, err := s.NextTaskNumber("EXAMPLE")
				if err != nil || n != 83 {
					t.Fatalf("%d %v", n, err)
				}
			})
			ref, err := local.Reference(Branch)
			if checkout {
				if err != nil || ref.ID != localTip {
					t.Fatalf("local branch advanced: %+v %v", ref, err)
				}
			} else if !git.HasCode(err, git.NotFound) {
				t.Fatalf("created local branch: %v", err)
			}
		})
	}
}

func TestEnsureObstructionAndFreshRevalidation(t *testing.T) {
	t.Parallel()
	for _, kind := range []string{"file", "directory", "symlink", "foreign", "elsewhere"} {
		t.Run(kind, func(t *testing.T) {
			t.Parallel()
			repo := emptyRepository(t)
			location := testLocation(t, repo)
			switch kind {
			case "file":
				testutil.WriteFile(t, location, []byte("precious"))
			case "directory":
				if err := os.Mkdir(location, 0700); err != nil {
					t.Fatal(err)
				}
				testutil.WriteFile(t, filepath.Join(location, "precious"), []byte("precious"))
			case "symlink":
				target := t.TempDir()
				testutil.WriteFile(t, filepath.Join(target, "precious"), []byte("precious"))
				if err := os.Symlink(target, location); err != nil {
					t.Fatal(err)
				}
			case "foreign":
				foreign, err := git.Init(location, "", false)
				if err != nil {
					t.Fatal(err)
				}
				foreign.Close()
				testutil.WriteFile(t, filepath.Join(location, "precious"), []byte("precious"))
			case "elsewhere":
				tree, err := repo.WriteTree(nil)
				if err != nil {
					t.Fatal(err)
				}
				id, err := repo.WriteCommit(tree, nil, signature, signature, "orphan\n")
				if err != nil {
					t.Fatal(err)
				}
				gittest.PublishRef(t, repo, Branch, id, git.ID{})
				if err := repo.AddWorktree("other-tasks", filepath.Join(t.TempDir(), "elsewhere"), Branch); err != nil {
					t.Fatal(err)
				}
			}
			withSession(t, repo, func(s *Session) {
				opened, err := s.Ensure()
				if opened != nil {
					opened.Close()
				}
				if err == nil {
					t.Fatal("accepted obstruction")
				}
			})
			if kind == "file" {
				if string(testutil.ReadFile(t, location)) != "precious" {
					t.Fatal("changed obstruction")
				}
			} else if kind != "elsewhere" {
				if string(testutil.ReadFile(t, filepath.Join(location, "precious"))) != "precious" {
					t.Fatal("changed obstruction")
				}
			}
		})
	}
	repo, store, _ := fixture(t)
	paths, _ := repo.Paths()
	exclude := filepath.Join(paths.CommonDir, "info", "exclude")
	testutil.WriteFile(t, exclude, []byte("user-rule"))
	withSession(t, repo, func(s *Session) {
		opened, err := s.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		opened.Close()
		if !bytes.Equal(testutil.ReadFile(t, exclude), []byte("user-rule\n/tasks/\n")) {
			t.Fatal("lost excludes")
		}
		main, err := repo.ResolveCommit("refs/heads/main")
		if err != nil {
			t.Fatal(err)
		}
		head, err := store.Repository.Head()
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, Branch, main, head.ID)
		opened, err = s.Ensure()
		if opened != nil {
			opened.Close()
		}
		if err == nil {
			t.Fatal("cached history validity")
		}
	})
}

func writeLooseTagObject(t *testing.T, commonDir string, target git.ID, targetType, name string) git.ID {
	t.Helper()
	body := fmt.Sprintf("object %s\ntype %s\ntag %s\ntagger Test <test@example.invalid> 1700000000 +0000\n\nannotated tag\n", target, targetType, name)
	raw := append([]byte(fmt.Sprintf("tag %d\x00", len(body))), body...)
	id := git.ID(sha1.Sum(raw))
	hex := id.String()
	objectPath := filepath.Join(commonDir, "objects", hex[:2], hex[2:])
	if err := os.MkdirAll(filepath.Dir(objectPath), 0700); err != nil {
		t.Fatal(err)
	}
	var compressed bytes.Buffer
	zw := zlib.NewWriter(&compressed)
	if _, err := zw.Write(raw); err != nil {
		t.Fatal(err)
	}
	if err := zw.Close(); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, objectPath, compressed.Bytes())
	return id
}

func TestNumberingPeelsDirectRefsAndResolvesSymbolicRefs(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	blob, err := repo.WriteBlob([]byte("# EXAMPLE-41: Tagged\n\nStatus: open\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree41, err := repo.WriteTree([]git.TreeEntry{{Name: "EXAMPLE-41 Tagged.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	commit41, err := repo.WriteCommit(tree41, nil, signature, signature, "task 41\n")
	if err != nil {
		t.Fatal(err)
	}
	tree57, err := repo.WriteTree([]git.TreeEntry{{Name: "EXAMPLE-57 Symbolic.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	commit57, err := repo.WriteCommit(tree57, nil, signature, signature, "task 57\n")
	if err != nil {
		t.Fatal(err)
	}
	// Configure two remotes: "tagged" has a direct ref pointing to an annotated
	// tag object; "sym" has a symbolic remote-tracking ref pointing to a branch.
	if err := repo.SetLocalConfig("remote.tagged.url", "https://example.invalid/tagged.git"); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("remote.sym.url", "https://example.invalid/sym.git"); err != nil {
		t.Fatal(err)
	}
	tagID := writeLooseTagObject(t, paths.CommonDir, commit41, "commit", "tasks-tag")
	writeLooseRef := func(name, content string) {
		t.Helper()
		full := filepath.Join(paths.CommonDir, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(full), 0700); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, full, []byte(content+"\n"))
	}
	writeLooseRef("refs/remotes/tagged/tasks", tagID.String())

	withSession(t, repo, func(s *Session) {
		n, err := s.NextTaskNumber("EXAMPLE")
		if err != nil || n != 42 {
			t.Fatalf("annotated tag remote ref: got %d, %v; want 42", n, err)
		}
	})

	gittest.PublishRef(t, repo, "refs/heads/sym-target", commit57, git.ID{})
	writeLooseRef("refs/remotes/sym/tasks", "ref: refs/heads/sym-target")

	withSession(t, repo, func(s *Session) {
		n, err := s.NextTaskNumber("EXAMPLE")
		if err != nil || n != 58 {
			t.Fatalf("symbolic remote ref: got %d, %v; want 58", n, err)
		}
	})

	// Direct ref pointing to a non-commit (blob) must still fail.
	writeLooseRef("refs/remotes/tagged/tasks", blob.String())
	withSession(t, repo, func(s *Session) {
		if _, err := s.NextTaskNumber("EXAMPLE"); err == nil {
			t.Fatal("expected error for direct ref pointing to blob")
		}
	})
}

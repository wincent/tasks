package store

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
)

func TestPreviewReadsNativeSmudgedTargetBytes(t *testing.T) {
	t.Parallel()
	for _, encoding := range []bool{false, true} {
		t.Run(map[bool]string{false: "crlf", true: "utf16"}[encoding], func(t *testing.T) {
			t.Parallel()
			repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			attr := "EXAMPLE-* text eol=crlf\n"
			if encoding {
				attr = "EXAMPLE-* working-tree-encoding=UTF-16LE\n"
			}
			var entries []git.TreeEntry
			for name, content := range map[string]string{
				".gitattributes":       attr,
				"EXAMPLE-1 Preview.md": "# EXAMPLE-1: Preview\n\nStatus: open\n",
			} {
				blob, err := repo.WriteBlob([]byte(content))
				if err != nil {
					t.Fatal(err)
				}
				entries = append(entries, git.TreeEntry{Name: name, ID: blob, Mode: 0100644})
			}
			tree, err := repo.WriteTree(entries)
			if err != nil {
				t.Fatal(err)
			}
			tip, err := repo.WriteCommit(tree, nil, signature, signature, "tasks\n")
			if err != nil {
				t.Fatal(err)
			}
			gittest.PublishRef(t, repo, Branch, tip, git.ID{})
			session, err := Begin(context.Background(), repo)
			if err != nil {
				t.Fatal(err)
			}
			defer session.Close()
			preview, err := session.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()
			task, readErr := preview.Read(1)
			// UTF-16LE ASCII happens to be valid UTF-8 (embedded NULs); the
			// preview must preserve those bytes, not substitute canonical text.
			if readErr != nil {
				t.Fatal(readErr)
			}
			if encoding {
				if !strings.ContainsRune(task.Content, 0) {
					t.Fatal("preview skipped native encoding")
				}
			} else if !strings.Contains(task.Content, "\r\n") {
				t.Fatal("preview skipped native CRLF")
			}
			if _, err := os.Lstat(preview.Path); !os.IsNotExist(err) {
				t.Fatalf("preview created checkout: %v", err)
			}
			opened, err := session.Ensure()
			if err != nil {
				t.Fatal(err)
			}
			defer opened.Close()
			actual, err := os.ReadFile(task.Path)
			if err != nil || string(actual) != task.Content {
				t.Fatalf("preview differs from native checkout: %q %v", actual, err)
			}
		})
	}
}

func TestCommitArtifactsProspectiveStore(t *testing.T) {
	t.Parallel()

	seedProspective := func(t *testing.T, extra map[string]string) (*git.Repository, git.ID) {
		t.Helper()
		repo := emptyRepository(t)
		for key, value := range map[string]string{
			"user.name":      signature.Name,
			"user.email":     signature.Email,
			"commit.gpgsign": "false",
		} {
			if err := repo.SetLocalConfig(key, value); err != nil {
				t.Fatal(err)
			}
		}
		files := map[string]string{
			"EXAMPLE-1 Prospective.md": "# EXAMPLE-1: Prospective\n\nStatus: open\n",
		}
		for name, content := range extra {
			files[name] = content
		}
		var edits []git.TreeEdit
		for name, content := range files {
			blob, err := repo.WriteBlob([]byte(content))
			if err != nil {
				t.Fatal(err)
			}
			edits = append(edits, git.TreeEdit{Path: name, ID: blob, Mode: 0100644})
		}
		tree, err := repo.EditTree(git.ID{}, edits)
		if err != nil {
			t.Fatal(err)
		}
		tip, err := repo.WriteCommit(tree, nil, signature, signature, "tasks\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, Branch, tip, git.ID{})
		return repo, tip
	}

	t.Run("commits-and-bootstraps", func(t *testing.T) {
		t.Parallel()
		repo, before := seedProspective(t, nil)
		session, err := Begin(context.Background(), repo)
		if err != nil {
			t.Fatal(err)
		}
		defer session.Close()

		preview, err := session.Preview("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer preview.Close()
		if !preview.Prospective() {
			t.Fatal("expected prospective store before tasks/ exists")
		}
		if _, err := os.Lstat(preview.Path); !os.IsNotExist(err) {
			t.Fatalf("tasks/ already exists before CommitArtifacts: %v", err)
		}

		head, err := preview.Head()
		if err != nil {
			t.Fatal(err)
		}
		task, err := preview.ReadWorking(1)
		if err != nil {
			t.Fatal(err)
		}
		wantFiles := map[string][]byte{
			"result.json": []byte("{}\n"),
			"raw.bin":     {0, 0xff, 1},
		}
		if err := session.CommitArtifacts(preview, head.ID, task, wantFiles); err != nil {
			t.Fatalf("CommitArtifacts on prospective store: %v", err)
		}

		ref, err := repo.Reference(Branch)
		if err != nil {
			t.Fatal(err)
		}
		parent, err := repo.ResolveCommit(ref.ID.String() + "^")
		if err != nil || parent != before {
			t.Fatalf("expected one artifact commit over %s, got parent %s (%v)", before, parent, err)
		}
		for name, want := range wantFiles {
			entry, err := repo.Entry(ref.ID, "storage/EXAMPLE-1/"+name)
			if err != nil {
				t.Fatal(err)
			}
			blob, err := repo.Blob(entry.ID)
			if err != nil || !bytes.Equal(blob, want) {
				t.Fatalf("committed %s = %q, %v; want %q", name, blob, err, want)
			}
			disk, err := os.ReadFile(preview.ArtifactPath(task, name))
			if err != nil || !bytes.Equal(disk, want) {
				t.Fatalf("worktree %s = %q, %v; want %q", name, disk, err, want)
			}
		}
		opened, err := Open(repo)
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		got, err := opened.Artifacts(task)
		if err != nil {
			t.Fatal(err)
		}
		if !reflect.DeepEqual(got, []string{"raw.bin", "result.json"}) {
			t.Fatalf("Artifacts = %v; want [raw.bin result.json]", got)
		}
	})

	t.Run("rejects-before-bootstrapping", func(t *testing.T) {
		t.Parallel()
		for _, tc := range []struct {
			name    string
			attrs   string
			config  map[string]string
			payload []byte
			wantErr string
		}{
			{
				name:    "clean-filter",
				attrs:   "storage/** filter=custom\n",
				config:  map[string]string{"filter.custom.clean": "must-not-run"},
				payload: []byte("data\n"),
				wantErr: "external filter",
			},
			{
				name:    "encoding",
				attrs:   "storage/** working-tree-encoding=UTF-16\n",
				payload: []byte("missing BOM"),
				wantErr: "working-tree-encoding",
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				t.Parallel()
				repo, before := seedProspective(t, map[string]string{".gitattributes": tc.attrs})
				for key, value := range tc.config {
					if err := repo.SetLocalConfig(key, value); err != nil {
						t.Fatal(err)
					}
				}
				session, err := Begin(context.Background(), repo)
				if err != nil {
					t.Fatal(err)
				}
				defer session.Close()

				preview, err := session.Preview("EXAMPLE")
				if err != nil {
					t.Fatal(err)
				}
				defer preview.Close()
				head, err := preview.Head()
				if err != nil {
					t.Fatal(err)
				}
				task, err := preview.ReadWorking(1)
				if err != nil {
					t.Fatal(err)
				}
				err = session.CommitArtifacts(preview, head.ID, task, map[string][]byte{"result.txt": tc.payload})
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("expected %q error, got %v", tc.wantErr, err)
				}
				if _, err := os.Lstat(preview.Path); !os.IsNotExist(err) {
					t.Fatalf("rejected CommitArtifacts created tasks/: %v", err)
				}
				ref, err := repo.Reference(Branch)
				if err != nil || ref.ID != before {
					t.Fatalf("task branch moved on rejection: %v, %v", ref, err)
				}
			})
		}
	})
}

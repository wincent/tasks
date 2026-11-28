package main

import (
	"path/filepath"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
)

func seedRepo(t *testing.T) (string, git.Paths) {
	t.Helper()
	root := filepath.Join(t.TempDir(), "repository")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	seedMain(t, repo)
	seedLocalTaskHistory(t, repo)
	for key, value := range map[string]string{"user.name": "Fixture", "user.email": "fixture@example.invalid"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	return paths.WorkDir, paths
}

func seedMain(t *testing.T, repo *git.Repository) {
	t.Helper()
	who := git.Signature{Name: "Fixture", Email: "fixture@example.invalid", When: time.Unix(1, 0)}
	empty, err := repo.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	base, err := repo.WriteCommit(empty, nil, who, who, "fixture: empty main\n")
	if err != nil {
		t.Fatal(err)
	}
	if err := repo.Checkout(base, base); err != nil {
		t.Fatal(err)
	}
	tx, err := repo.Prepare("refs/heads/main", base, map[string]git.ID{"refs/heads/main": {}}, who, "fixture main")
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Close()
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
}

func seedLocalTaskHistory(t *testing.T, repo *git.Repository) {
	t.Helper()
	blob, err := repo.WriteBlob([]byte("prefix: EXAMPLE\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.WriteTree([]git.TreeEntry{{Name: ".tasks.yml", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	who := git.Signature{Name: "Fixture", Email: "fixture@example.invalid", When: time.Unix(1, 0)}
	tip, err := repo.WriteCommit(tree, nil, who, who, "fixture: explicit independent task history\n")
	if err != nil {
		t.Fatal(err)
	}
	tx, err := repo.Prepare("refs/heads/tasks", tip, map[string]git.ID{"refs/heads/tasks": {}}, who, "fixture task history")
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Close()
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
}

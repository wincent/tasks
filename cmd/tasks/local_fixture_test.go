package main

import (
	"path/filepath"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
)

func seedRepo(t *testing.T) (string, git.Paths) {
	t.Helper()
	root := filepath.Join(t.TempDir(), "repository")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	gittest.SeedMain(t, repo)
	gittest.SeedLocalTasks(t, repo, "prefix: EXAMPLE\n")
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

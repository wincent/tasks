package cli

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
)

func TestInitRequiresExplicitLocalTaskHistory(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	ref, err := repo.Reference(store.Branch)
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, store.Branch, git.ID{}, ref.ID)
	for key, value := range map[string]string{"remote.first.url": "git@ssh-alias:project.git", "remote.second.url": "/inaccessible/project.git"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	config := testutil.ReadFile(t, filepath.Join(paths.CommonDir, "config"))
	env := testutil.EnvWithOverrides(nil, "PATH=/nonexistent")
	for _, args := range [][]string{{"init"}, {"create", "Missing history", "--body", "requirements"}} {
		output, _, err := invokeEnv(root, "", env, args...)
		if output != "" || err == nil {
			t.Fatalf("%v: %q %v", args, output, err)
		}
		for _, example := range []string{
			"local refs/heads/tasks is missing",
			"\n\n    git fetch REMOTE refs/heads/tasks:refs/heads/tasks\n\n",
			"\n    commit=$(git commit-tree ",
			"Then run `tasks init`.",
		} {
			if !strings.Contains(err.Error(), example) {
				t.Errorf("%v: missing delimited example %q in %v", args, example, err)
			}
		}
		if _, err := repo.Reference(store.Branch); !git.HasCode(err, git.NotFound) {
			t.Fatalf("created tasks branch: %v", err)
		}
		if _, err := os.Lstat(filepath.Join(paths.CommonDir, "tasks")); !os.IsNotExist(err) {
			t.Fatalf("created task state before missing-history refusal: %v", err)
		}
		if _, err := os.Lstat(filepath.Join(root, "tasks")); !os.IsNotExist(err) {
			t.Fatalf("created checkout: %v", err)
		}
		if string(config) != string(testutil.ReadFile(t, filepath.Join(paths.CommonDir, "config"))) {
			t.Fatal("changed configuration")
		}
	}
	gittest.SeedLocalTasks(t, repo, "prefix: EXAMPLE\n")
	runWithEnv := func(args ...string) string {
		t.Helper()
		out, diagnostic, err := invokeEnv(root, "", env, args...)
		if err != nil {
			t.Fatalf("%v: %v\n%s", args, err, diagnostic)
		}
		return out
	}
	if got := strings.TrimSpace(runWithEnv("init")); got != filepath.Join(root, "tasks") {
		t.Fatal(got)
	}
	const guide = "https://github.com/wincent/tasks/blob/main/docs/usage/getting-started.md"
	if help := runWithEnv("--help"); !strings.Contains(help, guide) {
		t.Fatalf("help missing setup guide: %s", help)
	}
	help := runWithEnv("init", "--help")
	for _, fragment := range []string{"existing local tasks branch", guide, "does not fetch, push, or reset"} {
		if !strings.Contains(help, fragment) {
			t.Fatalf("help missing %q: %s", fragment, help)
		}
	}
}

func TestLocalInitDoesNotRequireCommitIdentity(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	for _, key := range []string{"user.name", "user.email"} {
		if err := repo.SetLocalConfig(key, ""); err != nil {
			t.Fatal(err)
		}
	}
	if out, diagnostic, err := invoke(root, "", "init"); err != nil || out == "" {
		t.Fatalf("out=%q diagnostic=%q error=%v", out, diagnostic, err)
	}
	if _, _, err := invoke(root, "", "create", "Identity required", "--body", "fixture"); err == nil {
		t.Fatal("metadata commit accepted missing identity")
	}
}

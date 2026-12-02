package git

import (
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestProtectedBareRepositoryDiscovery(t *testing.T) {
	parentT := t
	var containerBase, containerGitDir string
	ensureContainer := func(t *testing.T) (string, string) {
		t.Helper()
		if containerBase == "" {
			containerBase = parentT.TempDir()
			containerGitDir = filepath.Join(containerBase, "container", ".git")
			repo, err := Init(containerGitDir, "", true)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			if err := repo.SetLocalConfig("safe.bareRepository", "all"); err != nil {
				t.Fatal(err)
			}
		}
		return containerBase, containerGitDir
	}
	var linkedBase, linkedWorktree, linkedAdmin string
	ensureLinked := func(t *testing.T) (string, string, string) {
		t.Helper()
		if linkedBase == "" {
			linkedBase = parentT.TempDir()
			repo, err := Init(filepath.Join(linkedBase, "repository"), "", false)
			if err != nil {
				t.Fatal(err)
			}
			defer repo.Close()
			if err := repo.SetLocalConfig("safe.bareRepository", "all"); err != nil {
				t.Fatal(err)
			}
			tip := commit(t, repo, "base\n")
			publish(t, repo, "refs/heads/main", tip, ID{})
			publish(t, repo, "refs/heads/linked", tip, ID{})
			linkedWorktree = filepath.Join(linkedBase, "linked")
			if err := repo.AddWorktree("linked", linkedWorktree, "refs/heads/linked"); err != nil {
				t.Fatal(err)
			}
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			linkedAdmin = filepath.Join(paths.CommonDir, "worktrees", "linked")
		}
		return linkedBase, linkedWorktree, linkedAdmin
	}

	for _, mode := range []string{"bare", "nested-bare", "misleading-core-bare", "ordinary", "separate", "container", "admin", "linked", "linked-admin", "submodule-admin"} {
		t.Run(mode, func(t *testing.T) {
			var base, path string
			switch mode {
			case "container", "admin":
				var gitDir string
				base, gitDir = ensureContainer(t)
				if mode == "container" {
					path = filepath.Dir(gitDir)
				} else {
					path = gitDir
				}
			case "linked", "linked-admin":
				var wt, admin string
				base, wt, admin = ensureLinked(t)
				if mode == "linked" {
					path = wt
				} else {
					path = admin
				}
			default:
				base = t.TempDir()
				path = filepath.Join(base, "repository")
				bare := mode == "bare" || mode == "nested-bare" || mode == "misleading-core-bare" || mode == "submodule-admin"
				workdir := ""
				if mode == "separate" {
					workdir = filepath.Join(base, "checkout")
				}
				if mode == "submodule-admin" {
					path = filepath.Join(base, "super", ".git", "modules", "child")
				}
				if mode == "nested-bare" {
					outer, err := Init(filepath.Join(base, "outer"), "", false)
					if err != nil {
						t.Fatal(err)
					}
					defer outer.Close()
					path = filepath.Join(base, "outer", "nested", "bare")
				}
				repo, err := Init(path, workdir, bare)
				if err != nil {
					t.Fatal(err)
				}
				defer repo.Close()
				if err := repo.SetLocalConfig("safe.bareRepository", "all"); err != nil {
					t.Fatal(err)
				}
				if mode == "misleading-core-bare" {
					if err := repo.SetLocalConfig("core.bare", "false"); err != nil {
						t.Fatal(err)
					}
				}
				if mode == "separate" {
					path = workdir
				}
			}
			reject := mode == "bare" || mode == "nested-bare" || mode == "misleading-core-bare"
			injectConfiguration(t, [2]string{"safe.bareRepository", "explicit"})
			before := testutil.SnapshotTree(t, base)
			opened, err := Open(path)
			if opened != nil {
				opened.Close()
			}
			if reject {
				if err == nil || !strings.Contains(err.Error(), "safe.bareRepository") {
					t.Fatalf("bare discovery admitted: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			if after := testutil.SnapshotTree(t, base); !reflect.DeepEqual(before, after) {
				t.Fatal("discovery policy changed repository state")
			}
			injectConfiguration(t, [2]string{"safe.bareRepository", "all"})
			opened, err = Open(path)
			if err != nil {
				t.Fatal(err)
			}
			opened.Close()
		})
	}
}

func TestProtectedBareRepositoryCommandIncludesAndPrecedence(t *testing.T) {
	_, root := fixture(t, true)
	file := filepath.Join(t.TempDir(), "included")
	testutil.WriteFile(t, file, []byte("[safe]\nbareRepository = explicit\n"))
	injectConfiguration(t, [2]string{"safe.bareRepository", "all"}, [2]string{"include.path", file})
	if repo, err := Open(root); err == nil {
		repo.Close()
		t.Fatal("ignored included protected policy")
	}
	t.Setenv("GIT_CONFIG_PARAMETERS", "'safe.bareRepository'='all'")
	repo, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	repo.Close()
	// Repo-dependent includes (both nested and direct) are not active in the
	// protected-config pass and cannot relax bare discovery policy.
	conditional := filepath.Join(filepath.Dir(file), "conditional")
	testutil.WriteFile(t, file, []byte("[includeIf \"onbranch:main\"]\npath = conditional\n"))
	testutil.WriteFile(t, conditional, []byte("[safe]\nbareRepository = all\n"))
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	for _, entry := range [][2]string{{"include.path", file}, {"includeIf.gitdir:.path", conditional}} {
		injectConfiguration(t, [2]string{"safe.bareRepository", "explicit"}, entry)
		if repo, err := Open(root); err == nil {
			repo.Close()
			t.Fatalf("conditional ordinary configuration (%s) relaxed protected policy", entry[0])
		} else if !strings.Contains(err.Error(), "safe.bareRepository") {
			t.Fatalf("wrong discovery policy error for %s: %v", entry[0], err)
		}
	}
	for _, value := range []string{"", "EXPLICIT", "secret-invalid-policy"} {
		injectConfiguration(t, [2]string{"safe.bareRepository", value}, [2]string{"safe.bareRepository", "all"})
		if repo, err := Open(root); err == nil {
			repo.Close()
			t.Fatal("accepted an invalid earlier policy value")
		} else if strings.Contains(err.Error(), "secret-invalid-policy") {
			t.Fatal("policy diagnostic leaked a supplied value")
		}
	}
}

func TestProtectedBareRepositoryGlobalPolicy(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		".gitconfig": "[safe]\nbareRepository = explicit\n",
	}) {
		return
	}
	_, root := fixture(t, true)
	if repo, err := Open(root); err == nil {
		repo.Close()
		t.Fatal("ignored protected global bare policy")
	} else if !strings.Contains(err.Error(), "safe.bareRepository") {
		t.Fatal(err)
	}
}

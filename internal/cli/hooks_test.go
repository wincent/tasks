package cli

import (
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/process"
	"github.com/wincent/tasks/internal/state"
)

func writeExecutableHook(t *testing.T, path string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte("#!/bin/sh\nexit 1\n"), 0700); err != nil {
		t.Fatal(err)
	}
}

func TestHookDisabledOnEmptyHooksPath(t *testing.T) {
	t.Parallel()

	t.Run("hook skips worktree root and default hooks", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		setFixtureConfig(t, repo, "core.hooksPath", "")

		hookNames := []string{"post-checkout", "pre-merge-commit", "prepare-commit-msg", "commit-msg", "post-merge"}
		for _, name := range hookNames {
			writeExecutableHook(t, filepath.Join(root, name))
			writeExecutableHook(t, filepath.Join(root, ".git", "hooks", name))
		}

		for _, name := range hookNames {
			var called bool
			err := hook(context.Background(), repo, name, nil, IO{
				Out: io.Discard,
				Err: io.Discard,
				Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
					called = true
					t.Errorf("hook %s unexpectedly ran: %q", name, child.Args)
					return process.Result{}
				}),
			})
			if err != nil {
				t.Fatalf("hook %s returned error: %v", name, err)
			}
			if called {
				t.Fatalf("hook %s should not execute when core.hooksPath is empty", name)
			}
		}
	})

	t.Run("merge ignores committed root hooks and default hooks", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		run(t, root, "create", "Empty hooksPath merge", "--body", "Original")

		mergeHooks := []string{"pre-merge-commit", "prepare-commit-msg", "commit-msg", "post-merge"}
		for _, name := range mergeHooks {
			writeExecutableHook(t, filepath.Join(root, name))
			writeExecutableHook(t, filepath.Join(root, ".git", "hooks", name))
		}
		commitFixtureFiles(t, root, "commit root hook-named files", mergeHooks...)

		worktree := filepath.Join(t.TempDir(), "task")
		fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
		commitImplementation(t, worktree, "feature.txt", "task change\n")

		setFixtureConfig(t, repo, "core.hooksPath", "")

		var called []string
		err := Run(context.Background(), root, []string{"merge", "1"}, IO{
			Out: io.Discard,
			Err: io.Discard,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				called = append(called, strings.Join(child.Args, " "))
				return process.Result{}
			}),
		})
		if err != nil {
			t.Fatalf("merge with empty core.hooksPath failed: %v", err)
		}
		if len(called) != 0 {
			t.Fatalf("merge unexpectedly invoked commands with empty core.hooksPath: %q", called)
		}
		assertTaskStatus(t, root, 1, "merged")
	})
}

func TestHookExpandsTildeViaConfigurationPath(t *testing.T) {
	t.Parallel()

	home, err := git.ConfigurationPath("~")
	if err != nil {
		t.Fatalf("expand ~: %v", err)
	}
	envHome := os.Getenv("HOME")
	homeInfo, err := os.Stat(home)
	if err != nil {
		t.Fatalf("stat expanded home %q: %v", home, err)
	}
	envInfo, err := os.Stat(envHome)
	if err != nil {
		t.Fatalf("stat HOME %q: %v", envHome, err)
	}
	if !os.SameFile(homeInfo, envInfo) {
		t.Fatalf("expanded home %q does not match HOME %q", home, envHome)
	}

	t.Run("bare tilde falls back to process HOME when IO.Env is nil", func(t *testing.T) {
		t.Parallel()
		expanded, err := expandHooksPath("~", IO{})
		if err != nil {
			t.Fatalf("expandHooksPath(~, IO{}): %v", err)
		}
		expandedInfo, err := os.Stat(expanded)
		if err != nil {
			t.Fatalf("stat expanded %q: %v", expanded, err)
		}
		if !os.SameFile(expandedInfo, envInfo) {
			t.Fatalf("expandHooksPath(~, IO{}) = %q, does not match HOME %q", expanded, envHome)
		}
	})

	t.Run("tilde slash resolves subdirectory against home directory", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		sub, err := os.MkdirTemp(home, "hooks-*")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.RemoveAll(sub) })
		name := filepath.Base(sub)

		setFixtureConfig(t, repo, "core.hooksPath", "~/"+name)

		// Decoy at <WorkDir>/~/<name>/post-checkout must not be executed.
		writeExecutableHook(t, filepath.Join(root, "~", name, "post-checkout"))

		wantPath := filepath.Join(sub, "post-checkout")
		writeExecutableHook(t, wantPath)

		var got process.Command
		var called bool
		err = hook(context.Background(), repo, "post-checkout", []string{"old", "new", "1"}, IO{
			Out: io.Discard,
			Err: io.Discard,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				called = true
				got = child
				return process.Result{}
			}),
		})
		if err != nil {
			t.Fatalf("hook returned error: %v", err)
		}
		if !called {
			t.Fatalf("expected hook at %q to execute", wantPath)
		}
		if len(got.Args) == 0 || got.Args[0] != wantPath {
			t.Fatalf("executed %q, want %q", got.Args, wantPath)
		}
		if got.Directory != root {
			t.Fatalf("hook directory %q, want %q", got.Directory, root)
		}
	})
}

func TestHookRelativeHooksPath(t *testing.T) {
	t.Parallel()

	repo, root := fixture(t)
	setFixtureConfig(t, repo, "core.hooksPath", "custom-hooks")

	wantPath := filepath.Join(root, "custom-hooks", "post-checkout")
	writeExecutableHook(t, wantPath)

	var got process.Command
	var called bool
	err := hook(context.Background(), repo, "post-checkout", nil, IO{
		Out: io.Discard,
		Err: io.Discard,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			called = true
			got = child
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("hook returned error: %v", err)
	}
	if !called {
		t.Fatal("expected relative hook to execute")
	}
	if len(got.Args) == 0 || got.Args[0] != wantPath {
		t.Fatalf("executed %q, want %q", got.Args, wantPath)
	}
}

func TestHookCommandConfigEmptyHooksPathDisablesHooks(t *testing.T) {
	repo, root := fixture(t)
	hooks := t.TempDir()
	setFixtureConfig(t, repo, "core.hooksPath", hooks)
	writeExecutableHook(t, filepath.Join(hooks, "post-checkout"))
	writeExecutableHook(t, filepath.Join(root, "post-checkout"))
	writeExecutableHook(t, filepath.Join(root, ".git", "hooks", "post-checkout"))

	t.Setenv("GIT_CONFIG_COUNT", "1")
	t.Setenv("GIT_CONFIG_KEY_0", "core.hooksPath")
	t.Setenv("GIT_CONFIG_VALUE_0", "")

	reopened := openFixtureRepo(t, root)
	var called bool
	err := hook(context.Background(), reopened, "post-checkout", nil, IO{
		Out: io.Discard,
		Err: io.Discard,
		Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
			called = true
			t.Errorf("unexpectedly executed %q", child.Args)
			return process.Result{}
		}),
	})
	if err != nil {
		t.Fatalf("hook returned error: %v", err)
	}
	if called {
		t.Fatal("command-level empty core.hooksPath should disable hooks")
	}
}

func TestHookTildeRespectsIOEnvHome(t *testing.T) {
	t.Parallel()

	processHome := os.Getenv("HOME")

	t.Run("bare tilde resolves against IO.Env HOME", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		customHome := t.TempDir()
		if customHome == processHome {
			t.Fatalf("customHome %q unexpectedly equals process HOME", customHome)
		}
		setFixtureConfig(t, repo, "core.hooksPath", "~")

		// Decoy at <WorkDir>/~/post-checkout must not be executed.
		writeExecutableHook(t, filepath.Join(root, "~", "post-checkout"))

		wantPath := filepath.Join(customHome, "post-checkout")
		writeExecutableHook(t, wantPath)

		var got process.Command
		var called bool
		err := hook(context.Background(), repo, "post-checkout", []string{"old", "new", "1"}, IO{
			Env: []string{"HOME=" + customHome},
			Out: io.Discard,
			Err: io.Discard,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				called = true
				got = child
				return process.Result{}
			}),
		})
		if err != nil {
			t.Fatalf("hook returned error: %v", err)
		}
		if !called {
			t.Fatalf("expected hook at %q to execute", wantPath)
		}
		if len(got.Args) == 0 || got.Args[0] != wantPath {
			t.Fatalf("executed %q, want %q", got.Args, wantPath)
		}
		if got.Directory != root {
			t.Fatalf("hook directory %q, want %q", got.Directory, root)
		}
		if os.Getenv("HOME") != processHome {
			t.Fatalf("process HOME mutated: got %q, want %q", os.Getenv("HOME"), processHome)
		}
	})

	t.Run("tilde slash resolves subdirectory against IO.Env HOME", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		customHome := t.TempDir()
		setFixtureConfig(t, repo, "core.hooksPath", "~/custom-hooks")

		// Decoy at <WorkDir>/~/custom-hooks/post-checkout must not be executed.
		writeExecutableHook(t, filepath.Join(root, "~", "custom-hooks", "post-checkout"))

		wantPath := filepath.Join(customHome, "custom-hooks", "post-checkout")
		writeExecutableHook(t, wantPath)

		var got process.Command
		var called bool
		err := hook(context.Background(), repo, "post-checkout", []string{"old", "new", "1"}, IO{
			Env: []string{"HOME=" + customHome},
			Out: io.Discard,
			Err: io.Discard,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				called = true
				got = child
				return process.Result{}
			}),
		})
		if err != nil {
			t.Fatalf("hook returned error: %v", err)
		}
		if !called {
			t.Fatalf("expected hook at %q to execute", wantPath)
		}
		if len(got.Args) == 0 || got.Args[0] != wantPath {
			t.Fatalf("executed %q, want %q", got.Args, wantPath)
		}
		if got.Directory != root {
			t.Fatalf("hook directory %q, want %q", got.Directory, root)
		}
	})

	t.Run("tilde user still fails with IO.Env HOME", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		customHome := t.TempDir()
		setFixtureConfig(t, repo, "core.hooksPath", "~someone/hooks")

		writeExecutableHook(t, filepath.Join(root, "~someone", "hooks", "post-checkout"))
		writeExecutableHook(t, filepath.Join(customHome, "hooks", "post-checkout"))

		var called bool
		err := hook(context.Background(), repo, "post-checkout", nil, IO{
			Env: []string{"HOME=" + customHome},
			Out: io.Discard,
			Err: io.Discard,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				called = true
				t.Errorf("unexpectedly executed %q", child.Args)
				return process.Result{}
			}),
		})
		if err == nil {
			t.Fatal("expected error expanding ~someone/hooks, got nil")
		}
		if called {
			t.Fatal("decoy under ~someone/hooks must not execute")
		}
	})

	t.Run("unset HOME in IO.Env fails tilde expansion", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t)
		setFixtureConfig(t, repo, "core.hooksPath", "~/hooks")

		var called bool
		err := hook(context.Background(), repo, "post-checkout", nil, IO{
			Env: []string{"PATH=/usr/bin"},
			Out: io.Discard,
			Err: io.Discard,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				called = true
				t.Errorf("unexpectedly executed %q", child.Args)
				return process.Result{}
			}),
		})
		if err == nil {
			t.Fatal("expected error expanding ~/hooks when HOME is unset in IO.Env, got nil")
		}
		if called {
			t.Fatal("hook must not execute when HOME is unset in IO.Env")
		}
	})

	t.Run("expandHooksPath preserves NUL validation and empty disabling", func(t *testing.T) {
		t.Parallel()
		customHome := t.TempDir()
		streams := IO{Env: []string{"HOME=" + customHome}}

		if got, err := expandHooksPath("", streams); err != nil || got != "" {
			t.Fatalf("expandHooksPath empty: got %q, %v; want empty, nil", got, err)
		}
		if got, err := expandHooksPath("~/", streams); err != nil || got != customHome {
			t.Fatalf("expandHooksPath ~/: got %q, %v; want %q, nil", got, err, customHome)
		}
		if _, err := expandHooksPath("~/\x00hooks", streams); err == nil || err.Error() != "Git argument contains NUL" {
			t.Fatalf("expandHooksPath NUL directory: got %v, want Git argument contains NUL", err)
		}
		badHome := IO{Env: []string{"HOME=" + customHome + "\x00bad"}}
		for _, path := range []string{"~", "~/hooks"} {
			if _, err := expandHooksPath(path, badHome); err == nil || err.Error() != "Git argument contains NUL" {
				t.Fatalf("expandHooksPath %q with NUL HOME: got %v, want Git argument contains NUL", path, err)
			}
		}
	})
}

func TestMergeRejectsNonRegularMergeMsg(t *testing.T) {
	t.Parallel()

	secretDir := t.TempDir()
	secretPath := filepath.Join(secretDir, "secret.txt")
	const secretSentinel = "SECRET_MERGE_MSG_SENTINEL"
	if err := os.WriteFile(secretPath, []byte(secretSentinel+"\n"), 0600); err != nil {
		t.Fatal(err)
	}

	for _, hookName := range []string{"prepare-commit-msg", "commit-msg"} {
		for _, kind := range []string{"symlink", "dangling-symlink", "fifo", "directory"} {
			t.Run(hookName+"/"+kind, func(t *testing.T) {
				t.Parallel()
				repo, root := fixture(t)
				run(t, root, "create", "Merge msg safety", "--body", "Original")

				worktree := filepath.Join(t.TempDir(), "task")
				fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
				commitImplementation(t, worktree, "feature.txt", "task change\n")
				// Advance main with an independent file so buildMerge creates a merge commit.
				commitImplementation(t, root, "main-only.txt", "main change\n")

				hooksDir := t.TempDir()
				wantHook := filepath.Join(hooksDir, hookName)
				writeExecutableHook(t, wantHook)
				setFixtureConfig(t, repo, "core.hooksPath", hooksDir)

				beforeMain := fixtureRevision(t, repo, "main")
				var stderr bytes.Buffer
				var hookRan bool
				err := Run(context.Background(), root, []string{"merge", "1"}, IO{
					Out: io.Discard,
					Err: &stderr,
					Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
						if len(child.Args) < 2 || child.Args[0] != wantHook {
							t.Errorf("unexpected command invoked: %q", child.Args)
							return process.Result{Code: 1}
						}
						hookRan = true
						msgPath := child.Args[1]
						if err := os.Remove(msgPath); err != nil {
							t.Errorf("remove MERGE_MSG: %v", err)
							return process.Result{Code: 1}
						}
						switch kind {
						case "symlink":
							if err := os.Symlink(secretPath, msgPath); err != nil {
								t.Errorf("symlink MERGE_MSG: %v", err)
								return process.Result{Code: 1}
							}
						case "dangling-symlink":
							if err := os.Symlink(filepath.Join(secretDir, "missing.txt"), msgPath); err != nil {
								t.Errorf("dangling symlink MERGE_MSG: %v", err)
								return process.Result{Code: 1}
							}
						case "fifo":
							if err := syscall.Mkfifo(msgPath, 0600); err != nil {
								t.Errorf("mkfifo MERGE_MSG: %v", err)
								return process.Result{Code: 1}
							}
						case "directory":
							if err := os.Mkdir(msgPath, 0700); err != nil {
								t.Errorf("mkdir MERGE_MSG: %v", err)
								return process.Result{Code: 1}
							}
						}
						return process.Result{}
					}),
				})
				if !hookRan {
					t.Fatalf("expected %s hook to run", hookName)
				}
				if !errors.Is(err, state.ErrNotRegularFile) {
					t.Fatalf("merge err = %v; want state.ErrNotRegularFile", err)
				}
				if kind == "dangling-symlink" && errors.Is(err, os.ErrNotExist) {
					t.Fatalf("merge err = %v; must not report os.ErrNotExist", err)
				}
				if strings.Contains(err.Error(), secretSentinel) {
					t.Fatalf("merge error leaked symlink target contents: %v", err)
				}
				if gotMain := fixtureRevision(t, repo, "main"); gotMain != beforeMain {
					t.Fatalf("main moved from %s to %s after rejected MERGE_MSG", beforeMain, gotMain)
				}
				assertTaskStatus(t, root, 1, "blocked")
				if strings.Contains(stderr.String(), "Kept temporary merge checkout") {
					t.Fatalf("unexpectedly kept temporary merge checkout: %s", stderr.String())
				}
				assertNoScratchMergeWorktrees(t, repo, root)

				// Confirm merge.lock and the task lock were released cleanly.
				directory, err := operationState(repo)
				if err != nil {
					t.Fatal(err)
				}
				mergeLock, err := state.TryLock(filepath.Join(directory, "merge.lock"))
				if err != nil {
					t.Fatalf("merge.lock remained held after error: %v", err)
				}
				mergeLock.Close()
				lock, err := taskLock(directory, "EXAMPLE", 1)
				if err != nil {
					t.Fatalf("task lock remained held after error: %v", err)
				}
				lock.Close()
			})
		}
	}
}

func assertNoScratchMergeWorktrees(t *testing.T, repo *git.Repository, root string) {
	t.Helper()
	trees, err := repo.Worktrees()
	if err != nil {
		t.Fatal(err)
	}
	for _, tree := range trees {
		if strings.HasPrefix(tree.Name, "task-merge-") {
			t.Fatalf("registered temporary merge worktree leaked: %+v", tree)
		}
	}
	for _, dir := range []string{
		filepath.Join(root, ".agent-worktrees"),
		filepath.Join(root, ".git", "worktrees"),
	} {
		entries, err := os.ReadDir(dir)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			t.Fatalf("ReadDir(%q): %v", dir, err)
		}
		for _, entry := range entries {
			if strings.HasPrefix(entry.Name(), "task-merge-") {
				t.Fatalf("temporary merge worktree residue leaked at %s", filepath.Join(dir, entry.Name()))
			}
		}
	}
}

func findPreservedScratchMergeWorktree(t *testing.T, repo *git.Repository, root string) git.Worktree {
	t.Helper()
	trees, err := repo.Worktrees()
	if err != nil {
		t.Fatal(err)
	}
	var found []git.Worktree
	for _, tree := range trees {
		if strings.HasPrefix(tree.Name, "task-merge-") {
			found = append(found, tree)
		}
	}
	if len(found) != 1 {
		t.Fatalf("found %d preserved task-merge-* worktrees, want 1: %+v", len(found), found)
	}
	if _, err := os.Stat(filepath.Join(root, ".agent-worktrees", found[0].Name)); err != nil {
		t.Fatalf("expected preserved worktree directory under .agent-worktrees: %v", err)
	}
	if _, err := os.Stat(filepath.Join(root, ".git", "worktrees", found[0].Name)); err != nil {
		t.Fatalf("expected preserved worktree metadata under .git/worktrees: %v", err)
	}
	return found[0]
}

func setupDivergedMergeTask(t *testing.T) (*git.Repository, string, string) {
	t.Helper()
	repo, root := fixture(t)
	if err := os.WriteFile(filepath.Join(root, "shared.txt"), []byte("base\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "removed.txt"), []byte("remove me\n"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".gitignore"), []byte("ignored.tmp\n"), 0600); err != nil {
		t.Fatal(err)
	}
	commitFixtureFiles(t, root, "seed merge files", "shared.txt", "removed.txt", ".gitignore")
	run(t, root, "create", "Merge scratch cleanup", "--body", "Original")

	worktree := filepath.Join(t.TempDir(), "task")
	fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")
	worktreeRepo := openFixtureRepo(t, worktree)
	sharedBlob, err := worktreeRepo.WriteBlob([]byte("task edit\n"))
	if err != nil {
		t.Fatal(err)
	}
	addedBlob, err := worktreeRepo.WriteBlob([]byte("task added\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := worktreeRepo.EditTree(fixtureHead(t, worktreeRepo).ID, []git.TreeEdit{
		{Path: "shared.txt", ID: sharedBlob, Mode: 0100644},
		{Path: "nested/added.txt", ID: addedBlob, Mode: 0100644},
		{Path: "removed.txt", Mode: 0},
	})
	if err != nil {
		t.Fatal(err)
	}
	fixtureCommitTree(t, worktreeRepo, tree, "task edits")

	// Advance main independently so buildMerge builds a real merge commit.
	commitImplementation(t, root, "main-only.txt", "main change\n")
	return repo, root, worktree
}

func TestMergeCleansTemporaryWorktreeOnAbort(t *testing.T) {
	t.Parallel()

	for _, hookName := range []string{"pre-merge-commit", "prepare-commit-msg", "commit-msg"} {
		t.Run("hook/"+hookName, func(t *testing.T) {
			t.Parallel()
			repo, root, _ := setupDivergedMergeTask(t)
			hooksDir := t.TempDir()
			wantHook := filepath.Join(hooksDir, hookName)
			writeExecutableHook(t, wantHook)
			setFixtureConfig(t, repo, "core.hooksPath", hooksDir)

			var stderr bytes.Buffer
			var hookRan bool
			err := Run(context.Background(), root, []string{"merge", "1"}, IO{
				Out: io.Discard,
				Err: &stderr,
				Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
					if len(child.Args) == 0 || child.Args[0] != wantHook {
						t.Errorf("unexpected command: %q", child.Args)
						return process.Result{Code: 1}
					}
					hookRan = true
					return process.Result{Code: 1, Err: errors.New("hook rejected")}
				}),
			})
			if !hookRan {
				t.Fatalf("expected %s hook to run", hookName)
			}
			if err == nil || !strings.Contains(err.Error(), hookName) {
				t.Fatalf("merge err = %v, want %s failure", err, hookName)
			}
			if strings.Contains(stderr.String(), "Kept temporary merge checkout") {
				t.Fatalf("unexpectedly kept temporary merge checkout: %s", stderr.String())
			}
			assertNoScratchMergeWorktrees(t, repo, root)
		})
	}

	t.Run("signing-failure", func(t *testing.T) {
		t.Parallel()
		repo, root, _ := setupDivergedMergeTask(t)
		signer := filepath.Join(t.TempDir(), "fake-gpg")
		writeExecutableHook(t, signer)
		for key, value := range map[string]string{
			"commit.gpgsign":      "true",
			"gpg.format":          "openpgp",
			"gpg.openpgp.program": signer,
		} {
			setFixtureConfig(t, repo, key, value)
		}

		var stderr bytes.Buffer
		var signerRan bool
		err := Run(context.Background(), root, []string{"merge", "1"}, IO{
			Out: io.Discard,
			Err: &stderr,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				if len(child.Args) == 0 || child.Args[0] != signer {
					t.Errorf("unexpected command: %q", child.Args)
					return process.Result{Code: 1}
				}
				signerRan = true
				return process.Result{Code: 2, Err: errors.New("signing failed")}
			}),
		})
		if !signerRan {
			t.Fatal("expected signer to run")
		}
		if err == nil {
			t.Fatal("expected signing error, got nil")
		}
		if strings.Contains(stderr.String(), "Kept temporary merge checkout") {
			t.Fatalf("unexpectedly kept temporary merge checkout: %s", stderr.String())
		}
		assertNoScratchMergeWorktrees(t, repo, root)
	})

	t.Run("context-canceled", func(t *testing.T) {
		t.Parallel()
		repo, root, _ := setupDivergedMergeTask(t)
		hooksDir := t.TempDir()
		wantHook := filepath.Join(hooksDir, "pre-merge-commit")
		writeExecutableHook(t, wantHook)
		setFixtureConfig(t, repo, "core.hooksPath", hooksDir)

		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		var stderr bytes.Buffer
		var hookRan bool
		err := Run(ctx, root, []string{"merge", "1"}, IO{
			Out: io.Discard,
			Err: &stderr,
			Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
				if len(child.Args) == 0 || child.Args[0] != wantHook {
					t.Errorf("unexpected command: %q", child.Args)
					return process.Result{Code: 1}
				}
				hookRan = true
				cancel()
				return process.Result{}
			}),
		})
		if !hookRan {
			t.Fatal("expected pre-merge-commit hook to run")
		}
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("merge err = %v, want context.Canceled", err)
		}
		if strings.Contains(stderr.String(), "Kept temporary merge checkout") {
			t.Fatalf("unexpectedly kept temporary merge checkout: %s", stderr.String())
		}
		assertNoScratchMergeWorktrees(t, repo, root)
	})
}

func TestMergePreservesTemporaryWorktreeOnHookMutation(t *testing.T) {
	t.Parallel()

	cases := []struct {
		name      string
		mutate    func(t *testing.T, workdir string)
		checkPath string
		wantBody  string
	}{
		{
			name: "untracked-file",
			mutate: func(t *testing.T, workdir string) {
				if err := os.WriteFile(filepath.Join(workdir, "hook-note.txt"), []byte("keep me\n"), 0600); err != nil {
					t.Fatal(err)
				}
			},
			checkPath: "hook-note.txt",
			wantBody:  "keep me\n",
		},
		{
			name: "unstaged-edit",
			mutate: func(t *testing.T, workdir string) {
				if err := os.WriteFile(filepath.Join(workdir, "shared.txt"), []byte("hook edited\n"), 0600); err != nil {
					t.Fatal(err)
				}
			},
			checkPath: "shared.txt",
			wantBody:  "hook edited\n",
		},
		{
			name: "ignored-file",
			mutate: func(t *testing.T, workdir string) {
				if err := os.WriteFile(filepath.Join(workdir, "ignored.tmp"), []byte("ignored artifact\n"), 0600); err != nil {
					t.Fatal(err)
				}
			},
			checkPath: "ignored.tmp",
			wantBody:  "ignored artifact\n",
		},
		{
			name: "staged-edit",
			mutate: func(t *testing.T, workdir string) {
				target := filepath.Join(workdir, "hook-staged.txt")
				if err := os.WriteFile(target, []byte("staged by hook\n"), 0600); err != nil {
					t.Fatal(err)
				}
				scratchRepo := openFixtureRepo(t, workdir)
				blob, err := scratchRepo.WriteBlob([]byte("staged by hook\n"))
				if err != nil {
					t.Fatal(err)
				}
				paths, err := scratchRepo.Paths()
				if err != nil {
					t.Fatal(err)
				}
				indexPath := filepath.Join(paths.GitDir, "index")
				tempIndex := filepath.Join(t.TempDir(), "index")
				data, err := os.ReadFile(indexPath)
				if err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(tempIndex, data, 0600); err != nil {
					t.Fatal(err)
				}
				if err := scratchRepo.EditIndexFile(tempIndex, git.ID{}, []git.TreeEdit{{Path: "hook-staged.txt", ID: blob, Mode: 0100644}}); err != nil {
					t.Fatal(err)
				}
				updated, err := os.ReadFile(tempIndex)
				if err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(indexPath, updated, 0600); err != nil {
					t.Fatal(err)
				}
			},
			checkPath: "hook-staged.txt",
			wantBody:  "staged by hook\n",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root, _ := setupDivergedMergeTask(t)
			hooksDir := t.TempDir()
			wantHook := filepath.Join(hooksDir, "pre-merge-commit")
			writeExecutableHook(t, wantHook)
			setFixtureConfig(t, repo, "core.hooksPath", hooksDir)

			var stderr bytes.Buffer
			err := Run(context.Background(), root, []string{"merge", "1"}, IO{
				Out: io.Discard,
				Err: &stderr,
				Runner: piFixture(func(_ context.Context, child process.Command) process.Result {
					if len(child.Args) == 0 || child.Args[0] != wantHook {
						t.Errorf("unexpected command: %q", child.Args)
						return process.Result{Code: 1}
					}
					tc.mutate(t, child.Directory)
					return process.Result{Code: 1, Err: errors.New("hook rejected")}
				}),
			})
			if err == nil {
				t.Fatal("expected merge error, got nil")
			}
			if !strings.Contains(stderr.String(), "Kept temporary merge checkout") {
				t.Fatalf("expected stderr to report kept temporary merge checkout, got: %s", stderr.String())
			}
			preserved := findPreservedScratchMergeWorktree(t, repo, root)
			got, err := os.ReadFile(filepath.Join(preserved.Path, tc.checkPath))
			if err != nil {
				t.Fatalf("read preserved %s: %v", tc.checkPath, err)
			}
			if string(got) != tc.wantBody {
				t.Fatalf("preserved %s = %q, want %q", tc.checkPath, string(got), tc.wantBody)
			}
		})
	}
}

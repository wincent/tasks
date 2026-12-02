package cli

import (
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
				var hookRan bool
				err := Run(context.Background(), root, []string{"merge", "1"}, IO{
					Out: io.Discard,
					Err: io.Discard,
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

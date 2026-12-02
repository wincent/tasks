# TASKS-255: Reduce per-test fixture setup overhead in internal/cli initFixtureRepo and taskWorkflowFixtureWith

Status: active

## Description

From `TASKS-230` (finding #4, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

`internal/cli` is the slowest package in the test suite (11.02s solo wall, 68.90s sampled CPU). CPU profiling shows avoidable per-test fixture setup overhead in two core helpers:

1. `initFixtureRepo` (`internal/cli/command_fixture_test.go:35-54`) consumes 7.71s CPU (11.2% of `internal/cli`), of which 1.66s (92.7% of all `SetLocalConfig` time in `internal/cli`) is spent making three separate `repo.SetLocalConfig` calls (`user.name`, `user.email`, `commit.gpgsign`), each doing a full libgit2 config load, lockfile write, and rename.
2. `taskWorkflowFixtureWith` (`internal/cli/workflow_test.go:38-65`) calls `commitTasksConfig(t, repo, config)` (`internal/cli/command_fixture_test.go:64-124`, 0.76s CPU) on a fresh repository with no `refs/heads/tasks` branch even though `gittest.SeedLocalTasks(t, repo, config)` (`internal/gittest/gittest.go:71-92`) already accepts non-empty config strings. It also allocates an extra `t.TempDir()` and writes an identical `#!/bin/sh\nexit 99\n` `pi` stub script per test even though `workflowFixture.invokePi` injects `IO.Runner` and only needs an immutable executable on `PATH` for `exec.LookPath`.

## Fix Approach

- In `initFixtureRepo` (`internal/cli/command_fixture_test.go:35-54`), append the `user.name`, `user.email`, and `commit.gpgsign` entries directly to `.git/config` in a single file append instead of three sequential `repo.SetLocalConfig` calls (ensuring exact config equivalence and no stale cached config on the open `repo`).
- In `taskWorkflowFixtureWith` (`internal/cli/workflow_test.go:38-65`), replace the `if config != "" { commitTasksConfig(...) } else { gittest.SeedLocalTasks(t, repo, "") }` branch with `gittest.SeedLocalTasks(t, repo, config)`.
- Create the immutable `pi` stub directory once via `sync.Once` (or in `TestMain` with cleanup) rather than creating a fresh `t.TempDir()` and stub file per test, keeping tests isolated and parallel-safe per `docs/adrs/0011-test-suite-architecture-and-isolation.md`.

## Verification

- Run `go test -race -count=1 ./internal/cli`.
- Compare solo `go test -count=1 ./internal/cli` wall time before/after and run `bin/vet` and `bin/check-format`.

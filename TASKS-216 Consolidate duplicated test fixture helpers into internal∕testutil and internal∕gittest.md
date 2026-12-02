# TASKS-216: Consolidate duplicated test fixture helpers into internal/testutil and internal/gittest

Status: active

## Description

Substantial test fixture boilerplate is duplicated across `internal/git`, `internal/store`, `internal/cli`, and `cmd/tasks`, increasing maintenance cost and already causing cleanup drift:

- Identical index editing/staging helpers: `editIndex`/`stageIndexFile`/`resetIndexEntry` (`internal/store/local_fixture_test.go:15-58`) vs `fixtureEditIndex`/`stageFixtureFiles`/`fixtureRestoreFile` (`internal/cli/git_fixture_test.go:351-415`).
- Triplicated repo seeding and ref publishing: `seedMain` (`cmd/tasks/local_fixture_test.go:33`, `internal/cli/command_fixture_test.go:66`), `seedLocalTasks`/`seedLocalTaskHistory` (`cmd/tasks/local_fixture_test.go:57`, `internal/cli/local_fixture_test.go:10`, `internal/store/local_fixture_test.go:71`), and `publish`/`setRef` (`internal/git/native_test.go:80`, `internal/store/commit_test.go:36`, `internal/cli/command_fixture_test.go:147`).
- Duplicated Git CLI wrappers (`runStoreGit` in `internal/store/topics_test.go:18-24` vs `systemGit`/`systemGitEnv` in `internal/cli/git_fixture_test.go:21-43`) and file read/write wrappers (`writeFile`/`readFile` in `internal/git/inspect_test.go:19`, `mustWrite`/`mustRead` in `internal/store/commit_test.go:22-35`, `writeSafetyFile`/`uiBytes` in `internal/cli/command_fixture_test.go:181-194`).
- `filepath.EvalSymlinks(t.TempDir())` repeated 21 times across 7 files (`internal/cli/cleanup_destination_test.go`, `internal/git/worktrees_test.go`, `internal/cli/worktrees_test.go`, `internal/cli/cleanup_branches_test.go`, `command_fixture_test.go`, `command_listing_test.go`, `editor_test.go`).
- Ownership test hook `repositoryPathOwnedByCurrentUser` overridden inline 5 times across `internal/git/repository_format_safety_test.go` and `internal/git/config_cache_optimization_test.go`, with `repository_format_safety_test.go:393` omitting `defer`/`t.Cleanup`.

## Fix Approach

- Add `TempDir(t testing.TB) string` (returning `EvalSymlinks(t.TempDir())`), `WriteFile`, `ReadFile`, `RunGit`, and a dependency-free Git v3 index writer `WriteGitIndex` (modeled on `internal/git/sparse_test.go:19` using `[20]byte` OIDs so `internal/testutil` does not import `internal/git`) to `internal/testutil`.
- Extract `withUnownedPaths(t *testing.T, roots ...string)` using `t.Cleanup` in `internal/git/repository_format_safety_test.go` and replace all 5 inline `repositoryPathOwnedByCurrentUser` overrides.
- Extract shared `*git.Repository` fixture builders (`SeedBranch`, `SeedLocalTasks`, `PublishRef`, `EditIndex`, `StageFiles`, etc.) into a small test-only helper package `internal/gittest` consumed by `internal/store`, `internal/cli`, and `cmd/tasks`, removing duplicated local definitions.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.

# TASKS-240: Remove orphaned AddDetachedWorktree, PrimaryPaths, and HistoryPaths methods in internal/git

Status: active

## Description

From `TASKS-231` (findings #1, #4, and #5, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

Three exported `(*Repository)` methods in `internal/git/` have zero production callers after recent refactors:

1. `(*Repository).AddDetachedWorktree` (`internal/git/detached_worktree.go:30`) and the unreachable `actor == nil` branch in `addDetachedWorktree` (`internal/git/detached_worktree.go:63-75`): production exclusively calls `AddDetachedWorktreeWithCommitter` (`internal/cli/worktrees.go:477`); only `internal/git/detached_worktree_test.go` and two CLI test fixtures (`internal/cli/command_artifacts_test.go:30`, `internal/cli/git_fixture_test.go:202`) call `AddDetachedWorktree`.
2. `(*Repository).PrimaryPaths` (`internal/git/worktrees.go:83`): all production callers migrated to `PathsAndWorktrees()` plus `InspectCheckout(paths.CommonDir)` / `InspectCheckouts(...)`; only `internal/git/worktrees_test.go` and a doc comment at `internal/git/worktrees.go:15` reference it.
3. `(*Repository).HistoryPaths` (`internal/git/history_paths.go:674`): a 7-line sorting wrapper around `HistoryPathsUnsorted` (`internal/git/history_paths.go:685`), which is the sole method used in production (`internal/store/number.go:134`). Only `internal/git/inspect_test.go` and `internal/git/config_cache_optimization_test.go:530` call `HistoryPaths`.

## Fix Approach

- Remove `(*Repository).AddDetachedWorktree` and inline `addDetachedWorktree` into `AddDetachedWorktreeWithCommitter` without the `actor == nil` branch. Update `internal/cli/command_artifacts_test.go:30` and `internal/cli/git_fixture_test.go:202` to pass `gittest.Signature`, and migrate `internal/git/detached_worktree_test.go` to `AddDetachedWorktreeWithCommitter`.
- Remove `(*Repository).PrimaryPaths` (`internal/git/worktrees.go:81-96`), update the doc comment at `internal/git/worktrees.go:15`, and replace `PrimaryPaths` assertions in `internal/git/worktrees_test.go` with `InspectCheckout(paths.CommonDir)` / `PathsAndWorktrees()` coverage where not already covered.
- Remove `(*Repository).HistoryPaths` and the unused `"sort"` import in `internal/git/history_paths.go:665`, add a small local test helper in `internal/git/inspect_test.go` sorting `HistoryPathsUnsorted`, and update `internal/git/config_cache_optimization_test.go:530`.

## Verification

- Run `go test -race -count=1 ./internal/git ./internal/cli -run 'Test.*Worktree|Test.*Primary|Test.*History|Test.*ConfigCache|Test.*Artifact'`.
- Run `bin/vet` and `bin/check-format`.

# TASKS-244: Accelerate TreeChanges with raw-ODB prefix/suffix skipping and include Tree ID on git.CommitInfo

Status: active

## Description

From `TASKS-227` (finding #2, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

During `updated:` query evaluation (`TaskHistory.LastUpdates` / `LastUpdate`), `(*Repository).TreeChanges` (`internal/git/history.go:74`, called via `internal/store/history.go:447`) calls `C.git_tree_lookup` on both `before` and `after` trees on every commit edge, parsing every entry into libgit2 structs and comparing linearly even when only one ticket changed, and re-parsing every interior tree twice along a linear history. In CPU profiling of `BenchmarkTaskHistoryScaleBatched` (3,000 tickets, 240 commits; ~334 ms/op), `TreeChanges` -> `C.git_tree_lookup` accounted for 96.3% of `TaskHistory.LastUpdates` CPU time. Separately, `(*Repository).CommitInfo` (`internal/git/history.go:139`) opens each `git_commit` without returning `git_commit_tree_id`, causing `(*TaskHistory).rootTree` (`internal/store/history.go:533`) to open the same commit a second time via `(*Repository).RootTreeID` (`internal/git/history.go:55`).

## Fix Approach

- Implement `TreeChanges` in C over raw ODB tree buffers (`git_odb_read`) using 64-bit common-prefix and common-suffix skipping (reusing the proven approach in `internal/git/history_paths.go`), parsing only entries inside the differing window, returning early once changes exceed `limit`, and falling back to `git_tree_lookup` on malformed or non-tree objects.
- Add `Tree ID` (preserving shallow-boundary error semantics) to `git.CommitInfo` (`internal/git/history.go`) so `TaskHistory` (`internal/store/history.go:67,533`) caches both commit metadata and root tree ID from a single `git_commit_lookup`, removing redundant `RootTreeID` lookups along traversed commits.
- Add unit tests in `internal/git/` verifying raw-ODB `TreeChanges` parity with `git_tree_lookup` across additions, deletions, modifications, mode changes, identical trees, limit cutoffs, and corrupt/non-tree fallbacks.

## Verification

- Run `go test -race -count=1 ./internal/git ./internal/store -run 'Test.*History|Test.*TreeChange|Test.*CommitInfo'`.
- Run `go test -bench 'BenchmarkTaskHistory' -benchmem ./internal/store` before/after to confirm speedup.
- Run `bin/vet` and `bin/check-format`.

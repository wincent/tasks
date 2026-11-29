# TASKS-102: Batch TaskHistory.LastUpdates and avoid full root-tree re-hashing in HistoryPaths

Status: active

## Description

Split from TASKS-81.

Two medium-impact history-walking bottlenecks in `internal/store/` and `internal/git/`:

- **O(T * C) per-task history walks in `TaskHistory.LastUpdate`** (`internal/store/history.go:61-130`, `internal/cli/command_archive.go:90-103`, `internal/cli/command_listing.go:36-54`): Evaluating `updated:` queries over T tasks calls `history.LastUpdate(ctx, task.Number)` independently per task, walking backwards through up to C commits per task and issuing separate `Repository.HistoryRecord` cgo tree lookups for every task crossing any commit hitting `historyDeltaLimit = 128` (`delta.fallback == true`).
- **O(C * R) root-tree re-hashing in `HistoryPaths`** (`internal/store/number.go:114-146`, `internal/git/history_paths.go:248-310`): On every `tasks create`, `observedNumbers` calls `HistoryPaths(tips, "archive", 2)`. While `seen_subtrees` deduplicates unchanged archive subtrees, every commit on `tasks` has a new root tree OID, so `task_history_paths` (`history_paths.go:283-305`) iterates and hashes every root entry for every commit in history.

## Steps

1. Add a batched `LastUpdates(ctx context.Context, numbers []int)` frontier walk on `TaskHistory` (`internal/store/history.go`) that resolves all requested ticket numbers in a single backwards pass from `h.head` in O(C + changed entries), and wire `queryMatcher` callers (`internal/cli/command_listing.go`, `internal/cli/command_archive.go`) to pre-resolve needed timestamps in one batch.
2. Optimize `HistoryPaths` / `observedNumbers` (`internal/git/history_paths.go:248-310`, `internal/store/number.go:114-146`) by diffing each commit's root tree against its parent (or adding a targeted helper for maximum historical ticket number) so unchanged root entries are not re-hashed on every commit.
3. Verify parity with existing `history_test.go` and `native_history_test.go` tests (including merge commits, fallback commits >128 changes, and archived/unarchived tickets) and check `BenchmarkTaskHistoryScale`.
4. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).

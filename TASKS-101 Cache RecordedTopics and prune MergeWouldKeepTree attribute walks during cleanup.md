# TASKS-101: Cache RecordedTopics and prune MergeWouldKeepTree attribute walks during cleanup

Status: active

## Description

Split from TASKS-81.

Two medium-impact scaling bottlenecks during `tasks cleanup`:

- **Repeated full-store `RecordedTopics()` scans and repeated `checkouts()` opens in `tasks cleanup --apply`** (`internal/store/topics.go:13-58`, `internal/cli/command_cleanup.go:44-47,104-138,229-240,352,424,434`, `internal/cli/cleanup_branches.go:51-59`, `internal/cli/worktrees.go:40-77`): Because `cleanup --apply` leaves `preview = nil`, every removed worktree and branch calls `requireUnrecordedDestination` -> `store.Inspect` + `RecordedTopics()`, which reads every active and archived ticket twice (once from Git blobs at `HEAD` and once from the filesystem) and runs `Topic` + `hasMergeConflict` on all of them. Additionally, `cleanMergedBranch` and `cleanupIntegrated` call `checkouts(repo)` repeatedly per branch.
- **Full-repository tree walks (4x `git_attr_get` per file) in `MergeWouldKeepTree` (`checkCleanupMergeAttrs`)** (`internal/git/merge_integration.go:17-39,98-146`): Walks every file in both `ours` and `theirs` trees twice (`flags = 0` and `GIT_ATTR_CHECK_INDEX_ONLY`) with `malloc`/`snprintf`/`free` per file even for files whose OIDs are identical across `base`, `ours`, and `theirs`.

## Steps

1. Optimize `RecordedTopics()` (`internal/store/topics.go:13-58`) by inspecting `Status(true)` so clean committed ticket files are read only once (from committed blobs) and filesystem copies are read only for modified or untracked ticket paths.
2. In `tasks cleanup --apply`, cache the committed-tree portion of `RecordedTopics()` keyed by the pinned `store.Branch` OID (re-checking only dirty working-tree files per item) and hoist/reuse `checkouts(repo)` / destination lookups where safe without breaking concurrent mutation safety.
3. In `checkCleanupMergeAttrs` (`internal/git/merge_integration.go:17-39,98-146`), restrict `merge` attribute checks to paths whose OID or mode differs from `base` in `ours` or `theirs` (via `git_diff_tree_to_tree` or an OID-pruned tree walk) and reuse a C scratch buffer instead of `malloc`/`free` per file.
4. Add/verify tests ensuring modified working-tree ticket topics, newly recorded topics during cleanup, and custom `merge` attributes on changed files are still detected accurately.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).

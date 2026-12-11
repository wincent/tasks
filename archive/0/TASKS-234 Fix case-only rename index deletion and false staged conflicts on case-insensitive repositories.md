# TASKS-234: Fix case-only rename index deletion and false staged conflicts on case-insensitive repositories

Status: merged

## Description

From `TASKS-229` (finding #1, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

Every non-fast-forward `tasks merge` (`(*Repository).MergeCleanIntoIndex` at `internal/git/merge.go:80-105`) and every sparse `Checkout` (`checkoutPreservingSparse` at `internal/git/sparse.go:931-958`) routes through `task_sparse_walk` (`internal/git/sparse.go:214-226`), `sparseCheckClean` (`internal/git/sparse.go:558-593`), and `applySparseIndex` (`internal/git/sparse.go:907-929`). When `core.ignoreCase = true` (default on macOS APFS), the on-disk index `current` has `GIT_INDEX_CAPABILITY_IGNORE_CASE` set while in-memory trees/indexes `before` and `after` are case-sensitive, causing two high-severity defects:

1. **Silent deletion or broken merge on content-unchanged case-only rename (`foo.txt` -> `Foo.txt`)**: `task_sparse_walk` emits `plan.updates` in case-sensitive `strcmp` order, placing `"Foo.txt"` (add) before `"foo.txt"` (delete). `applySparseIndex` first replaces `"foo.txt"` with `"Foo.txt"` via `task_sparse_update`, then calls `git_index_remove_bypath(current, "foo.txt")` which case-insensitively matches and removes `"Foo.txt"` from `current`. For sparse-omitted or ignored files, `tasks merge` silently commits a merge that deletes the renamed file; for materialized files, `buildMerge` fails a clean merge with `"worktree is dirty"`.
2. **False staged-changes conflict on case-only rename with content edits (`foo.txt` [B1] -> `Foo.txt` [B2])**: In `task_sparse_walk` (`internal/git/sparse.go:214-220`), `git_index_get_bypath(current, "Foo.txt", 0)` returns `current["foo.txt"]` (B1) case-insensitively and passes that mismatched entry to `task_sparse_diff_visit` with `old = NULL, next = B2`, falsely triggering `staged_conflict` and aborting the clean merge or checkout.

## Fix Approach

- In `applySparseIndex` (`internal/git/sparse.go:907-929`), apply all deletions (`next == nil`) before additions/updates (`next != nil`), and guard each deletion by verifying an exact-case match (`git_index_get_bypath` + `strcmp(entry->path, p) == 0`, or removing by exact entry position) so deleting an old casing can never remove a newly added casing.
- In `task_sparse_walk` (`internal/git/sparse.go:214-220`), require `entry && strcmp(entry->path, path) == 0` before passing `entry` to `task_sparse_diff_visit` (treating case-differing entries as `NULL`).
- Update `sparseCheckClean` (`internal/git/sparse.go:558-593`) so an on-disk file on a case-insensitive filesystem that aliases a tracked `before` entry being removed/renamed in the same diff is verified against that tracked entry rather than rejected as untracked.
- Add regression tests in `internal/git/merge_test.go` and `internal/git/sparse_test.go` covering both content-unchanged and content-modified case-only renames (`foo.txt` -> `Foo.txt` and `Foo.txt` -> `foo.txt`) under `core.ignoreCase = true` for both materialized and sparse-omitted paths.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*Merge|Test.*Sparse|Test.*Checkout'`.
- Run `go test -race -count=1 ./internal/cli -run 'Test.*Merge'`.
- Run `bin/vet` and `bin/check-format`.

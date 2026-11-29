# TASKS-103: Replace full-index Go loops in MergeCleanIntoIndex with single-pass C sparse merge walk

Status: active

## Description

Split from TASKS-81.

`MergeCleanIntoIndex` (`internal/git/merge.go:81-109`) unconditionally runs the full sparse-planning pipeline on every non-fast-forward merge, including in ordinary non-sparse repositories:

- `sparseIndexPaths` (`internal/git/sparse.go:174-187`) is called three times per merge (`sparse_merge.go:148`, `sparse.go:299`, `sparse.go:353`), converting all N index paths to Go strings, deduplicating in a map, sorting all N strings, and looping over all N paths with `C.CString` + 1-4 `C.git_index_get_bypath` binary searches + `C.free`.
- `copySparseIndex` (`sparse.go:374-405`) is called twice (`merge.go:101`, `sparse.go:389`), crossing cgo 3 times per entry for all N entries.
- `checkoutPreservingSparse` (`sparse.go:458-463`) scans the entire index without breaking early when `adapt` is already true.
- Additionally, multiple hot loops across `internal/git/` evaluate `C.git_index_entrycount`, `C.git_tree_entrycount`, `C.git_status_list_entrycount`, or `C.git_diff_num_deltas` inside the `for` condition or call `C.GoString(C.git_repository_workdir(repo))` inside per-entry loops (`inspect.go:187,373,441,454`, `index.go:63`, `operation_safety.go:167,250,286`, `sparse.go:161,177,316,357,379,459`), and `IndexEntries` does not preallocate its result slice.

## Steps

1. Implement a single sorted merge-walk in C across `(before, after, current)` libgit2 indexes to emit only changed or transitioned paths with zero Go allocations for unchanged entries, folding the staged-change check from `internal/git/sparse_merge.go:148-165` into the same pass.
2. Scan `git_index_get_byindex` directly in C inside `withSparseMergeFlags` (`internal/git/sparse.go:344-372`), checking `GIT_INDEX_ENTRY_SKIP_WORKTREE` first so non-sparse repositories perform zero Go allocations.
3. Move `copySparseIndex` into C (skipping the second copy in `applySparseIndex` when no updates are omitted) and short-circuit the `adapt` loop in `checkoutPreservingSparse` (`sparse.go:458-463`).
4. Hoist loop-invariant cgo counts (`entrycount`/`num_deltas`) and `workdir` strings outside loops across `internal/git/` (`inspect.go`, `index.go`, `operation_safety.go`, `sparse.go`), and preallocate slices (such as `IndexEntries`) to their known capacity.
5. Verify all sparse-merge, sparse-transition, and merge tests pass cleanly with zero behavioral regressions.
6. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).

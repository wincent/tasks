# TASKS-200: Harden internal/git cgo slice bounds checks and tree-walk recursion depth

Status: merged

## Description

Two ADR-0008 cgo safety invariants have narrow gaps in `internal/git`:

1. `Repository.HistoryPathsUnsorted` (`internal/git/history_paths.go:727-729`), `planSparseIndexWithDiff` (`internal/git/sparse.go:752,756`), and `withSparseMergeFlags` (`internal/git/sparse.go:811-813`) cast `C.size_t` counts/lengths directly to Go `int` for `unsafe.Slice`/`unsafe.String` without routing through `copyNativeBytes`, checking `<= C.size_t(math.MaxInt)`, or checking non-nil pointers when count > 0.
2. `task_walk_changed_merge_attrs` (`internal/git/merge_integration.go:67-135`, invoked by `MergeWouldKeepTree` / `BranchMergeWouldKeepTree` during `tasks cleanup`) recurses on the C OS thread stack without a depth cap (unlike `task_history_visit_subtree` in `internal/git/history_paths.go:479`), risking a `SIGSEGV` stack overflow on deeply nested Git trees.

## Fix Approach

- In `internal/git/history_paths.go` (`HistoryPathsUnsorted`), copy `outData` via `copyNativeBytes(unsafe.Pointer(outData), uint64(outLen), "historical paths")` and validate `outCount <= C.size_t(math.MaxInt)` (and non-nil pointers when count > 0).
- In `internal/git/sparse.go` (`planSparseIndexWithDiff`, `withSparseMergeFlags`), validate `diff.count`, `item.path_len`, and `candidates.count` against `C.size_t(math.MaxInt)` and non-nil pointers before constructing `unsafe.Slice`/`unsafe.String`.
- In `internal/git/merge_integration.go` (`task_walk_changed_merge_attrs`), enforce an explicit maximum tree depth (e.g. matching Git's `max_allowed_tree_depth` or `task_history_visit_subtree`'s cap) and fail closed with a clear error when exceeded, or replace recursion with an explicit heap-allocated stack.
- Add unit tests covering the depth cap in `internal/git/`.

## Verification

- Run `go test -race ./internal/git -run 'Test.*History|Test.*Sparse|Test.*Merge'`.
- Run `bin/vet` and `bin/check-format`.

# TASKS-223: Harden remaining internal/git unsafe.Slice cgo boundary sites

Status: active

## Description

Following TASKS-200 (`5897dce`), three sibling `unsafe.Slice` sites in `internal/git` still cast `C.size_t` counts directly to Go `int` without validating bounds or nil pointers via `nativeSliceCount`:

- `internal/git/inspect.go:654-658` (`Repository.MergeBases`): passes `int(ids.count)` directly to `make([]ID, 0, int(ids.count))` and `unsafe.Slice(ids.ids, int(ids.count))`.
- `internal/git/remote.go:20` (`Repository.Remotes`): passes `int(list.count)` directly to `unsafe.Slice(list.strings, int(list.count))` and calls `C.GoString(name)` without checking for nil string elements.
- `internal/git/worktrees.go:31` (`readWorktrees`): passes `int(names.count)` directly to `unsafe.Slice(names.strings, int(names.count))` without checking for nil string elements before `C.git_worktree_lookup`.

Additionally, `internal/git/index.go:363-372` (`indexEntries`) and `internal/git/inspect.go:690-699` (`treeEntries`) perform inline `math.MaxInt` and nil checks that can optionally reuse `nativeSliceCount` for consistency.

## Fix Approach

- Validate `ids.count`/`ids.ids` in `Repository.MergeBases` (`internal/git/inspect.go`), `list.count`/`list.strings` in `Repository.Remotes` (`internal/git/remote.go`), and `names.count`/`names.strings` in `readWorktrees` (`internal/git/worktrees.go`) using `nativeSliceCount`.
- Reject nil `*C.char` elements before calling `C.GoString` or `C.git_worktree_lookup` in `Remotes` and `readWorktrees` (matching `withSparseMergeFlags` in `internal/git/sparse.go`).
- Optionally simplify the existing inline bounds/nil checks in `indexEntries` (`internal/git/index.go`) and `treeEntries` (`internal/git/inspect.go`) to call `nativeSliceCount`.
- Add unit tests covering the new helper/decoder bounds and nil-element guards (similar to `TestNativeSliceAndStringBounds` / `TestHistoryPathsDecodeBounds` in `internal/git/native_test.go`).

## Verification

- Run `go test -race -count=1 ./internal/git`.
- Run `bin/vet` and `bin/check-format`.

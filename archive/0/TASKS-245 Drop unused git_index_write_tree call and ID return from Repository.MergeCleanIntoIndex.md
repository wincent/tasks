# TASKS-245: Drop unused git_index_write_tree call and ID return from Repository.MergeCleanIntoIndex

Status: merged

## Description

From `TASKS-227` (finding #3, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

At the end of `(*Repository).MergeCleanIntoIndex` (`internal/git/merge.go:50,116`), `C.git_index_write_tree(&result, index)` hashes and writes the full merged tree across all index entries (72.5% of `MergeCleanIntoIndex` CPU time in `BenchmarkMergeCleanIntoIndexNonSparse/case-sensitive`). Its sole production caller `buildMerge` (`internal/cli/merge.go:423,450`) discards the returned tree ID (`if _, err := merge.MergeCleanIntoIndex(source.Head.ID); err != nil`) and then calls `merge.IndexTree()` (`internal/git/merge.go:127,145`) after running merge hooks, hashing and writing the full tree twice on every non-fast-forward `tasks merge`.

## Fix Approach

- Change `(*Repository).MergeCleanIntoIndex` (`internal/git/merge.go:50-120`) to return only `error`, removing the redundant `C.git_index_write_tree` call at the end (`applySparseIndex` already writes the validated conflict-free index to disk and `buildMerge` computes the final tree via `IndexTree()`).
- Update the sole production caller in `internal/cli/merge.go:423`.
- Update the four unit tests (and any benchmarks) in `internal/git/` that inspect the merged tree ID to call `IndexTree()` explicitly.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*Merge'`.
- Run `go test -race -count=1 ./internal/cli -run 'Test.*Merge'`.
- Run `go test -bench 'BenchmarkMergeCleanIntoIndex' -benchmem ./internal/git` to confirm improvement, plus `bin/vet` and `bin/check-format`.

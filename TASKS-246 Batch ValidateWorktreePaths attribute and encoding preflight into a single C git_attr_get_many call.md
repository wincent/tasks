# TASKS-246: Batch ValidateWorktreePaths attribute and encoding preflight into a single C git_attr_get_many call

Status: merged

## Description

From `TASKS-227` (finding #4, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled after `TASKS-241` cleans `internal/git/operation_safety.go` and `internal/git/encoding.go`.

For N paths, `(*Repository).ValidateWorktreePaths` (`internal/git/operation_safety.go:365`, calling `validateOperationPathsNoFlush`/`validateOperationPaths` at lines `110,120` and `validateWorktreeContentWithOptions` at line `293`) loops in Go calling `operationAttribute(repo, path, "filter", false)` (`C.task_attribute` -> `git_attr_get` + two `CString`/`free` pairs per path), runs `os.Lstat` on every path, and then loops again calling `validateEncodingWorktree` (`C.task_encoding_prepare` -> a second `git_attr_get` for `"working-tree-encoding"`). In `BenchmarkNativeEncodingPreflightSkipsUnattributedReads` (200 files), `worktree-preflight` took 12.99 ms/op and 2,521 allocs/op (7.8x slower and 12.4x more allocations than single-crossing `index-preflight`), with 91% of CPU spent in `_Cfunc_task_attribute` and `_Cfunc_task_encoding_prepare`.

## Fix Approach

- Add a single-crossing C batch helper in `internal/git/encoding.go` (reusing `task_preflight_check_literal_path` and `task_check_external_filter`) that flushes attributes once, queries `{"filter", "working-tree-encoding"}` with `git_attr_get_many` once per unique path, validates external clean/process drivers in C, and returns only indices whose `working-tree-encoding` is non-passthrough.
- Update `ValidateWorktreePaths` / `validateWorktreeContentWithOptions` in `internal/git/operation_safety.go` to invoke the batched C helper so Go performs `os.Lstat` and file validation only on attributed files, preserving exact symlink, FIFO, directory-skip, and fail-closed error behavior.
- Ensure existing encoding, filter, and operation-safety tests pass and verify `BenchmarkNativeEncodingPreflightSkipsUnattributedReads` shows substantial latency and allocation reductions.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*Encoding|Test.*OperationSafety|Test.*Worktree|Test.*Filter'`.
- Run `go test -race -count=1 ./internal/store -run 'Test.*CheckClean|Test.*Commit'`.
- Run `go test -bench 'BenchmarkNativeEncodingPreflight' -benchmem ./internal/git` plus `bin/vet` and `bin/check-format`.

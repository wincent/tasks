# TASKS-180: Hoist attribute flushes and config snapshots out of sparseCheckClean and remove duplicate validation

Status: active

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 5).

### Problem

Every non-fast-forward `tasks merge` executes `Repository.MergeCleanIntoIndex` (`internal/git/merge.go:81-108`) -> `planSparseIndexWithDiff` (`internal/git/sparse.go:671-718`), even in ordinary non-sparse repositories. Inside `planSparseIndexWithDiff`'s per-file loop over every changed file (`sparse.go:675-700`), `sparseCheckClean` (`sparse.go:507-609`):

- Calls `validateWorktreeContent(repo, []string{path})` per file (`sparse.go:549`), executing `C.git_attr_cache_flush(repo)` (`internal/git/operation_safety.go:71`) on every single changed file.
- Calls `configuredBool(repo, "core.filemode", true)` per file (`sparse.go:587`), creating and freeing a `git_repository_config_snapshot` per file.
- Reads each file via un-preallocated `io.ReadAll(file)` (`sparse.go:559`) and copies cleaned native `git_buf` bytes to Go via `copyNativeBytes` (`sparse.go:582`) only to pass them straight back to `C.git_odb_hash` (`sparse.go:602`).
- Immediately after the loop, `planSparseIndexWithDiff` (`sparse.go:702`) calls `validateWorktreeContent(repo, plan.selected)` a second time across all selected files, flushing the attribute cache and re-validating every path again.

### Fix Approach

- Flush libgit2's attribute cache once and read `core.filemode` once before the `diff.items` loop in `planSparseIndexWithDiff`.
- Preallocate the file read buffer using `info.Size()+1` in `sparseCheckClean`, and hash `output.ptr`/`output.size` directly with `C.git_odb_hash` in C before disposing `output` (avoiding the transient Go copy).
- Validate clean filter/encoding attributes once per path instead of validating both inside `sparseCheckClean` and again at line 702 (avoiding redundant `git_attr_cache_flush` and re-checks for already-validated paths while keeping validation for any remaining `plan.selected` paths).

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Sparse|Test.*Merge|Test.*Encoding|Test.*Filter'`

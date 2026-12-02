# TASKS-190: Parallelize non-env internal git tests and trim filler files in TestSparseMergeWalkCaseSensitivityAndStagedChecks

Status: merged

## Description

Split from TASKS-170 (Test suite quality audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Findings 7 and 8).

### Problem

1. `TestNativeMergeNeverInterferesWithRerere` (`internal/git/rerere_noninterference_test.go:14-49`, `0.18s-0.19s` uncontended / `0.62s-0.77s` loaded) runs all 6 modes sequentially even though only `"injected"` (lines 41-49) calls `t.Setenv("GIT_CONFIG_PARAMETERS", ...)`. Similarly, `TestExternalProcessCannotPublishLockedReference` (`internal/git/native_test.go:633-679`) passes env via `command.Env` without mutating parent env or package globals, yet omits `t.Parallel()`.
2. `setupMixed` in `TestSparseMergeWalkCaseSensitivityAndStagedChecks` (`internal/git/sparse_transitions_test.go:202-235`) creates 40 static filler files (`dir/file-00.txt` .. `dir/file-39.txt`) in every one of its 12 subtests (480 extra blobs/worktree files/index entries, `4.43` CPU-seconds total and extra hold time on `mergeDriverRegistry.Lock()`), even though `task_sparse_walk` (`internal/git/sparse.go:154-275`) has no entry-count threshold.

### Fix Approach

- Split the `"injected"` mode of `TestNativeMergeNeverInterferesWithRerere` (`internal/git/rerere_noninterference_test.go`) into a dedicated sequential test and mark the remaining 5 modes (and their parent test) `t.Parallel()`.
- Add `t.Parallel()` to `TestExternalProcessCannotPublishLockedReference` (`internal/git/native_test.go:633`).
- Reduce the static filler loop in `setupMixed` (`internal/git/sparse_transitions_test.go:220`) from `40` to `3` files, preserving multi-entry subdirectory walk coverage while eliminating ~440 unnecessary blob writes and worktree checkouts.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race -v -count=1 ./internal/git -run 'TestNativeMergeNeverInterferesWithRerere|TestExternalProcessCannotPublishLockedReference|TestSparseMergeWalkCaseSensitivityAndStagedChecks'`
- `go test -count=1 ./internal/git`

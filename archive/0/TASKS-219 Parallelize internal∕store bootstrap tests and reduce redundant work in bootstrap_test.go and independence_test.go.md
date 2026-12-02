# TASKS-219: Parallelize internal/store bootstrap tests and reduce redundant work in bootstrap_test.go and independence_test.go

Status: merged

## Description

Three concrete inefficiencies exist in `internal/store` tests:

1. `internal/store/bootstrap_test.go:50,75` (`TestBootstrapExplicitLocalHistory`, `0.10s` -- slowest sequential test in `internal/store`) and `internal/store/signatures_test.go:46` (`TestMetadataRemainsUnsignedWithSigningPolicy`) call `t.Setenv("PATH", "/nonexistent")` even though `internal/store` has zero `os/exec` imports in production code and OS-level exec denial is already tested in `cmd/tasks/denial_test.go`. This dead `t.Setenv` blocks `t.Parallel()` on `TestBootstrapExplicitLocalHistory`.
2. `internal/store/independence_test.go:240-301` (`TestHistoryIndependenceCacheConcurrent`, `1.38s` full / `0.36s` standalone -- slowest test in `internal/store`) runs 8 goroutines x 24 commits x 2 `cache.check` calls = 384 checks, including 192 identical uncacheable `related` commit checks serialized on one `*git.Repository` mutex through cgo `MergeBases`.
3. `internal/store/bootstrap_test.go:298-347` (`TestIgnoreCheckoutAtRejectsSymlinkFIFOAndDirectory`) runs a 4-way non-regular-file matrix that always fails at `regularContents` (`bootstrap.go:82`, already exhaustively tested in `internal/state/state_test.go:625` and `internal/store/commit_test.go:469`) before ever reaching `openRegularAppend` (already tested at `bootstrap_test.go:349-432`).

## Fix Approach

- Remove the dead `t.Setenv("PATH", "/nonexistent")` calls in `internal/store/bootstrap_test.go:75` and `internal/store/signatures_test.go:46` and add `t.Parallel()` to `TestBootstrapExplicitLocalHistory`.
- In `TestHistoryIndependenceCacheConcurrent` (`internal/store/independence_test.go:240-301`), reduce to 4 goroutines x 12 orphans (`bound = 8` still forces continuous cache eviction) and check `related` periodically (e.g. every 4th iteration) instead of 192 redundant uncached walks.
- In `TestIgnoreCheckoutAtRejectsSymlinkFIFOAndDirectory` (`internal/store/bootstrap_test.go:298-347`), trim to 1 representative non-regular exclude-file case plus an `info/` directory symlink case covering `bootstrap.go:78`, relying on `TestOpenRegularAppendRejectsSymlinkFIFOAndDirectory` and `TestRegularContentsRejectsSymlinkFIFOAndDirectory` for the full 4-way matrix.

## Verification

- Run `go test -count=1 -race ./internal/store`.
- Run `bin/vet` and `bin/check-format`.

# TASKS-259: Remove newly dead sparse checkout filtering, inspectRepositoryFormat wrapper, and ADR-0012 symbol drift

Status: merged

## Description

Follow-up from the final review of `6468cbf..82316d5` (`HEAD` `82316d54171a29d4f48d1d95fcf8a94a00b4ffa8`, Low severity). Run after `TASKS-258` because both modify `internal/git/sparse.go`.

1. **Dead sparse filtering in `validateCheckoutOperation`**: After commit `4193c8e` moved `validateCheckoutOperation` (`internal/git/operation_safety.go:231-275`) into the `ordinary` callback of `checkoutPreservingSparse` (`internal/git/merge.go:196`), it only executes when `!policy.enabled && C.task_index_has_sparse_flags(current) == 0`. `validateCheckoutOperation` is the sole caller of `sparseCheckoutPaths`, `sparseOperationPaths`, and `sparseOmitted` (`internal/git/sparse.go:531-589`), making the `if policy.enabled` matcher loop unreachable dead code and performing unnecessary per-path `os.Lstat` and cgo `task_index_get_exact` lookups on ordinary checkouts.
2. **Test-only wrapper `inspectRepositoryFormat`**: After commit `903d656` extracted `inspectResolvedRepositoryFormat` (`internal/git/repository_format_safety.go:312-321`), `inspectRepositoryFormat` has zero production callers (only the test helper `validateRepositoryFormat` in `internal/git/repository_format_safety_test.go:17` calls it).
3. **Minor ADR-0012 symbol drift**: `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md:28` still lists `HistoryPaths` in the pure-ODB operations inventory after commit `2feda9a` removed `HistoryPaths` in favor of `HistoryPathsUnsorted`.

## Fix Approach

- Simplify `validateCheckoutOperation` (`internal/git/operation_safety.go:231-275`) to operate directly on `changedOperationPaths(repo, base, target)` (dropping unused `policy` / `current` parameters if no longer needed) and delete `sparseCheckoutPaths`, `sparseOperationPaths`, and `sparseOmitted` (`internal/git/sparse.go:531-589`).
- Remove `inspectRepositoryFormat` from `internal/git/repository_format_safety.go:312-321` and inline its symlink-resolution step into `validateRepositoryFormat` in `internal/git/repository_format_safety_test.go:17` (calling `inspectResolvedRepositoryFormat`).
- Update `HistoryPaths` to `HistoryPathsUnsorted` in `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md:28`.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*Sparse|Test.*Checkout|Test.*OperationSafety|Test.*Format'`.
- Run `bin/vet` and `bin/check-format`.

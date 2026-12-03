# TASKS-248: Deduplicate sparse Checkout preflight and optimize sparsePatterns.includes with reverse scan and directory memoization

Status: blocked

## Description

From `TASKS-227` (finding #6, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled after `TASKS-234` (`internal/git/sparse.go`) and `TASKS-245` (`internal/git/merge.go`).

When `core.sparseCheckout` is enabled or sparse index flags are present (`adapt == true`), `(*Repository).Checkout` (`internal/git/merge.go:181,210-215`) calls `validateCheckoutOperation` (`internal/git/operation_safety.go:231`, which diffs `base`->`target`, scans the entire index with `policy.patterns.includes`, loads `target` into a temporary index via `git_index_read_tree`, and validates clean/smudge filters and encodings) and then immediately calls `checkoutPreservingSparse` -> `planSparseIndexWithDiff` (`internal/git/sparse.go:725,931`, which loads `target` into another temporary index via `git_index_read_tree`, re-scans the entire index with `policy.patterns.includes`, and re-validates clean/smudge filters, encodings, and index blobs). Separately, `sparsePatterns.includes` (`internal/git/sparse_patterns.go:136`) scans all rules forward and re-evaluates every ancestor directory prefix on every sibling file during sorted index walks.

## Fix Approach

- Move `validateCheckoutOperation` into the non-sparse `ordinary` callback inside `checkoutPreservingSparse` (`internal/git/merge.go`, `internal/git/sparse.go`), verifying that `planSparseIndexWithDiff` covers every clean/smudge filter and `working-tree-encoding` check required for sparse checkouts (preserving fail-closed parity and exact error semantics).
- In `sparsePatterns.includes` (`internal/git/sparse_patterns.go:136`), scan rules in reverse order at each path level and break on the first match (matching Git's last-matching-rule semantics without scanning earlier shadowed rules).
- Memoize parent-directory inclusion decisions across the sorted index walks in `planSparseIndexWithDiff` (`internal/git/sparse.go:725`) and `sparseCheckoutPaths` (`internal/git/sparse.go:506`).
- Verify parity on complex negated/cone/non-cone sparse patterns with existing and targeted unit tests.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*Sparse|Test.*Checkout|Test.*OperationSafety'`.
- Run `go test -bench 'BenchmarkCheckoutSparse|BenchmarkSparsePatternsIncludes' -benchmem ./internal/git` before/after to confirm gains.
- Run `bin/vet` and `bin/check-format`.

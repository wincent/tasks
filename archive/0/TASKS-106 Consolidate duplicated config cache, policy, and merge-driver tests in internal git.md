# TASKS-106: Consolidate duplicated config cache, policy, and merge-driver tests in internal git

Status: merged

## Description

Split from TASKS-82.

`internal/git/` has heavy test duplication and migration-era file fragmentation across its 13 `config_*_test.go` files and related test files:

- **Duplicated parse-cache and effective-cache invalidation/eviction/concurrency tests** (`config_parse_cache_test.go:30-176,472-510,569-647`, `config_shared_parse_test.go:78-351`, `config_cache_optimization_test.go:71-175`, `config_include_policy_regression_test.go:150-175`): The same file-identity and invalidation matrix is tested 3-4 times across handle-local, shared-pool, and effective-cache suites, alongside duplicated bounds/eviction and concurrent borrow/mutation tests.
- **Overlapping wildmatch, policy, depth/cycle, `onbranch`, HEAD, and merge-driver tests** (`config_context_test.go:5-24`, `config_context_regression_test.go:83-129`, `config_cache_optimization_test.go:372-433`, `config_ownership_policy_test.go:208-237`, `config_command_condition_test.go:11-89,216-268`, `config_condition_snapshot_test.go:42-93`, `config_closure_regression_test.go:97-168`, `discovery_policy_test.go:114-122`, `operation_safety_test.go:94-138`, `merge_preflight_quarantine_test.go:159-205`, `inspect_test.go:57-150`).
- **Tiny and migration-era files** (`config_context_test.go` at 24 lines, `encoding_bom_test.go` at 78 lines, `parity_test.go` at 49 lines, and 13 fragmented `config_*_test.go` files).

## Steps

1. Parameterize the parse-cache suite over `handle-local` and `shared-pool` modes in one file, removing duplicated invalidation, bounds/eviction, and concurrency test bodies, and keep `config_cache_optimization_test.go` focused strictly on effective-config assembly and cache hits/misses.
2. Consolidate the three `configurationWildmatch` case tables into one test; merge `TestCommandProtectedAndRepositoryConditionalContextsRemainDistinct` into `TestCommandConditionalsDoNotEnterProtectedPolicy`; fold the cyclic chain case of `TestCommandIncludeCapturedDepthAndCycle` into `TestCommandIncludeNativeDepthBoundary`; deduplicate `onbranch` inactive-target checks; and drop duplicate `clean-content-merge` and `one-sided` cases from `TestNativeExternalMergeDriverOnlyRejectsRequiredOperation`.
3. Merge tiny/migration-named files in `internal/git/` (`encoding_bom_test.go` into `encoding_test.go`, `parity_test.go` into the appropriate native/inspect topic file, and tiny `config_*_test.go` files into cohesive topic files) without losing any unique test case.
4. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).

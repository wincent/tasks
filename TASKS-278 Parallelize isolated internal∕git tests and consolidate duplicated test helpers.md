# TASKS-278: Parallelize isolated internal/git tests and consolidate duplicated test helpers

Status: merged

## Description

Split from `TASKS-269` (Finding 2a zero-production-change parallelization and the `internal/git` + `internal/config` portions of Finding 6).

## Problem

Several tests in `internal/git` run sequentially without needing process-global state, and four local test helpers duplicate existing `internal/testutil` / `internal/git` primitives:

1. `internal/git/detached_worktree_test.go:192,245`: `TestDetachedWorktreePreservesCollisions` calls `detachedActors(t)` (`t.Setenv` x6) in all 4 subtests even though `AddDetachedWorktreeWithCommitter` (`internal/git/detached_worktree.go:31`) uses its explicit `committer Signature` and never reads `GIT_AUTHOR_*`/`GIT_COMMITTER_*`; `TestAddDetachedWorktreeWithCommitter` only calls `clearSignatureEnvironment(t)`, duplicating `testutil.RunWithIsolatedHome` in `internal/git/main_test.go`.
2. `internal/git/inspect_checkout_test.go:499` (`TestInspectCheckoutEnforcesFormatAndSymlinkSafety`): runs 9 fully isolated format/symlink subtests sequentially behind two global-state subtests (`post-open-gitdir-mismatch` at line 688 and `disallowed-environment-override` at line 727).
3. `internal/git/config_include_policy_test.go:860` (`TestConfigurationParseRejectsNULBytes`): runs 8 isolated `local-config/*`, `local-include/*`, and `post-open-refresh` subtests sequentially behind sibling global-state subtests (`direct-parsers` and `command-include/*`).
4. Duplicate helpers: `internal/git/inspect_checkout_test.go:330` (`withFakeUnowned`) duplicates `withUnownedPaths` (`internal/git/repository_format_safety_test.go:28`); `internal/git/merge_test.go:454` (`assertExactDiskPath`) reimplements per-component directory checks already provided by `testutil.HasLiteralEntry`; and `internal/config/config_test.go:866-877` manually checks `os.Geteuid() == 0` + `os.Chmod(cfgPath, 0000)` instead of `testutil.RequireUnreadableFile(t, cfgPath)` (which also probes readability for non-root `CAP_DAC_OVERRIDE` environments).

## Approach

- Remove dead `detachedActors(t)` and redundant `clearSignatureEnvironment(t)` calls in `internal/git/detached_worktree_test.go` and mark both tests (and their subtests) `t.Parallel()`.
- Split the global-state subtests out of `TestInspectCheckoutEnforcesFormatAndSymlinkSafety` (`internal/git/inspect_checkout_test.go`) and `TestConfigurationParseRejectsNULBytes` (`internal/git/config_include_policy_test.go`) so all isolated subtests call `t.Parallel()`.
- Consolidate `withFakeUnowned` in `internal/git/inspect_checkout_test.go` with `withUnownedPaths` (or a single shared helper in `internal/git`), delegate `assertExactDiskPath`'s per-component check in `internal/git/merge_test.go:454` to `testutil.HasLiteralEntry`, and replace `internal/config/config_test.go:866-877` with `testutil.RequireUnreadableFile(t, cfgPath)`.
- Keep all changes strictly in `*_test.go` files (no production code changes).

## Verification

- `go test -count=1 ./internal/git ./internal/config`
- `bin/vet`
- `bin/check-format`

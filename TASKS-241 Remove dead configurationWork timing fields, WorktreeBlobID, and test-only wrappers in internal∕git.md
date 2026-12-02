# TASKS-241: Remove dead configurationWork timing fields, WorktreeBlobID, and test-only wrappers in internal/git

Status: active

## Description

From `TASKS-231` (findings #6, #8, and #9, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled ahead of `ValidateWorktreePaths` and repo-open optimizations touching these same files.

1. **Unread `configurationWork` timing fields**: `captureTime`, `evaluationTime`, and `assemblyTime` (`internal/git/config_work.go:11`) are never read anywhere in production, tests, or benchmarks, yet cause four files (`config_work.go`, `config_include_policy.go:318-319,384-385`, `config_hasconfig.go:106-107`, `config_environment.go:1107-1108`) to import `"time"` and run `time.Now()` / `time.Since` blocks.
2. **Orphaned `(*Repository).WorktreeBlobID`**: `internal/git/operation_safety.go:495` is a 7-line wrapper around `WorktreeBlobIDs` with zero production callers (only four calls in `internal/git/operation_safety_test.go:198,208,296,314`).
3. **Unexported test-only wrappers in production files**: Pure-Go wrappers `prepareEnvironmentConfiguration` (`internal/git/config_environment.go:421`) and `validateRepositoryFormat` (`internal/git/repository_format_safety.go:320`) have no production callers; cgo-backed wrappers `(*Repository).changedOperationPaths` (`internal/git/operation_safety.go:212`), `(*Repository).validateEncodingWorktreePath` (`internal/git/encoding.go:1059`), and `checkPreflightLiteralPath` (`internal/git/encoding.go:1201`) are called only by `operation_safety_test.go:423`, `encoding_test.go:537`, and `worktree_config_test.go:214` respectively.

## Fix Approach

- Remove `captureTime`, `evaluationTime`, and `assemblyTime` from `configurationWork` (`internal/git/config_work.go:11`), delete the four timing blocks in `config_include_policy.go`, `config_hasconfig.go`, and `config_environment.go`, and drop the four resulting unused `"time"` imports.
- Remove `(*Repository).WorktreeBlobID` (`internal/git/operation_safety.go:494-501`) and replace its four calls in `internal/git/operation_safety_test.go` with a local test helper calling `WorktreeBlobIDs`.
- Move `prepareEnvironmentConfiguration` and `validateRepositoryFormat` into `internal/git/*_test.go` helpers (or call `prepareEnvironmentConfigurationWithPreOpen(nil)` / `inspectRepositoryFormat(..., nil)` directly in tests).
- For the three cgo-backed wrappers (`changedOperationPaths`, `validateEncodingWorktreePath`, `checkPreflightLiteralPath`), delete any wrapper whose test can cleanly exercise the live production entry point (`Checkout`, `ValidateWorktreePaths`, `ValidateProspectiveWorktreeContents`) without losing precision, and rename any intentionally retained cgo test hook with a `ForTesting` suffix so future audits distinguish intentional cgo test seams from dead code.

## Verification

- Run `go test -race -count=1 ./internal/git`.
- Run `bin/vet` and `bin/check-format`.

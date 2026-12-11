# TASKS-239: Remove orphaned AuditIndex, FlaggedIndexEntries, and unread IndexAudit fields in internal/git

Status: merged

## Description

From `TASKS-231` (findings #2 and #3, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled ahead of `EditTree` refactoring in `internal/git/index.go`.

1. **Orphaned methods**: `(*Repository).AuditIndex` (`internal/git/index.go:325`) and `(*Repository).FlaggedIndexEntries` (`internal/git/index.go:415`) were superseded in production by `(*Repository).StatusAndIndexAudit` (`internal/git/inspect.go:1694`) and `(*Repository).StatusPathsAndFlaggedIndex` (`internal/git/inspect.go:1765`). Neither method has any production caller; only tests in `internal/git/index_test.go`, `internal/git/inspect_test.go`, `internal/git/config_cache_optimization_test.go`, and `internal/gittest/gittest_test.go` call them. The unexported Go helpers (`auditIndex`, `flaggedEntriesFromIndex`) and C helpers (`task_index_audit`, `task_index_collect_flagged`) remain live.
2. **Unread `IndexAudit` fields in Go and C**: `IndexAudit.HasIntentToAdd` and `IndexAudit.HasConflicts` (`internal/git/index.go:219-220,308-309`) and their C counterparts `task_index_audit_result.has_intent_to_add` and `has_conflicts` (`internal/git/index.go:68-69,78-79,97-102`) are never read anywhere in production (`StatusAndIndexAudit` callers read only `HasAssumeValid`, `AssumeValidPath`, `HasSkipWorktree`, and `HasGitlink`, while conflicts and intent-to-add entries come from `changes`).

## Fix Approach

- Remove `(*Repository).AuditIndex` (`internal/git/index.go:322-345`) and `(*Repository).FlaggedIndexEntries` (`internal/git/index.go:411-434`), keeping `auditIndex`, `flaggedEntriesFromIndex`, and the C helpers intact.
- Remove `has_intent_to_add` and `has_conflicts` from `task_index_audit_result` and `task_index_audit` (`internal/git/index.go:68-102`), and remove `HasIntentToAdd` and `HasConflicts` from `IndexAudit` and `auditIndex`.
- Update `internal/git/index_test.go`, `internal/git/inspect_test.go`, `internal/git/config_cache_optimization_test.go`, and `internal/gittest/gittest_test.go` to exercise `StatusAndIndexAudit`, `StatusPathsAndFlaggedIndex`, or `IndexEntries` without losing coverage of assume-valid, skip-worktree, gitlink, conflict, or intent-to-add detection.

## Verification

- Run `go test -race -count=1 ./internal/git ./internal/gittest`.
- Run `bin/vet` and `bin/check-format`.

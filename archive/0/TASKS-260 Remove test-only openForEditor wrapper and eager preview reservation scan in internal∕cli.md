# TASKS-260: Remove test-only openForEditor wrapper and eager preview reservation scan in internal/cli

Status: merged

## Description

Follow-up from the final review of `6468cbf..82316d5` (`HEAD` `82316d54171a29d4f48d1d95fcf8a94a00b4ffa8`, Low severity).

1. **Test-only wrapper `openForEditor`**: Commit `903d656` migrated both production callers (`editorBody` and `editTask`) in `internal/cli/editor.go` to `openForEditorWithArguments`, leaving `openForEditor` (`internal/cli/editor.go:72-74`) with zero production callers (only `internal/cli/editor_test.go:938` calls it).
2. **Unnecessary eager worktree reservation scan in `tasks cleanup` preview mode**: `cleanupTask` (`internal/cli/command_cleanup.go:130-132`) calls `pass.preparePreviewReservations(retained)` eagerly whenever `!apply && len(branches) > 0`, even though `cleanMergedBranch` (`internal/cli/cleanup_branches.go:37`) already calls `pass.checkPreviewBranchReservations(retained, name)` lazily (which runs `preparePreviewReservations` once on the first branch passing merge and recorded-destination checks). When all candidate branches are unmerged, locked, or recorded destinations, the eager call still stats `rebase-merge`, `rebase-apply`, and `BISECT_START` across every retained worktree.

## Fix Approach

- Update `internal/cli/editor_test.go:938` to call `openForEditorWithArguments(ctx, repo, arguments{prefix: ...})` directly and delete `openForEditor` from `internal/cli/editor.go:72-74`.
- Remove the eager `if !apply && len(branches) > 0 { pass.preparePreviewReservations(retained) }` block at `internal/cli/command_cleanup.go:130-132` so preview reservation scanning stays lazy and still runs at most once per cleanup pass.

## Verification

- Run `go test -race -count=1 ./internal/cli -run 'Test.*Editor|Test.*Edit|Test.*Cleanup'`.
- Run `bin/vet` and `bin/check-format`.

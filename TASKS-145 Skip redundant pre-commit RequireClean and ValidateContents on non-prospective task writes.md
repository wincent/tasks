# TASKS-145: Skip redundant pre-commit RequireClean and ValidateContents on non-prospective task writes

Status: active

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 1).

### Problem

Unlike `Session.moveTasks` (`internal/store/archive.go:130`), `Session.CommitArtifacts` (`internal/store/artifacts.go:96`), and `Session.RenameTask` (`internal/store/rename.go:196`) - which guard pre-`Ensure` validation behind `if tasks.Prospective()` - `writeTask` (`internal/cli/mutate.go:70-89`) and `editTask` (`internal/cli/editor.go:237-251`) unconditionally call `tasks.RequireClean(name)` and `tasks.ValidateContents(changes)` even when `!tasks.Prospective()`, right before `session.Ensure()` and `session.CommitFiles(...)` under the same `store.Session` lock.

`Session.commitFiles` (`internal/store/commit.go:200-206,223-227`) immediately repeats the exact same `cleanSelectedWithIndex` (`ValidateWorktreePaths`, full `Status(true)` with `readableDirectories`, and full `IndexEntries`) and `ValidateWorktreeContents` checks. In addition, `editTaskNonInteractive` (`internal/cli/command_edit.go:148-152,195-197`) calls `tasks.RequireClean` before `commitEdit` invokes `writeTask` -> `CommitFiles`, causing 3 full-store `Status(true)` + `IndexEntries()` scans on `tasks edit --body` and 2 on every `tasks create`, `comment`, `close`, `run`/`merge` status transition, and interactive `edit`.

### Fix Approach

- Gate pre-`Ensure` `tasks.RequireClean` and `tasks.ValidateContents` behind `if tasks.Prospective()` in `writeTask` (`internal/cli/mutate.go:71-78`) and `editTask` (`internal/cli/editor.go:238-248`), matching `moveTasks`, `CommitArtifacts`, and `RenameTask`.
- In `editTaskNonInteractive` (`internal/cli/command_edit.go:148-152,195-197`), avoid running `RequireClean` immediately before `commitEdit` when `commitEdit` will invoke `CommitFiles` (keep it only when returning early on unchanged content or before releasing the session lock to acquire `taskLock` for a rename).
- Preserve all error semantics when a dirty worktree or invalid content is rejected (both prospective and materialized store paths) and add/verify a test confirming clean/filter rejection behavior remains intact.

### Verification

- `go test -race ./internal/cli -run 'Test.*Edit|Test.*Create|Test.*Comment|Test.*Close|Test.*Workflow'`
- `go test -race ./internal/store`

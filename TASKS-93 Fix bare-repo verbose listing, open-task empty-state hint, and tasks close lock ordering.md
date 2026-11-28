# TASKS-93: Fix bare-repo verbose listing, open-task empty-state hint, and tasks close lock ordering

Status: active

## Description

Split from TASKS-84.

Three localized CLI correctness and locking bugs:

- **`tasks list --verbose` and `tasks search --verbose` fail in bare repositories when any task has a saved session** (`internal/cli/command_listing.go:56-62`, `internal/cli/command_store.go:156`): `withTasks` sets `invocation.root = paths.WorkDir`, which is `""` in a bare repo, causing `filepath.Rel("", record.Worktree)` to fail.
- **`tasks list open` empty-state guidance checks raw recorded status instead of effective activity status** (`internal/cli/command_listing.go:87-104`): When no open tasks match, lines 89-92 scan `scanned` using raw Markdown `task.Status` rather than effective `info.Status` from `describeActivity()`. If the only task has recorded `Status: active` from a crashed/stopped run (effective status `blocked`), it advises running `tasks list active --verbose` (which prints nothing) instead of `tasks list blocked`.
- **`tasks close` acquires the per-task lock while holding the global metadata session lock** (`internal/cli/command_close.go:9`, `internal/cli/mutate.go:19-26`, cf. `internal/store/session.go:14`, `internal/cli/command_archive.go:18`): `command_close.go` omits `taskLock: true` from `storeRequirements` and instead calls `taskLock()` inside `addNote`, inverting the documented lock order.

## Steps

1. In `internal/cli/command_listing.go:56-62`, when `root == ""`, fall back to `cwd` (or keep `record.Worktree` absolute if relative conversion fails) instead of calling `filepath.Rel` with an empty base.
2. In `internal/cli/command_listing.go:87-104`, track `hasActive` and `hasBlocked` from effective `info.Status` during the main scan loop so empty-state guidance reflects effective activity status.
3. Set `taskLock: true` in `storeRequirements` in `internal/cli/command_close.go:9` and remove the inner `taskLock` acquisition from `addNote` in `internal/cli/mutate.go:19-26`.
4. Add regression tests for bare-repo `list/search --verbose`, `list open` empty-state guidance with a crashed/blocked active task, and `tasks close` lock behavior.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).

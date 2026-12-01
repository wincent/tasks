# TASKS-175: Check worktree, history, and task-lock preconditions before opening editors and retain drafts on failure

Status: blocked

## Description

Split from TASKS-169 (Correctness bugs audit round 2 of `HEAD` `f28492b94c5299685c3a235d61279297cedba175`, Findings 2 and 3).

### Problem

Two related precondition gaps affect interactive editor commands:

1. `withTaskStore` (`internal/cli/command_store.go:83-134`, used by `tasks create`, `tasks comment`, and `tasks close`) calls `editorBody` (`internal/cli/editor.go:70-128`) before checking `paths.WorkDir == ""` (`command_store.go:103-110`), `store.RequireLocalHistory` (`:115-117`), `store.MetadataSignatures` (`:119-123`), and `require.taskLock` (`:124-134`). Running `tasks create "Title"`, `tasks comment N`, or `tasks close N` interactively from a bare repository -- or running `tasks close N` interactively while task `N` is actively running -- opens the editor, deletes the temporary draft directory via `defer os.RemoveAll(directory)` (`internal/cli/editor.go:103`), and then fails on preconditions, permanently discarding the user's draft.
2. Interactive `tasks edit NUMBER` (`editTask` at `internal/cli/editor.go:130-150`, bypassing `withTaskStore`) never checks `paths.WorkDir == ""`, allowing commits from a bare repository while non-interactive `tasks edit --body/--title` (`internal/cli/command_edit.go:67-73`) and other mutating commands reject bare repositories with `"run task commands from an implementation worktree"`.

### Fix Approach

- Check `paths.WorkDir != ""` (returning `"run task commands from an implementation worktree"`), `store.RequireLocalHistory`, and (when mutating) `store.MetadataSignatures` before invoking `editorBody` in `withTaskStore` (`internal/cli/command_store.go`), and also enforce `paths.WorkDir != ""` in `editTask` / `openForEditor` (`internal/cli/editor.go`).
- When `require.taskLock && require.body && usesBodyEditor(a)` (interactive `tasks close`), probe whether the task lock is already held before opening the editor (without holding the lock across the editor session), and retain the draft file with a clear path in the error message if post-editor lock acquisition or commit fails (matching `editTask` at `internal/cli/editor.go:155-165`).
- Add regression tests in `internal/cli/editor_test.go` and `internal/cli/command_store_test.go` covering bare repositories for interactive `create`/`comment`/`close`/`edit`, interactive `close` against a held task lock, and draft retention on post-editor failure.

### Verification

- `go test -race ./internal/cli -run 'Test.*Editor|Test.*Edit|Test.*Close|Test.*Comment|Test.*Create|Test.*Bare'`

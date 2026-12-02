# TASKS-203: Check current.Path before os.Lstat in editTask on concurrent rename

Status: active

## Description

In `internal/cli/editor.go:268-285` (`editTask`), after the external editor exits, `tasks.ReadWorking(n)` finds the task even if another process renamed it while the editor was open (`current.Path != task.Path`). However, lines 273-277 immediately execute `os.Lstat(task.Path)` on the old filename before line 283 checks `current.Path != task.Path || current.Content != task.Content || ...`.

Because the old path no longer exists after a concurrent rename, `os.Lstat` returns a raw `ENOENT` error instead of the intended conflict error `"task changed while the editor was open; reconcile the draft and retry"`.

## Fix Approach

- In `editTask` (`internal/cli/editor.go:268-285`), check `if current.Path != task.Path || current.Content != task.Content` before calling `os.Lstat(task.Path)`.
- When calling `os.Lstat(task.Path)` for non-prospective stores, treat `errors.Is(err, os.ErrNotExist)` as a concurrent-change conflict returning `"task changed while the editor was open; reconcile the draft and retry"` (preserving the user's draft).
- Add a regression test in `internal/cli/editor_test.go` simulating a concurrent rename while the editor is open and asserting the user-facing conflict error and preserved draft.

## Verification

- Run `go test -race ./internal/cli -run 'Test.*Edit'`.
- Run `bin/vet` and `bin/check-format`.

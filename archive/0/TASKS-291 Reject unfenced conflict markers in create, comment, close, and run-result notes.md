# TASKS-291: Reject unfenced conflict markers in create, comment, close, and run-result notes

Status: merged

## Description

Fix ticket content validation gaps identified in the correctness audit (`TASKS-285`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f` so CLI writes and automated run-result notes cannot commit tickets containing unresolved merge conflict markers, and `tasks comment` cannot mutate already-conflicted tickets.

## Problem

- Unlike `tasks edit --body` (`store.WithDescription` in `internal/store/task.go:448`) and interactive `tasks edit` (`internal/cli/editor.go:234-240`), `createTask` (`internal/cli/command_create.go:57-68`) and `updateTask` (`internal/cli/mutate.go:40-66`) do not validate the resulting Markdown for merge conflict markers before committing to `refs/heads/tasks`.
- Passing unfenced `<<<<<<<` / `=======` / `>>>>>>>` lines via `--body` in `tasks create`, `tasks comment`, or `tasks close` -- or via an automated headless Pi closing summary in `runLaunchTask` (`internal/cli/launch.go:374-380`) -- commits a broken ticket that subsequently causes `tasks check`, `tasks list`, `tasks status`, `tasks run`, `tasks merge`, `tasks close`, `tasks edit`, and repository-wide `tasks cleanup` / post-merge worktree removal (`store.CommittedTopics` in `internal/store/topics.go:26-96`) to fail.
- Additionally, `updateTask` (`internal/cli/mutate.go:49`) only calls `store.WithStatus` when `status != ""`, allowing `tasks comment` (`status == ""`) to succeed on tickets that already contain unresolved merge conflict markers or invalid status/topic headers, inconsistent with `tasks close` and `tasks edit`.

## Fix Approach

- In `internal/cli/mutate.go` (`updateTask`), validate the existing ticket metadata even when `status == ""` (using `store.Status` and `store.Topic`), and validate the final `content` before calling `writeTask`.
- In `internal/cli/command_create.go` (`createTask`), validate the rendered ticket `content` (including conflict-marker rejection) before calling `writeTask`.
- In `internal/cli/launch.go` (`runLaunchTask`, around line 378), guard automated Pi summaries appended when closing a task without changes against unfenced conflict markers (for example, fencing the summary block or sanitizing/failing cleanly when validation detects conflict markers) so an agent's closing note cannot break `tasks cleanup` repository-wide.
- Add regression tests covering `tasks create`, `tasks comment` (both rejecting conflict markers in `--body` and rejecting comments on an already-conflicted ticket), `tasks close`, and headless Pi summaries containing unfenced conflict markers (`internal/cli/command_edit_test.go`, `internal/cli/launch_test.go`, and/or `internal/cli/workflow_test.go`).

## Verification

- `go test -count=1 ./internal/cli ./internal/store`
- `bin/test`, `bin/vet`, `bin/check-format`

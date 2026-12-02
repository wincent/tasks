# TASKS-195: Preserve merged and done status when interactive tasks pi exits without new commits

Status: merged

## Description

In `internal/cli/launch.go:293-303` (`runLaunchTask`), running interactive `tasks pi NUMBER` on a previously `merged` or `done` task silently marks the task `closed` with `"Pi exited successfully without new implementation changes."` if the user exits cleanly without creating new commits.

Per ADR-0009, rerunning a previously merged task starts a fresh worktree at the current destination tip (`included && head.ID == source.Head.ID`). Before launching Pi, `runLaunchTask` reads `task.Status` (`internal/cli/launch.go:129`) and transitions the task to `"active"` (`internal/cli/launch.go:214`). When Pi exits with no new commits, the guard at line 294 checks `if interactive && (task.Status == "open" || task.Status == "blocked" || task.Status == "active")`, which is false for `"merged"` and `"done"`, causing execution to fall through to `setResult(..., "closed", note)`.

## Fix Approach

- Update the `included && head.ID == source.Head.ID` branch in `runLaunchTask` (`internal/cli/launch.go:293-303`) to handle previously `"merged"` and `"done"` tasks explicitly instead of falling through to `setResult(..., "closed", ...)`.
- For interactive `tasks pi` exiting cleanly with no new commits on a previously `"merged"` or `"done"` task, preserve its prior completion state (or transition back cleanly without downgrading to `"closed"` or appending a misleading no-changes close note), while preserving existing behavior for `"open"`, `"blocked"`, `"active"`, `"closed"`, and non-interactive `tasks run`.
- Add regression tests in `internal/cli/` covering interactive `tasks pi` exiting cleanly without commits on both a `merged` task and a `done` task whose work is already included in the destination.

## Verification

- Run `go test -race ./internal/cli -run 'Test.*Pi|Test.*Launch|Test.*Merged'` and `go test ./internal/cli`.
- Run `bin/vet` and `bin/check-format`.

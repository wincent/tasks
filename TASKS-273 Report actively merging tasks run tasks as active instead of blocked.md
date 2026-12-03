# TASKS-273: Report actively merging tasks run tasks as active instead of blocked

Status: active

## Description

Split from `TASKS-268` (Finding 4).

## Problem

In `internal/cli/launch.go:270-344` (`runLaunchTask`, now around lines 313-390 after `TASKS-264`), after Pi exits cleanly, `runLaunchTask` calls `record.finishRun(...)`, closes `live`, and releases `run-N.lock` via `finishLock(runLock, releaseLocks)` before calling `mergeWork`. While `mergeWork` runs (waiting on `merge.lock`, verifying signatures, running merge hooks, or performing interactive GPG/SSH signing before finally committing `Status: merged`), the task-lifetime lock (`<prefix>-<N>.lock`) remains held and the ticket's recorded status is still `active`. Both `describeActivity` (`internal/cli/status.go:85-103`) and `watchStateCache.describeActivity` (`internal/cli/status_watch.go:299-318`) only probe `activeLockPath` (`run-N.lock`), observe `live == false` with `result.Status == "active"`, and rewrite the effective status to `blocked` with reason `previous run stopped; run this task again to continue`. As a result, `tasks status`, `tasks status --watch`, and `tasks list` transiently misreport a healthy merging `tasks run` task as crashed/blocked.

## Approach

- In `internal/cli/status.go` (`describeActivity`) and `internal/cli/status_watch.go` (`watchStateCache.describeActivity`), when `!live && result.Status == "active"` and `lockPath != taskLockPath(directory, prefix, task.Number)`, also probe `taskLockPath(directory, prefix, task.Number)` (checking `state.has` / `activity.has` first, and recording `seenLocks[taskLock] = struct{}{}` in `watchStateCache.describeActivity` so the lock probe cache retains the descriptor).
- If the task-lifetime lock is held while recorded status is `active`, keep `result.Status = "active"` with `result.Reason` unchanged (not `blocked: previous run stopped`), while keeping `live == false` (so `watchStateCache` keeps `ticking = false`, matching `finishRun` having already cleared `StartedAt` and `PID`).
- Preserve existing behavior for `done` / `blocked` tasks undergoing `tasks merge` (their recorded status is not `active`) and for genuinely stopped `active` runs where neither `run-N.lock` nor `<prefix>-<N>.lock` is held.
- Add focused unit tests in `internal/cli/command_status_watch_test.go` and `internal/cli/command_listing_test.go` (or alongside existing `describeActivity` tests) covering an `active` task with `claim-N.json` whose `run-N.lock` is released while `<prefix>-<N>.lock` is held, plus the crashed case where both locks are released.

## Verification

- `go test -count=1 ./internal/cli`
- `bin/vet`
- `bin/check-format`

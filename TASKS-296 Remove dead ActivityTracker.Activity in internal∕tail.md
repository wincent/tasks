# TASKS-296: Remove dead ActivityTracker.Activity in internal/tail

Status: active

## Description

Remove dead `(*ActivityTracker).Activity` method identified in the dead-code audit (`TASKS-287`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

`func (t *ActivityTracker) Activity() (Activity, bool)` (`internal/tail/activity.go:144-149`) has zero production callers anywhere in the repository; all production callers (`internal/cli/status_watch.go:123, 138` and `internal/cli/task_session.go:277`) consume the `(Activity, bool, error)` returned by `Poll(now)` directly. Its only 4 callers are in `internal/tail/activity_test.go` (lines 37, 422, 444, 818).

## Fix Approach

- Remove `(*ActivityTracker).Activity` from `internal/tail/activity.go`.
- Update the 4 test assertions in `internal/tail/activity_test.go` to check the return values of `Poll` or inspect `tracker.activity` / `tracker.hasActivity` directly.

## Verification

- `go test -count=1 ./internal/tail ./internal/cli`
- `bin/test`, `bin/vet`, `bin/check-format`

# TASKS-297: Remove dead newWatchStateCache and stubParallelWorker.termGrace in internal/cli

Status: merged

## Description

Remove dead test-only production wrapper `newWatchStateCache` and write-only test field `stubParallelWorker.termGrace` in `internal/cli`, identified in the dead-code audit (`TASKS-287`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

1. `newWatchStateCache` (`internal/cli/status_watch.go:218-220`) is a one-line wrapper around `newWatchStateCacheWithScope(directory, nil)` with zero production callers (`internal/cli/status_watch.go:636` calls `newWatchStateCacheWithScope(directory, opts.scope)` directly). Its only 6 callers are in `internal/cli/command_status_watch_test.go` (lines 736, 852, 981, 1031, 1411, 2003).
2. `stubParallelWorker.termGrace` (`internal/cli/parallel_test.go:30`) is assigned in `(*stubParallelWorker).Terminate` (line 70) and never read anywhere in the repository.

## Fix Approach

- Remove `newWatchStateCache` from `internal/cli/status_watch.go` and either move the one-line helper into `internal/cli/command_status_watch_test.go` or pass `nil` directly to `newWatchStateCacheWithScope`.
- In `internal/cli/parallel_test.go`, remove the unused `termGrace` field and assignment (or assert the recorded grace period in an existing termination test if a concrete grace-period contract is under test).

## Verification

- `go test -count=1 ./internal/cli`
- `bin/test`, `bin/vet`, `bin/check-format`

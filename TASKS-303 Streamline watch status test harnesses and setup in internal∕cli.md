# TASKS-303: Streamline watch status test harnesses and setup in internal/cli

Status: active

## Description

Consolidate heavy harness boilerplate and speed up fixture setup in `internal/cli/command_status_watch_test.go`, identified in the test-suite audit (`TASKS-286`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

- `TestWatchStatusProgramStatusTransitions` (`internal/cli/command_status_watch_test.go:2072-2628`, 556 lines) repeats nearly identical 35-45 line harnesses setting up `CapturePTY`, `watchClock`, `store.NewInspector`, `terminal.NewProgramStatus`, `watchStatus`, cancellation checks, and alt-screen assertions across 8 subtests, and uses `run(..., "create", ...)` for multi-task setup.
- `TestStatusWatchProgramStatusGating` (`internal/cli/command_status_watch_test.go:2630-2799`) creates 5 separate Git repositories, tasks, and run locks for strictly read-only `status --watch` gating checks that vary only `XDG_CONFIG_HOME` / `Env`.
- `TestWatchStatusCumulativeExecutionTimeAndCrashCapping` (`internal/cli/command_status_watch_test.go:1303`, `0.69s`) uses repeated `run(..., "create", ...)` setup where `seedTaskTexts` suffices.

## Fix Approach

- Extract a concise package-local runner helper in `internal/cli/command_status_watch_test.go` for scripted `watchStatus` program-status scenarios in `TestWatchStatusProgramStatusTransitions` without obscuring per-subtest assertions.
- Share one read-only active-task fixture (releasing its run lock via `t.Cleanup`) across the 5 parallel read-only subtests in `TestStatusWatchProgramStatusGating`.
- Use existing `seedTaskTexts` (`internal/cli/command_fixture_test.go:161`) for multi-task setup in `TestWatchStatusCumulativeExecutionTimeAndCrashCapping` (and `TestWatchStatusProgramStatusTransitions` where applicable).
- Run after `TASKS-297` (which removes `newWatchStateCache` in the same file) to avoid merge conflicts.

## Verification

- `go test -count=2 ./internal/cli -run 'TestWatchStatus|TestStatusWatch'`
- `bin/test`, `bin/vet`, `bin/check-format`

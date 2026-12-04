# TASKS-300: Speed up internal/cli listing and cleanup test setup with seedTaskTexts

Status: active

## Description

Reduce test setup overhead in `internal/cli` listing and cleanup tests and remove a redundant `state.DisableSyncForTesting()` call, identified in the test-suite audit (`TASKS-286`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

- CPU profiling of `internal/cli` (`11.64s` standalone, the critical path of `go test ./...`) shows `cli.createTask` consumes `19.64%` (`16.63s` cum) of package CPU due to repeated `run(..., "create", ...)` and multi-commit `MoveTasks` setup loops in tests not testing `create` or `archive` themselves:
  - `TestListWideSelectionPreservesMarkersAndStorageExclusion` (`internal/cli/command_listing_test.go:500`, `1.64s`, #2 slowest test) commits 140 files via `session.CommitFiles` and archives 70 via `session.MoveTasks`.
  - `TestCleanupPreviewBatchesCleanlinessAndMatchesApply` (`internal/cli/cleanup_destination_test.go:853`, `1.50s`, #4 slowest test) runs `run("create")` 9 times plus 3 more commit/archive cycles before exercising `cleanup`.
  - `TestCleanupPreviewReusesDestinationsAcrossMultipleBranches` (`internal/cli/cleanup_destination_test.go`, `0.62s`) similarly builds multiple tasks via repeated `create` calls.
- `TestPrepareSessionCreatesDurableHeaderAtomically` (`internal/cli/task_session_test.go:22`) calls `state.DisableSyncForTesting()` redundantly even though `TestMain` (`internal/cli/command_fixture_test.go:25`) already enables it for the package.

## Fix Approach

- Replace repeated `run(..., "create", ...)` and `session.CommitFiles`/`MoveTasks` setup in `TestListWideSelectionPreservesMarkersAndStorageExclusion` (`internal/cli/command_listing_test.go`), `TestCleanupPreviewBatchesCleanlinessAndMatchesApply`, and `TestCleanupPreviewReusesDestinationsAcrossMultipleBranches` (`internal/cli/cleanup_destination_test.go`) with the existing `seedTaskTexts(t, repo, files)` helper (`internal/cli/command_fixture_test.go:161`) writing active and `archive/<bucket>/...` tickets in a single commit onto `refs/heads/tasks` followed by `run(t, root, "init")` or `store.Open`, preserving identical test coverage and assertions.
- Remove the redundant `state.DisableSyncForTesting()` call at `internal/cli/task_session_test.go:22`.

## Verification

- `go test -count=1 ./internal/cli` (verify timing improvement and all tests pass)
- `bin/test`, `bin/vet`, `bin/check-format`

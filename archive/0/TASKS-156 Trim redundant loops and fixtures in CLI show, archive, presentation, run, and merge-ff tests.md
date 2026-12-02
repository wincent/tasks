# TASKS-156: Trim redundant loops and fixtures in CLI show, archive, presentation, run, and merge-ff tests

Status: merged

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Findings 5, 6 partial, and 11).

### Problem

Several high-cost `internal/cli` end-to-end tests repeat expensive repository setups and CLI invocations without adding distinct behavioral coverage:

1. `TestShowLatestTask/highest-number-in-shared-store` (`internal/cli/command_show_test.go:53-102`, slowest subtest in the repo at `1.72s` isolated / `3.09s` under load) runs a 7 statuses x 2 worktrees x 5 CLI invocations = 70-call triple loop, including 14 identical `show example-2` runs on an unmodified file, even though `command_show.go` never branches on `Status:`.
2. `TestRunMultipleTasksStopsOnBlocker` (`internal/cli/command_run_test.go:167-237`, 5 subtests = `6.60s` wall-sum) runs 5 full 3-task workflows (`merge-conflict`, `needs-attention`, `nonzero-exit`, `dirty-worktree`, `missing-task`), duplicating single-task blocker tests in `workflow_test.go:257-310,556-602` for a single loop in `launchTaskWithOptions` (`internal/cli/launch.go:91-95`).
3. `TestMergeConflictPresentation` (`internal/cli/presentation_test.go:42-105`, `~3.2s` wall-sum) builds 4 separate conflict repos + Pi runs to test 4 terminal/color modes even though `tasks merge 1` leaves the conflict intact and is retryable; `TestCreateConfirmationOnTerminal` (`presentation_test.go:128-157`) repeats the non-TTY `"Scripted"` check 3 identical times inside the 3-mode loop.
4. `TestArchiveRoundTrip` (`internal/cli/command_archive_test.go:16-107`, #1 CPU consumer in `internal/cli` at `1.38s` cumulative CPU) runs the entire ~27-call prospective CLI suite twice for `{1000, 1000, true}` and `{42017, 42000, true}` solely to check `archiveBucket` arithmetic (`internal/store/archive.go:18-20`).
5. `TestMergeFFEmptyAndValuelessSettings` (`internal/cli/workflow_test.go:749-810`, `~4.2s` wall-sum) runs 5 full `tasks run --no-merge` Pi workflows just to seed a 1-commit `task/example-1` branch before testing `tasks merge 1`.

### Fix Approach

- In `TestShowLatestTask` (`internal/cli/command_show_test.go`), hoist `show example-2` out of the status loop (2 calls instead of 14), exercise the 4 flag/argument combinations across both worktrees once (8 calls), and check representative statuses (`open`, `merged`, `unknown`) with a single `show` call each (~15 runs vs 70).
- Trim `TestRunMultipleTasksStopsOnBlocker` (`internal/cli/command_run_test.go`) to 2 representative cases (`nonzero-exit` and `missing-task`), preserving multi-task stop-on-first-blocker coverage while relying on `workflow_test.go` for per-blocker semantics.
- In `internal/cli/presentation_test.go`, share one conflict fixture across all 4 terminal modes in `TestMergeConflictPresentation` and hoist the `"Scripted"` non-TTY assertion out of the loop in `TestCreateConfirmationOnTerminal`.
- Run `TestArchiveRoundTrip` (`internal/cli/command_archive_test.go`) for 2 cases (`{999, 0, false}` and `{42017, 42000, true}`) and add a fast unit test for `archiveBucket` boundary values (`0`, `999`, `1000`, `1999`, `2000`, `42017`) in `internal/store/archive_test.go`.
- In `TestMergeFFEmptyAndValuelessSettings` (`internal/cli/workflow_test.go`), seed `task/example-1` directly via `fixtureAddBranchWorktree` + `commitImplementation` (matching `internal/cli/topic_test.go:393-395`) instead of running Pi 5 times.

### Verification

- `go test -race ./internal/cli -run 'TestShowLatestTask|TestRunMultipleTasksStopsOnBlocker|TestMergeConflictPresentation|TestCreateConfirmationOnTerminal|TestArchiveRoundTrip|TestMergeFFEmptyAndValuelessSettings'`
- `go test -race ./internal/store -run 'Test.*Archive'`

# TASKS-242: Remove orphaned state.OpenDirectory and unused or constant parameters in internal/store, internal/tail, and internal/cli

Status: active

## Description

From `TASKS-231` (findings #7, #10, and #12, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled ahead of `internal/cli/command_cleanup.go` and `internal/store/commit.go` performance tasks.

1. `state.OpenDirectory` (`internal/state/directory.go:36`): zero production callers (production exclusively uses `OpenDirectoryInfo`, `OpenDirectoryFollowingInfo`, and `OpenDirectoryFollowing`); referenced only by `internal/state/state_test.go:647,650,665`.
2. `(*taskRename).check` (`internal/store/rename.go:42`): parameter `head git.ID` is never referenced in the function body and has a single caller (`internal/store/commit.go:287`).
3. Always-constant dead parameters:
   - `nextFollowWait(current, hadData)` (`internal/tail/follow.go:78`): called once in production (`internal/tail/follow.go:186`) with `hadData = false` (`Follow` directly resets `wait = followMinPollInterval` at lines `190` and `196`); `hadData == true` is only exercised in `internal/tail/tail_test.go:778-779`.
   - `safeJSONValue(raw, fallback)` (`internal/tail/activity.go:872`): called only at `internal/tail/activity.go:634,728`, both passing `fallback = ""`.
   - `cleanMerged(..., apply)` (`internal/cli/command_cleanup.go:702`): called only at `internal/cli/merge.go:172` and `internal/cli/cleanup_destination_test.go:98`, both passing `apply = true` (preview mode calls `cleanMergedWithPreview` directly at `internal/cli/command_cleanup.go:124`).

## Fix Approach

- Remove `state.OpenDirectory` (`internal/state/directory.go:33-39`) and migrate the missing-path, empty-path, symlink, and non-directory test assertions in `internal/state/state_test.go` to `OpenDirectoryInfo`.
- Remove the unused `head git.ID` parameter from `(*taskRename).check` (`internal/store/rename.go:42`) and its single call site (`internal/store/commit.go:287`).
- Drop `hadData` from `nextFollowWait` (`internal/tail/follow.go:78,186`) and update `TestNextFollowWait` (`internal/tail/tail_test.go:778-779`).
- Drop `fallback` from `safeJSONValue` (`internal/tail/activity.go:634,728,872`).
- Drop `apply` from `cleanMerged` (`internal/cli/command_cleanup.go:702`, `internal/cli/merge.go:172`, `internal/cli/cleanup_destination_test.go:98`), or inline the single production call to `cleanMergedWithPreview(..., true, nil)` if cleaner.

## Verification

- Run `go test -race -count=1 ./internal/state ./internal/store ./internal/tail`.
- Run `go test -race -count=1 ./internal/cli -run 'Test.*Cleanup|Test.*Merge'`.
- Run `bin/vet` and `bin/check-format`.

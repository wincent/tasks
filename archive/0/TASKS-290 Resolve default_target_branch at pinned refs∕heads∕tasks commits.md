# TASKS-290: Resolve default_target_branch at pinned refs/heads/tasks commits

Status: merged

## Description

Fix the ADR-0009 destination-pinning bug identified in the correctness audit (`TASKS-285`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`, where `default_target_branch` loaded once at CLI startup goes stale across concurrent `refs/heads/tasks` mutations.

## Problem

`openRepositoryArguments` (`internal/cli/cli.go:315-320`) reads `.tasks.yml` once at CLI startup and stores `a.defaultTarget = destination(cfg.DefaultTargetBranch)` before acquiring any task, merge, or metadata locks. Subsequent revision-pinned reads on `refs/heads/tasks` never reload `default_target_branch` at the pinned `head.ID`:

- `confirmMergeDestination` (`internal/cli/merge.go:187-220`) and `publishMerge` / `mergeWork` (`internal/cli/merge.go:86, 110, 159, 172, 327`) read the fresh `refs/heads/tasks` tip `head.ID` yet evaluate tickets without `Topic:` against the stale startup `defaultTarget`. If `.tasks.yml` changes `default_target_branch` while Pi is running, while waiting on `merge.lock`, or inside a `pre-merge-commit` hook, `tasks merge` pins the new `head.ID`, merges into the old branch instead of rejecting the retarget, and marks the task `Status: merged`.
- `cleanupPass.destinationForApply`, `resolvePreviewDestinations`, and `cleanupDestinationWithStore` (`internal/cli/command_cleanup.go:240-245, 575, 594, 749-780`) evaluate tickets without `Topic:` and orphaned branches against the stale startup `p.defaultTarget`, allowing `tasks cleanup --apply` to delete branches that are not merged into the updated `default_target_branch`.
- `updateTask` (`internal/cli/mutate.go:29-50`), `createTask` (`internal/cli/command_create.go:64`), and `editTaskWithAfterStat` (`internal/cli/editor.go:240-250`) also rely on startup `a.defaultTarget` instead of the pinned `refs/heads/tasks` commit when validating destinations, omitting `Topic:`, or deciding whether a topic changed.

## Fix Approach

- Export a revision-pinned helper on `internal/store` (for example `DefaultTargetBranch(commit git.ID) (string, error)` wrapping the existing `readConfigAt` / `targetBranchAt` helpers in `internal/store/prefix.go:303-348`).
- Resolve the active `default_target_branch` from the exact pinned `head.ID` inside `confirmMergeDestination`, `updateTask`, `cleanupDestinationWithStore`, `resolvePreviewDestinations`, `createTask`, and `editTaskWithAfterStat`, rejecting the merge or cleanup operation when the effective destination changed.
- Add unit tests in `internal/store/prefix_test.go` for commit-pinned `DefaultTargetBranch` and CLI regression tests in `internal/cli/default_target_branch_test.go` (and/or `internal/cli/cleanup_destination_test.go`) covering concurrent `.tasks.yml` `default_target_branch` updates during `merge` (including via a `pre-merge-commit` hook), `cleanup --apply`, `create`, and `edit`.

## Verification

- `go test -count=1 ./internal/store ./internal/cli`
- `bin/test`, `bin/vet`, `bin/check-format`

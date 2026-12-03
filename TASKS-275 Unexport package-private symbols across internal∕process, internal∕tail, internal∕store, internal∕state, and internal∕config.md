# TASKS-275: Unexport package-private symbols across internal/process, internal/tail, internal/store, internal/state, and internal/config

Status: active

## Description

Split from `TASKS-270` (production `internal/` over-exported symbol findings).

## Problem

Eight package-private symbol groups across five `internal/` packages are exported despite having zero references outside their defining packages:

- `internal/process/process.go:125,131` (`Quote`, `Display`): only called internally (`Quote` by `Display` at line 134, `Display` by `Failure` at line 139).
- `internal/tail/render.go:16,18,272` (`HistoryLines`, `Renderer`, `Renderer.Color`, `Renderer.Entry`) and `internal/tail/activity.go:152` (`ActivityTracker.Apply`): only used within `internal/tail/` (`follow.go`, `render.go`, `activity.go`, `tail_test.go`, `activity_test.go`).
- `internal/store/task.go:546,980` (`TopicBytes`, `Store.Scan`) and `internal/store/prefix.go:15,32` (`DefaultTargetBranch`, `ValidTargetBranch`): only referenced inside `internal/store/` (`archive_batch.go`, `topics.go`, `prefix.go`, `task_test.go`, `rename_test.go`, `topics_test.go`). External callers use `ScanSummaries`, `ScanCache`, `Snapshot`, `ScanArchiveCandidates`, and the `Config.DefaultTargetBranch` struct field.
- `internal/state/directory.go:43` (`OpenDirectoryFollowing`): only called by `SyncDirectory` at `internal/state/files.go:160` and tested at `internal/state/state_test.go:699` (external callers use `OpenDirectoryFollowingInfo`).
- `internal/config/config.go:302` (`Parse`): only called by `Load` at line 134 and tested in `internal/config/config_test.go`.

## Approach

- Unexport `Quote` -> `quote` and `Display` -> `display` in `internal/process/process.go`.
- Unexport `HistoryLines` -> `historyLines`, `Renderer` -> `renderer` (along with `Color` -> `color` and `Entry` -> `entry`), and `ActivityTracker.Apply` -> `apply` in `internal/tail/`, updating same-package callers and tests.
- Unexport `TopicBytes` -> `topicBytes`, `Store.Scan` -> `scanFull` (or call `store.scan(false, true)` directly in `internal/store/archive_batch.go:14`), `DefaultTargetBranch` -> `defaultTargetBranch`, and `ValidTargetBranch` -> `validTargetBranch` in `internal/store/`, updating same-package callers and tests.
- Unexport `OpenDirectoryFollowing` -> `openDirectoryFollowing` in `internal/state/directory.go` (updating `internal/state/files.go:160` and `internal/state/state_test.go:699`).
- Unexport `Parse` -> `parse` in `internal/config/config.go` (updating line 134 and `internal/config/config_test.go`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

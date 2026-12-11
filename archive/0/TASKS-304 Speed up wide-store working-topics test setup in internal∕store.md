# TASKS-304: Speed up wide-store working-topics test setup in internal/store

Status: merged

## Description

Speed up setup in `TestWorkingTopicsWideStoreFallbackPreservesStorageExclusionAndFlags`, the single slowest test in `internal/store`, identified in the test-suite audit (`TASKS-286`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

`TestWorkingTopicsWideStoreFallbackPreservesStorageExclusionAndFlags` (`internal/store/topics_test.go:497-527`) takes `0.96s` (~45% of `internal/store`'s `2.12s` standalone wall time) because setup commits 80 tickets via `session.CommitFiles` (80 atomic temp writes/renames + worktree blob hashes + index edits) and then calls `session.MoveTasks` to archive 1 ticket purely to cross `statusPathsLiteralThreshold = 64` before exercising `workingTopics()`.

## Fix Approach

- Seed 66 root tickets and 1 `archive/0/` ticket directly onto `refs/heads/tasks` via in-process `WriteTree`/`WriteCommit` + `gittest.PublishRef` before calling `session.Ensure()`, achieving the exact same committed repository state and wide-fallback threshold in a single checkout while preserving all existing assertions.

## Verification

- `go test -count=1 ./internal/store` (confirm test speedup and all tests pass)
- `bin/test`, `bin/vet`, `bin/check-format`

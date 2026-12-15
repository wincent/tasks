# TASKS-467: Acquire merge.lock with a timeout in auto_remove_merged_checkout

Status: merged

## Description

Source: `TASKS-455` (Correctness Finding 4).

## Problem

In `src/cli/workflow/merge.rs:1018-1022`, `auto_remove_merged_checkout` acquires `merge.lock` using `StateLock::try_exclusive(&merge_lock_path)` (0ms timeout) immediately before acquiring `metadata_lock` with a 30-second timeout (line 1021). Under `tasks run --parallel`, a sibling worker queued on `merge.lock` in `publish_merge` (`src/cli/workflow/merge.rs:768-770`) acquires `merge.lock` as soon as Worker 1 releases it at line 965, causing Worker 1's `auto_remove_merged_checkout` to fail immediately with `task operation is already running` and leave merged worktrees orphaned on disk.

## Fix Approach

- Change `src/cli/workflow/merge.rs:1019` from `StateLock::try_exclusive(&merge_lock_path)` to `StateLock::acquire_with_timeout(&merge_lock_path, Duration::from_secs(30))`, preserving the existing total lock order (`task_lock` -> `checkout_use_lock` -> `merge.lock` -> `metadata_lock` -> ref locks).
- Add an integration test in `tests/integration/merge.rs` verifying that when `merge.lock` is held transiently during `auto_remove_merged_checkout`, it waits and removes the merged checkout cleanly instead of immediately keeping it.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

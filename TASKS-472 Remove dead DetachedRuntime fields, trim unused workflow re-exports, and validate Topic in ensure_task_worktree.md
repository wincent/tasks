# TASKS-472: Remove dead DetachedRuntime fields, trim unused workflow re-exports, and validate Topic in ensure_task_worktree

Status: active

## Description

Source: `TASKS-457` (Dead Code Findings 1 and 5) and `TASKS-455` (Correctness Finding 7).

## Problem

1. In `src/cli/workflow/detached.rs:125-144, 175-180`, `DetachedRuntime.log_path` is write-only (callers read `det.ready.log_path`) and `DetachedRuntime.redirect_fd2` is only ever constructed as `true`.
2. `src/cli/workflow/mod.rs:14-53` re-exports 22 internal items from `detached.rs`, `sessions.rs`, `watch.rs`, and `worktrees.rs` that have zero callers outside `src/cli/workflow/` and do not appear in any external `pub` signature, suppressing `rustc` `dead_code` checks: `detached::print_detached_launch`; `sessions::{pi_sessions_dir, task_lock_busy_error}`; `watch::{SessionActivityCache, WATCH_COMPACT_THRESHOLD, WATCH_FAST_STEP, WATCH_FAST_THRESHOLD, WATCH_SLOW_STEP, format_activity_duration, format_elapsed_duration, format_watch_frame, next_activity_step, next_elapsed_step, next_watch_wait, render_watch_lines, watch_snapshot_idle, watch_state_interval}`; and `worktrees::{ensure_worktree_parent, find_selected_checkout, is_task_branch_for_id, task_branch_name, task_worktree_name}`.
3. `ensure_task_worktree` (`src/cli/workflow/worktrees.rs:759-776`) is a `pub fn` that calls `parse_topic` directly instead of `resolve_task_destination(task, &store.config)`, bypassing `validate_destination_name` for direct callers on tickets with a reserved `Topic:`.

## Fix Approach

- Remove `log_path` and `redirect_fd2` from `DetachedRuntime` (`src/cli/workflow/detached.rs`) and call `sys::redirect_stderr_to(&file)` unconditionally in `DetachedRuntime::switch_log`.
- Remove the 22 unused `pub use` re-exports from `src/cli/workflow/mod.rs`, narrow `task_branch_name` to `pub(super)`, and narrow the remaining 21 single-file items to private (keeping all types appearing in `pub fn` signatures and all integration-tested helpers exported).
- Replace `parse_topic` in `ensure_task_worktree` (`src/cli/workflow/worktrees.rs:760`) with `resolve_task_destination(task, &store.config)?` and add a unit/regression test verifying reserved `Topic:` values are rejected at the function boundary.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

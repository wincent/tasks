# TASKS-441: Remove orphaned describe_task_activity and TaskStore::committed_topics wrappers

Status: merged

## Description

Follow-up from the final read-only audit sweep at `HEAD` `c8f7e02c589a383dee37abf9d5c5b285626a809d` (cleaning up `pub` wrappers orphaned by `TASKS-423` and `TASKS-418`).

## Problem

Two `pub` wrappers lost their sole production callers during the audit sweep and are now called only by integration tests:

1. `describe_task_activity` (`src/cli/workflow/status.rs:293`, re-exported at `src/cli/workflow/mod.rs:36`) lost its sole production caller (`cmd_archive` in `src/cli/mod.rs`) in `TASKS-423` and is now referenced only at `tests/integration/status.rs:249-266`.
2. `TaskStore::committed_topics` (`src/store/topics.rs:101`) lost its sole production caller (`auto_remove_merged_checkout` in `src/cli/workflow/merge.rs`) in `TASKS-418` and is now referenced only at `tests/integration/store_mutations.rs:1786,1810`.

## Fix Approach

- Update `tests/integration/status.rs:248-266` to read `ActivityState::read(&state_dir)` and call `describe_task_activity_in_state`, then remove `describe_task_activity` from `src/cli/workflow/status.rs` and its `pub use` re-export from `src/cli/workflow/mod.rs`.
- Update `tests/integration/store_mutations.rs:1786,1810` to use `committed_topics_at` (or `recorded_topics`) as appropriate, then remove `TaskStore::committed_topics` from `src/store/topics.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

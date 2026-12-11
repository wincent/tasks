# TASKS-418: Fail closed on ticket read errors and check working_topics in auto_remove_merged_checkout

Status: merged

## Description

Origin: `TASKS-406` (Finding 5), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

In `auto_remove_merged_checkout` (`src/cli/workflow/merge.rs:684-713`):

1. Line 685 uses `if let Ok(fresh_task) = fresh_store.read(number)`, silently swallowing errors from `fresh_store.read(number)` (such as merge conflict markers, duplicate ticket files, invalid UTF-8, or a missing checked-out file) and skipping both `require_clean` and the topic-change check. By contrast, `src/cli/workflow/cleanup.rs:313` uses `read_optional` so errors fail closed.
2. Line 697 checks only `fresh_store.committed_topics()?` instead of `fresh_store.recorded_topics()?`, omitting `working_topics()`. An uncommitted ticket in `tasks/` specifying `Topic: task/t-1` therefore fails to prevent `tasks merge 1` from deleting `.agent-worktrees/t-1`.

## Fix Approach

- In `src/cli/workflow/merge.rs:684-713`, replace `if let Ok(fresh_task) = fresh_store.read(number)` with `if let Some(fresh_task) = fresh_store.read_optional(number)?` so ticket read errors fail closed.
- Replace `fresh_store.committed_topics()?` with `fresh_store.recorded_topics()?` so uncommitted working topics in `tasks/` also protect task-branch destinations.
- Pin `source.head.branch`, `dest_ref`, and `refs/heads/tasks` via `RefTransaction::lock_refs` during removal, matching `src/cli/workflow/cleanup.rs:815-820`.
- Add regression tests in `tests/integration/merge.rs` covering corrupt/conflicted ticket read errors and uncommitted `working_topics()` protection during post-merge auto-removal.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

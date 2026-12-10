# TASKS-414: Pin pre-hook metadata_head and stop holding merge.lock across Git hooks

Status: active

## Description

Origin: `TASKS-406` (Finding 3), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

`tasks merge` violates two standing invariants in `docs/adrs/0009-task-destinations-and-merge-concurrency.md`:

1. `merge_task_locked` (`src/cli/workflow/merge.rs:881`) discards the pre-hook `metadata_head` returned by `store.confirm_merge_destination(number, &topic)?`, and `publish_merge` (`src/cli/workflow/merge.rs:569`) calls `store.confirm_merge_destination` a second time after hooks complete, re-snapshotting `refs/heads/tasks` at write time. A concurrent task update during `pre-merge-commit` (such as closing the task while keeping the same `Topic:`) is silently overwritten to `Status: merged` instead of rejected as stale.
2. `merge_task_locked` (`src/cli/workflow/merge.rs:884-987`) holds repository-wide `merge.lock` across `pre-merge-commit` (line 351), `prepare-commit-msg` (line 360), `commit-msg` (line 367), and `post-merge` (line 651, even after `tx.commit()` has already published `dest_ref`), causing `tasks status --json` to report `"merging": true` during hooks, blocking concurrent merges and `tasks cleanup --apply`, and risking deadlock if a hook invokes `tasks`.

## Fix Approach

- Retain the pre-hook `metadata_head` returned by `store.confirm_merge_destination` (`src/cli/workflow/merge.rs:881`) and pass it into `publish_merge` to pin directly in `RefTransaction::prepare` (`src/cli/workflow/merge.rs:574`), removing the post-hook re-snapshot at line 569.
- Narrow `merge.lock` scope so it is never held across external Git hooks (`pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, or `post-merge`): prepare the detached merge commit and pre-commit hooks before acquiring `merge.lock` for the destination checkout update and CAS `RefTransaction::commit` (re-checking destination tip concurrency if `dest_ref` moved while unlocked), and drop `merge.lock` before invoking `post-merge`.
- Add regression tests in `tests/integration/merge.rs` verifying that (a) `merge.lock` is not held during `pre-merge-commit` or `post-merge` (`tasks status --json` reports `merging: false`), and (b) a concurrent `refs/heads/tasks` update during `pre-merge-commit` fails the CAS publication cleanly rather than silently overwriting the ticket.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

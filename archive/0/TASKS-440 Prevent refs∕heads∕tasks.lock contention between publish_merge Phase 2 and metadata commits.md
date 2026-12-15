# TASKS-440: Prevent refs/heads/tasks.lock contention between publish_merge Phase 2 and metadata commits

Status: merged

## Description

Follow-up from the final read-only audit sweep at `HEAD` `c8f7e02c589a383dee37abf9d5c5b285626a809d` (hardening `TASKS-414` parallel merge concurrency per `docs/adrs/0009-task-destinations-and-merge-concurrency.md`).

## Problem

`publish_merge` (`src/cli/workflow/merge.rs:790-935`) narrowed `merge.lock` so Worker B waits on `merge.lock` right before Phase 2 (`RefTransaction::prepare` pinning `STORE_BRANCH` at line `794`), while Worker A drops `merge.lock` at line `933` immediately before calling `store.commit_status_for_topic` at line `1328` (which locks `refs/heads/tasks.lock`). Because `RefTransaction::prepare` (`src/transactions.rs:469,492`) uses `Fail::Immediately` on loose ref locks and returns `RefTxError::Other("lock refs/heads/tasks: ...")`, the `meta_attempt` retry loop (`src/cli/workflow/merge.rs:790-837`) only retries `RefTxError::Changed`. Under `tasks run --parallel`, Worker B can immediately fail and mark its task `blocked` if Worker A holds `refs/heads/tasks.lock`, and Worker A's `commit_status_for_topic("merged")` (or another parallel worker recording `"active"`) can immediately fail if Worker B is holding `refs/heads/tasks.lock` across `sparse_checkout_trees` (line `918`).

## Fix Approach

- Coordinate the brief, hook-free Phase 2 publication section (`RefTransaction::prepare` through `tx.commit()`) with `metadata_lock_path` (always acquired after `merge.lock`, maintaining consistent lock order and never holding either lock across external Git hooks `pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, or `post-merge`), and/or distinguish and retry transient `refs/heads/tasks` lock contention cleanly.
- Verify no deadlock or lock-order inversion is possible against `tasks create`, `commit_status_for_topic`, and `tasks cleanup --apply`, and add regression coverage in `tests/integration/merge.rs` exercising concurrent Phase 2 publication against concurrent metadata updates/locks.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

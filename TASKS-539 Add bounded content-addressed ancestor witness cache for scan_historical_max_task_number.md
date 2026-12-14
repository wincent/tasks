# TASKS-539: Add bounded content-addressed ancestor witness cache for scan_historical_max_task_number

Status: active

## Description

## Problem

Every `tasks create` and `tasks go` holds the global metadata lock (`<common_dir>/tasks/lock`) and calls `TaskStore::next_task_number_at` -> `scan_historical_max_task_number` (`src/store/crud.rs:40-176, 681-784`), which BFS-walks the entire commit DAG reachable from `refs/heads/tasks` and all `refs/remotes/*/tasks` back to root. Because almost every metadata commit produces a new root tree OID, every task creation decompresses `O(C)` commits and `O(C)` unique root trees and scans `O(C * R + A * B)` entries (already 1,580 commits / 1,566 unique root trees / ~130,684 entries on this 324-task repo, growing unboundedly).

## Fix Approach

- Keep all changes self-contained inside `src/store/crud.rs` with zero new dependencies, mirroring the existing content-addressed, best-effort local witness file pattern in `verify_history_independence` (`src/store/bootstrap.rs:523-582`, `<common_dir>/tasks/history-independence`).
- Persist a bounded witness file (e.g., up to 64 `(commit_oid, prefix, max_num)` entries) under `<common_dir>/tasks/`, read and atomically updated under the already-held metadata lock on successful scans (ignoring/regenerating corrupt, oversized, or non-regular witness files fail-safely).
- Because a commit's ancestor DAG is immutable and content-addressed, `max_num(commit_oid, current_prefix)` is a pure function: when `scan_historical_max_task_number`'s BFS encounters a cached `(commit_id, current_prefix) -> M`, update `*max_num = (*max_num).max(M)` and stop expanding `commit_id`'s parents. Unseen tips, force-pushes, newly fetched remotes, and prefix changes walk down to the nearest cached ancestor (or root), reducing common-case `tasks create`/`tasks go` from `O(total history)` to `O(commits since last create)`.
- Add unit tests in `src/store/crud.rs` verifying witness hit/short-circuit behavior, prefix changes, force-pushed/divergent histories, newly fetched remote tips, and resilience to missing/corrupt/oversized witness files.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

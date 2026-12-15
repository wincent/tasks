# TASKS-520: Remove newly orphaned history_paths_unsorted and open_regular_append helpers

Status: merged

## Description

Follow-up from the final review sweep of `TASKS-495`..`TASKS-515` (`a24f3875..b065aed2`, newly orphaned code left behind by `TASKS-508` and `TASKS-501`).

## Problem

Two `pub` helpers lost their last production callers during the sweep and now have zero production callers and zero integration-test callers (missed by `rustc`/`clippy` due to `pub` visibility):
1. `src/history.rs:229-345`: `pub fn history_paths_unsorted` (along with private helpers `descend_tree_optional` at line 287 and `collect_tree_paths` at line 313, unused `HashSet`/`VecDeque` imports at line 1, and self-only unit test `history_paths_unsorted_walks_merges_deleted_files_depth_and_directory_filter` at line 1255) has no callers after `TASKS-508` migrated `TaskStore::next_task_number_at` to `scan_historical_max_task_number`.
2. `src/safe_fs.rs:148-174`: `pub fn open_regular_append` has no callers outside unit tests in `src/safe_fs.rs:1814-2131` after `TASKS-501` migrated `ensure_tasks_excluded` to the FD-anchored `open_regular_append_at`, leaving the unanchored path-based variant around as a weaker footgun.

## Fix Approach

- Delete `history_paths_unsorted`, `descend_tree_optional`, `collect_tree_paths`, the unused `HashSet`/`VecDeque` imports, and the self-only unit test at `src/history.rs:1255`.
- Delete `open_regular_append` from `src/safe_fs.rs:148-174`, and ensure any unique edge-case unit assertions from `src/safe_fs.rs:1814-2131` (such as regular-file mode/inode preservation, symlink/dangling-symlink/FIFO/directory/NUL/missing-parent rejection) are covered on `open_regular_append_at`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

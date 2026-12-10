# TASKS-438: Verify linked worktree git_dir identity in store/bootstrap.rs and workflow/cleanup.rs

Status: merged

## Description

Follow-up from the final read-only audit sweep at `HEAD` `c8f7e02c589a383dee37abf9d5c5b285626a809d` (completing `TASKS-436` sibling call sites per `docs/adrs/0008-security-trust-boundaries.md`).

## Problem

1. In `src/store/bootstrap.rs`, `TaskStore::open` (lines `88-100`, `124-137`) and `TaskStore::ensure_checkout_locked` (lines `239-250`, `270-284`) omit the linked worktree `git_dir` identity check added in `TASKS-436`: when `tasks/` exists they verify only `wt_common == orig_common` without verifying `wt.git_dir == canonical(<common_dir>/worktrees/<wt.name>)`, and when `tasks/` is absent they open each `wt.path` from `list_worktrees(opened)?` and inspect `read_head(&wt_open)` without verifying either `wt_open.common_dir` or `wt_open.git_dir`. A nested linked worktree whose `.git` file was removed silently walks up to the primary checkout instead of failing closed as an invalid worktree.
2. In `src/cli/workflow/cleanup.rs`, `clean_merged_worktree` (line `768`) re-opens `wt_open = open_fail_closed(&entry.work_dir, ...)` without verifying `wt_open.git_dir == entry.git_dir && wt_open.common_dir == entry.common_dir`, and lines `825-829` populate `ExpectedWorktreePaths` from `wt_open` instead of `entry` (unlike `auto_remove_merged_checkout` in `src/cli/workflow/merge.rs:1038-1042`). Likewise, `check_cleanup_tree_integrated` (line `545`) re-opens `dest_open` without confirming `dest_open.git_dir == entry.git_dir && dest_open.common_dir == entry.common_dir`.

## Fix Approach

- In `src/store/bootstrap.rs`, resolve canonical `<common_dir>/worktrees/<wt.name>` and verify both `common_dir` and `git_dir` across all four sites (`lines 88-100, 124-137, 239-250, 270-284`), failing closed with an invalid-worktree diagnostic on mismatch.
- In `src/cli/workflow/cleanup.rs`, verify `git_dir == entry.git_dir && common_dir == entry.common_dir` after re-opening `wt_open` (line `768`) and `dest_open` (line `545`), and construct `ExpectedWorktreePaths` from `entry.git_dir` and `entry.common_dir` (lines `825-829`).
- Add regression tests in `tests/integration/store_listing_history.rs` (for `TaskStore::open` / `ensure_checkout_locked` when a nested worktree loses its `.git` file) and `tests/integration/cleanup.rs` (for `cleanup` post-reopen identity verification).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

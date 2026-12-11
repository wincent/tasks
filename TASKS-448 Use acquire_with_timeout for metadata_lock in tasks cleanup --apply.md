# TASKS-448: Use acquire_with_timeout for metadata_lock in tasks cleanup --apply

Status: merged

## Description

Optional follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef` (refining `TASKS-440` / commit `a7fdf76`).

## Problem

`clean_merged_worktree` (`src/cli/workflow/cleanup.rs:830`) and `clean_merged_branch` (`src/cli/workflow/cleanup.rs:888`) acquire `metadata_lock_path(&opened.common_dir)` using `StateLock::try_exclusive` (zero timeout). Every other holder of `metadata_lock_path` (`publish_merge` Phase 2, `auto_remove_merged_checkout`, and `TaskStore` mutations in `archive.rs`, `artifacts.rs`, `crud.rs`, and `bootstrap.rs`) uses `StateLock::acquire_with_timeout(..., Duration::from_secs(30))`. As a result, `tasks cleanup --apply` running alongside a brief `tasks create`, `tasks comment`, or parallel merge publication immediately skips eligible items with `Kept ...: resource busy` instead of waiting a few milliseconds.

## Fix Approach

- Switch `metadata_lock_path` acquisition in `clean_merged_worktree` (`src/cli/workflow/cleanup.rs:830`) and `clean_merged_branch` (`src/cli/workflow/cleanup.rs:888`) from `StateLock::try_exclusive` to `StateLock::acquire_with_timeout` (keeping `merge.lock` non-blocking if desired, or confirming lock-ordering invariants `task_lock` -> `checkout_use_lock` -> `merge.lock` -> `metadata_lock` -> ref locks).
- Add or update a regression test in `tests/integration/cleanup.rs` verifying that `tasks cleanup --apply` waits cleanly for a transiently held `metadata_lock_path` rather than skipping with `resource busy`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

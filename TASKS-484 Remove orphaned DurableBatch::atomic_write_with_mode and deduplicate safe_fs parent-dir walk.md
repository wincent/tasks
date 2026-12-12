# TASKS-484: Remove orphaned DurableBatch::atomic_write_with_mode and deduplicate safe_fs parent-dir walk

Status: active

## Description

Follow-up from the final review sweep (`55e1ca0953b0b2fa67491daac9321424a455da28..676d9b2838f8f8289abefc73da80f94a1a551a05`, `TASKS-459`..`TASKS-483`).

## Problem

1. `TASKS-460` (`57a1f74`) replaced the sole production caller of `DurableBatch::atomic_write_with_mode` (`src/store/commit.rs:564`) with `safe_fs::atomic_replace_worktree_file`. Because `DurableBatch` is `pub`, `src/state.rs:571-580` (`DurableBatch::atomic_write_with_mode`) is now production-dead and kept alive only by its inline unit test block at `src/state.rs:1100-1127`. (`DurableBatch::atomic_write` and free function `state::atomic_write_with_mode` remain actively used.)
2. `TASKS-460` introduced `open_or_create_parent_dir_with_created_fds` (`src/safe_fs.rs:590-644`) alongside existing `open_or_create_parent_dir_tracking` (`src/safe_fs.rs:351-425`), duplicating the ~50-line `openat_dir_nofollow` / `mkdirat` / `AlreadyExists` / `ELOOP`/`ENOTDIR` loop.

## Fix Approach

- Remove `pub fn DurableBatch::atomic_write_with_mode` from `src/state.rs:571-580` and drop the `DurableBatch` sub-block from `atomic_write_with_mode_applies_mode_on_temp_fd_before_rename` (`src/state.rs:1100-1127`), keeping the free-function `atomic_write_with_mode` tests and `DurableBatch::atomic_write` intact.
- Deduplicate `open_or_create_parent_dir_tracking` (`src/safe_fs.rs:351-425`) and `open_or_create_parent_dir_with_created_fds` (`src/safe_fs.rs:590-644`) behind a single private helper (or shared single-step helper) that preserves exact error messages, ADR-0008 symlink refusal, ADR-0010 bottom-up directory durability, and ADR-0014 `src/sys/fs.rs` boundaries.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

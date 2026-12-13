# TASKS-532: Make write_worktree_file_durable install new mirrored files atomically via temp file, sync_all, and linkat

Status: active

## Description

## Problem

`write_worktree_file_durable` (`src/safe_fs.rs:530-604`, called by `sync_checked_out_worktree_spec` at `src/store/commit.rs:556-567` for `create_only == true` mirrored writes in `tasks create`, `tasks archive`, `tasks unarchive`, and `tasks store`) creates the final target filename directly via `sys::openat_create_excl_nofollow(&parent_fd, &c_leaf, 0o666)` and then calls `write_all`, optional `set_permissions`, and `sync_all`. Under ADR-0010, durable file installs must write to a temporary file in the target directory, `sync_all()` its contents, and install it atomically before syncing parent directories; writing directly to `c_leaf` leaves a 0-byte or truncated file at the final path if the process crashes or receives `SIGKILL` mid-write.

## Fix Approach

- Update `write_worktree_file_durable` / `write_worktree_file_inner` in `src/safe_fs.rs` to reuse the existing `create_temp_file_at` and `sys::linkat` / `sys::unlinkat` helpers already in `src/safe_fs.rs`: create a temp file in `parent_fd`, write all bytes, apply mode/permissions, `sync_all()` and close the file, install it exclusively to `c_leaf` with `sys::linkat(&parent_fd, &c_tmp, &parent_fd, &c_leaf)` (preserving `create_only` / `AlreadyExists` non-overwrite semantics and symlink non-following), always unlink `c_tmp` (including on error), and return `touched_dirs` for batched `DurableBatch::sync_directories()`.
- Preserve `#![deny(unsafe_code)]` in `src/safe_fs.rs` (zero new `unsafe` code or dependencies).
- Add unit tests in `src/safe_fs.rs` verifying atomic exclusive creation, `AlreadyExists` refusal when the target already exists (file or symlink), mode preservation, and no leftover temp files on success or failure.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

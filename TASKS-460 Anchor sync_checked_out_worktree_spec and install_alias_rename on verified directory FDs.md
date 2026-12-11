# TASKS-460: Anchor sync_checked_out_worktree_spec and install_alias_rename on verified directory FDs

Status: active

## Description

Source: `TASKS-454` (Security Finding 2).

## Problem

In `src/store/commit.rs`, `TaskStore::sync_checked_out_worktree_spec` (`u.create_only == false`, lines 560-569) calls path-based `ensure_worktree_parent_dirs` (`src/store/commit.rs:720-748`) followed by path-based `batch.atomic_write` / `batch.atomic_write_with_mode` (`src/state.rs:485-544`), and `install_alias_rename` (`src/store/commit.rs:975-1101`) performs `OpenOptions::create_new`, `fs::hard_link`, `fs::symlink_metadata`, and `fs::remove_file` on raw paths. Because `preflight_worktree_parents` runs before external GPG/SSH commit signing (`create_tasks_commit`, line 478), swapping an intermediate directory inside `tasks/` to a symlink creates a parent-directory TOCTOU window that can redirect writes, hard links, or unlinks outside the worktree (violating ADR-0008).

## Fix Approach

- Add minimal `renameat` and `linkat` wrappers with documented `// SAFETY:` comments inside `src/sys/fs.rs` (preserving `#![deny(unsafe_code)]` everywhere outside `src/sys/` per ADR-0014).
- Expose a directory-FD-anchored atomic-replace helper in `src/safe_fs.rs` that walks/creates parent directories via `openat(O_DIRECTORY | O_NOFOLLOW)`, creates the temporary file via `openat_create_excl_nofollow`, applies permissions and `sync_all`, calls `renameat` within the verified `parent_fd`, and fsyncs the parent directory FD (preserving ADR-0010 durability).
- Use the FD-anchored atomic-replace helper for `u.create_only == false` in `TaskStore::sync_checked_out_worktree_spec`, and anchor `install_alias_rename` operations on a verified `parent_fd`.
- Add unit/regression tests covering parent-directory symlink rejection on both code paths.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

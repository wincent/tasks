# TASKS-533: Use directory-FD *at syscalls when creating worktree admin directories and files

Status: active

## Description

## Problem

In `src/worktrees.rs:679-725` (`add_detached_worktree_with_committer_and_config`), `src/worktrees.rs:809-845` (`add_attached_worktree`), and `src/worktrees.rs:1028-1080` (`write_new_file`, `validate_worktrees_parent_dir`, `ensure_worktrees_parent_dir`), `<commondir>/worktrees` is validated via `fs::symlink_metadata`, and then `wt_admin`, `logs`, and admin files (`commondir`, `gitdir`, `HEAD`, `logs/HEAD`) are created via path-based `fs::create_dir` and `write_new_file`. If a concurrent process swaps `<commondir>/worktrees` or `wt_admin` to a symlink during setup, subsequent path-based creations could traverse the symlink, weakening ADR-0008's directory-FD isolation invariant.

## Fix Approach

- In `src/worktrees.rs`, anchor `<commondir>` with `O_DIRECTORY | O_NONBLOCK`, create/open `<commondir>/worktrees` via `sys::mkdirat` + `sys::openat_dir_nofollow`, create `wt_admin` and `logs` via `sys::mkdirat` + `sys::openat_dir_nofollow`, and write `commondir`, `gitdir`, `HEAD`, and `logs/HEAD` via `sys::openat_create_excl_nofollow` on the opened directory FDs (reusing existing `src/sys/fs.rs` wrappers with zero new `unsafe` code or dependencies).
- Preserve existing rollback/cleanup semantics on partial setup failure and existing error messages for symlinked `<commondir>/worktrees` or existing registrations.
- Add/extend tests in `tests/integration/worktrees.rs` verifying fail-closed behavior when `<commondir>/worktrees` is a symlink or non-directory.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

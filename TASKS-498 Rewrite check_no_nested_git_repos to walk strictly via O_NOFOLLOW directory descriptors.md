# TASKS-498: Rewrite check_no_nested_git_repos to walk strictly via O_NOFOLLOW directory descriptors

Status: active

## Description

Split from `TASKS-490` (Finding 3).

## Problem

In `src/inspect.rs:1271-1293` (`check_no_nested_git_repos`), pre-removal nested-repository scanning walks subdirectories using path-based `fs::read_dir(&path)` after checking `entry.file_type()`, leaving a directory-to-symlink swap TOCTOU window prior to `fs::remove_dir_all` in `remove_worktree_with_cwd`. Unlike `ReadableDirWalk` in the same module (`src/inspect.rs:635-725`) and `safe_fs::remove_worktree_empty_dir_tree`, a concurrent replacement of a subdirectory with a symlink causes `fs::read_dir` to traverse outside the worktree, violating `docs/adrs/0008-security-trust-boundaries.md`.

## Fix Approach

- Rewrite `check_no_nested_git_repos` (`src/inspect.rs:1271-1293`) to traverse strictly via directory FDs using `open_dir_checked(root, true)`, `sys::read_dir_entry_names`, `sys::fstatat_nofollow`, and `sys::openat_dir_nofollow` (reusing existing `src/sys/fs.rs` primitives).
- Preserve all existing detection behavior (detecting nested `.git` files/directories/symlinks without following directory symlinks, while failing closed on unreadable subdirectories).
- Keep `#![deny(unsafe_code)]` intact and verify against existing nested-repo tests in `tests/integration/inspect.rs` (adding a regression test for symlinked directories if not already covered).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

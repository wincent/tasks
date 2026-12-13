# TASKS-530: Use canonicalized worktree path and directory-FD commondir/worktrees checks before remove_dir_all

Status: blocked

## Description

## Problem

In `src/inspect.rs:2002-2056` (`remove_worktree_with_cwd_and_config`), two path-safety gaps remain before calling `fs::remove_dir_all`:

- Line 2002 canonicalizes `expected.work_dir` to `want_path`, and lines 2024 and 2043 check `fs::symlink_metadata(&expected.work_dir)` for `(dev, ino)` stability, but line 2053 passes the uncanonicalized `&expected.work_dir` to `fs::remove_dir_all`. Although Rust's `fs::remove_dir_all` opens the terminal directory with `O_NOFOLLOW`, intermediate path components in `&expected.work_dir` remain vulnerable to symlink swaps between verification and deletion.
- Lines 2048-2055 construct `wt_admin = opened.common_dir.join("worktrees").join(name)` and check `fs::symlink_metadata(wt_admin.join("locked"))` without verifying that `<commondir>/worktrees` is a real (non-symlink) directory before calling `fs::remove_dir_all(&wt_admin)`.

## Fix Approach

- In `src/inspect.rs` (`remove_worktree_with_cwd_and_config`), verify `dir_meta` and `recheck_meta` on `&want_path` and pass `&want_path` to `fs::remove_dir_all`.
- Anchor `<commondir>` with `O_DIRECTORY | O_NONBLOCK`, open `c"worktrees"` via `sys::openat_dir_nofollow`, open `c_name` via `sys::openat_dir_nofollow(&worktrees_fd, &c_name)`, and check `locked` via `sys::fstatat_nofollow(&wt_admin_fd, c"locked")` before removing `wt_admin` (failing closed if `<commondir>/worktrees` or `name` is a symlink or non-directory).
- Add regression tests in `tests/integration/inspect.rs` covering symlinked `<commondir>/worktrees` and symlinked worktree admin directory rejection.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

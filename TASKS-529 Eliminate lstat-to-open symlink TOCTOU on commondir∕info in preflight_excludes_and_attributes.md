# TASKS-529: Eliminate lstat-to-open symlink TOCTOU on commondir/info in preflight_excludes_and_attributes

Status: merged

## Description

## Problem

In `src/discovery.rs:2044-2055` (`preflight_excludes_and_attributes`), `<commondir>/info` is validated via `std::fs::symlink_metadata(&info_dir)`, and then `<commondir>/info/exclude` and `<commondir>/info/attributes` are opened by path via `preflight_auxiliary_config_file(&info_dir.join(...), true, ...)`. Because `O_NOFOLLOW` applies only to the final path component (`exclude`/`attributes`), a concurrent process swapping `<commondir>/info` to a symlink between `symlink_metadata` and `open` causes the subsequent opens to traverse the symlinked directory, violating ADR-0008's no-`lstat`-to-`open` TOCTOU invariant. (`ensure_tasks_excluded` in `src/store/bootstrap.rs:599-620` already uses the directory-FD pattern for the same directory.)

## Fix Approach

- In `src/discovery.rs` (`preflight_excludes_and_attributes`), anchor `<commondir>` with `OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK).open(common_dir)`, open `c"info"` via `sys::openat_dir_nofollow(&common_fd, c"info")` (treating `NotFound` as absent and `ELOOP`/`ENOTDIR` as non-regular directory rejection), and preflight `c"exclude"` and `c"attributes"` relative to `&info_fd` via `safe_fs::read_bounded_regular_file_at(&info_fd, ..., MAX_CONFIG_BYTES)`.
- Preserve existing error classification and fail-closed behavior for symlinks, FIFOs, oversized files, and unreadable files, reusing existing `src/sys/fs.rs` and `src/safe_fs.rs` primitives with zero new dependencies.
- Add/verify coverage in `tests/integration/discovery.rs` for symlinked `<commondir>/info` and `<commondir>/info/{exclude,attributes}`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

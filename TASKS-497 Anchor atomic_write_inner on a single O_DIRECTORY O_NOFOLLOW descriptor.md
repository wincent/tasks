# TASKS-497: Anchor atomic_write_inner on a single O_DIRECTORY O_NOFOLLOW descriptor

Status: active

## Description

Split from `TASKS-490` (Finding 4, `src/state.rs` portion).

## Problem

In `src/state.rs:485-544` (`atomic_write_inner`) and `src/state.rs:111-140` (`ensure_state_dir`), parent-directory symlink validation (`fs::symlink_metadata(dir)`) is decoupled from subsequent path-based `OpenOptions::create_new` and `fs::rename`. Unlike `safe_fs::atomic_replace_worktree_file` (which anchors temp creation, `renameat`, and `sync_all` to a single `O_DIRECTORY | O_NOFOLLOW` `OwnedFd`), swapping the state directory to a symlink between `symlink_metadata` and `create_new`/`rename` redirects writes and renames outside the repository state directory, violating `docs/adrs/0008-security-trust-boundaries.md`.

## Fix Approach

- In `src/state.rs::atomic_write_inner`, open `dir` once with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` via existing `src/sys/fs.rs` primitives.
- Create the temporary file via `sys::openat_create_excl_nofollow`, write/set permissions/`sync_all`, replace the target via `sys::renameat` on that same `dir_fd`, and sync the directory via `File::from(dir_fd).sync_all()` (preserving `DurableBatch` deferred-sync semantics where applicable and cleaning up the temp file via `sys::unlinkat` on error).
- Keep `#![deny(unsafe_code)]` on `src/state.rs` intact per `docs/adrs/0014-unsafe-rust-posture.md` and avoid adding any dependencies per `docs/adrs/0005-minimize-dependency-footprint.md`.
- Add or update unit tests in `src/state.rs` verifying symlink parent rejection and normal atomic write/replace behavior.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

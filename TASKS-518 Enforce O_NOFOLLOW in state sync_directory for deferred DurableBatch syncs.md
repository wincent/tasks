# TASKS-518: Enforce O_NOFOLLOW in state sync_directory for deferred DurableBatch syncs

Status: active

## Description

Follow-up from the final review sweep of `TASKS-495`..`TASKS-515` (`a24f3875..b065aed2`, follow-up to `TASKS-497`).

## Problem

In `src/state.rs`, `atomic_write_inner` (`TASKS-497`) anchors temp creation, `renameat`, cleanup, and immediate directory sync on a single `O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK` `dir_fd`. However, when `sync_dir` is `false` (`DurableBatch::atomic_write`, `src/state.rs:599`), it drops `dir_fd` and records `parent_dir(path)` as a `PathBuf`. `DurableBatch::sync_directories` (`src/state.rs:615`) later calls `sync_directory(dir)` (`src/state.rs:580`), which re-opens `dir` by path with `O_DIRECTORY | O_NONBLOCK` without `O_NOFOLLOW`. If the state directory is swapped to a symlink between `DurableBatch::atomic_write` and `sync_directories`, `sync_directory` follows the symlink and fsyncs the symlink target instead of rejecting the swap, weakening `docs/adrs/0008-security-trust-boundaries.md` and `docs/adrs/0010-crash-safety-and-batched-durability.md`.

## Fix Approach

- Verify all `sync_directory` / `DurableBatch::record_directory` callers (`src/state.rs:615` and `src/worktrees.rs:1125`) pass real non-symlink directories (or canonicalized worktree/state paths).
- Add `libc::O_NOFOLLOW` to `sync_directory` (`src/state.rs:580`) — or keep an `O_NOFOLLOW` helper used by `DurableBatch::sync_directories` if any external caller legitimately passes a symlink path (verify with existing tests first, including `tests/state_bare_relative_paths.rs` and macOS `/var` -> `/private/var` temp paths).
- Add a unit test in `src/state.rs` verifying that `sync_directory` / `DurableBatch::sync_directories` rejects a symlinked directory.

## Verification

- `bin/test` (including `--test state_bare_relative_paths` and full suite)
- `bin/vet`
- `bin/check-format`
